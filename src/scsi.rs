//! SCSI commands through the sg driver (`/dev/sgN`, sg v3 interface).

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

const SG_IO: libc::c_ulong = 0x2285;
pub const DXFER_NONE: i32 = -1;
pub const DXFER_TO_DEV: i32 = -2;
pub const DXFER_FROM_DEV: i32 = -3;
const TIMEOUT_MS: u32 = 60_000;

/// `struct sg_io_hdr` from `<scsi/sg.h>` (88 bytes on 64-bit Linux).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SgIoHdr {
    pub interface_id: i32,
    pub dxfer_direction: i32,
    pub cmd_len: u8,
    pub mx_sb_len: u8,
    pub iovec_count: u16,
    pub dxfer_len: u32,
    pub dxferp: *mut libc::c_void,
    pub cmdp: *mut u8,
    pub sbp: *mut u8,
    pub timeout: u32,
    pub flags: u32,
    pub pack_id: i32,
    pub usr_ptr: *mut libc::c_void,
    pub status: u8,
    pub masked_status: u8,
    pub msg_status: u8,
    pub sb_len_wr: u8,
    pub host_status: u16,
    pub driver_status: u16,
    pub resid: i32,
    pub duration: u32,
    pub info: u32,
}

/// One command with its CDB and sense buffer. The sg driver keeps pointers into it until the
/// command is read back, so it must not move meanwhile: keep it boxed.
pub struct Cmd {
    pub hdr: SgIoHdr,
    pub cdb: [u8; 16],
    pub sense: [u8; 32],
}

impl Cmd {
    pub fn new() -> Box<Self> {
        // SAFETY: SgIoHdr is plain data (integers and raw pointers); all zero is valid.
        Box::new(Cmd {
            hdr: unsafe { std::mem::zeroed() },
            cdb: [0; 16],
            sense: [0; 32],
        })
    }

    /// Fill the header for `cdb` with a data buffer of `len` bytes; `tag` comes back in
    /// `usr_ptr`.
    pub fn prepare(&mut self, cdb: &[u8], direction: i32, data: *mut u8, len: usize, tag: usize) {
        self.cdb = [0; 16];
        self.cdb[..cdb.len()].copy_from_slice(cdb);
        self.hdr = SgIoHdr {
            interface_id: i32::from(b'S'),
            dxfer_direction: direction,
            cmd_len: cdb.len() as u8,
            mx_sb_len: self.sense.len() as u8,
            iovec_count: 0,
            dxfer_len: len as u32,
            dxferp: data.cast(),
            cmdp: self.cdb.as_mut_ptr(),
            sbp: self.sense.as_mut_ptr(),
            timeout: TIMEOUT_MS,
            flags: 0,
            pack_id: tag as i32,
            usr_ptr: tag as *mut libc::c_void,
            status: 0,
            masked_status: 0,
            msg_status: 0,
            sb_len_wr: 0,
            host_status: 0,
            driver_status: 0,
            resid: 0,
            duration: 0,
            info: 0,
        };
    }
}

/// Outcome of a finished command, as far as it matters for the caller.
pub fn failed(h: &SgIoHdr) -> bool {
    h.status != 0 || h.host_status != 0 || h.driver_status != 0
}

/// Sense key, ASC and ASCQ from fixed or descriptor format sense data.
pub fn sense_code(sense: &[u8]) -> (u8, u8, u8) {
    let at = |i: usize| sense.get(i).copied().unwrap_or(0);
    match at(0) & 0x7f {
        0x70 | 0x71 => (at(2) & 0x0f, at(12), at(13)),
        0x72 | 0x73 => (at(1) & 0x0f, at(2), at(3)),
        _ => (0, 0, 0),
    }
}

/// What to do with a finished command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    /// Worth an immediate retry: BUSY, TASK SET FULL, UNIT ATTENTION, ABORTED COMMAND, an
    /// asymmetric access state in transition and the host adapter's "try again" codes.
    Retry,
    /// The drive did not answer: the path failed (no connection, timeout, transport error,
    /// reset), or the drive reports this port unusable. The command is over; it may be sent
    /// again on another path.
    Path,
    /// The drive answered with an error (medium, hardware, illegal request, ...).
    Fail,
}

// Host byte (`enum scsi_host_status`) of commands that never got an answer from the drive.
const DID_BUS_BUSY: u16 = 0x02;
const DID_SOFT_ERROR: u16 = 0x0b;
const DID_IMM_RETRY: u16 = 0x0c;
const DID_REQUEUE: u16 = 0x0d;
const DID_PASSTHROUGH: u16 = 0x0a;
const DRIVER_TIMEOUT: u16 = 0x06;

pub fn classify(h: &SgIoHdr, sense: &[u8]) -> Outcome {
    if !failed(h) {
        return Outcome::Ok;
    }
    match h.host_status {
        0 => {}
        DID_BUS_BUSY | DID_SOFT_ERROR | DID_IMM_RETRY | DID_REQUEUE => return Outcome::Retry,
        DID_PASSTHROUGH => return Outcome::Fail,
        // NO_CONNECT, TIME_OUT, BAD_TARGET, ABORT, PARITY, ERROR, RESET, TRANSPORT_DISRUPTED,
        // TRANSPORT_FAILFAST, TRANSPORT_MARGINAL and anything newer
        _ => return Outcome::Path,
    }
    match h.status {
        0 if h.driver_status & 0x0f == DRIVER_TIMEOUT => Outcome::Path,
        0x08 | 0x28 => Outcome::Retry, // BUSY, TASK SET FULL
        0x02 => match sense_code(sense) {
            (0x06 | 0x0b, _, _) => Outcome::Retry, // UNIT ATTENTION, ABORTED COMMAND
            (0x02, 0x04, 0x0a) => Outcome::Retry,  // asymmetric access state transition
            (0x02, 0x04, 0x0b | 0x0c) => Outcome::Path, // target port standby, unavailable
            _ => Outcome::Fail,
        },
        _ => Outcome::Fail,
    }
}

pub fn describe(h: &SgIoHdr, sense: &[u8]) -> String {
    let (key, asc, ascq) = sense_code(sense);
    format!(
        "status 0x{:02x}, host 0x{:02x}, driver 0x{:02x}, sense key 0x{key:x} asc/ascq 0x{asc:02x}/0x{ascq:02x}",
        h.status, h.host_status, h.driver_status
    )
}

pub fn rw16(write: bool, lba: u64, blocks: u32) -> [u8; 16] {
    let mut cdb = [0u8; 16];
    cdb[0] = if write { 0x8a } else { 0x88 };
    cdb[2..10].copy_from_slice(&lba.to_be_bytes());
    cdb[10..14].copy_from_slice(&blocks.to_be_bytes());
    cdb
}

pub const SYNCHRONIZE_CACHE10: [u8; 10] = [0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/// What READ CAPACITY(16) reports.
#[derive(Clone, Copy, Debug)]
pub struct Capacity {
    pub blocks: u64,
    pub block_size: usize,
    /// Logical blocks per physical block, as a power of two.
    pub per_physical_exp: u8,
    /// Logical block provisioning enabled; deallocated blocks read as zero.
    pub lbpme: bool,
    pub lbprz: bool,
}

/// A drive opened for synchronous commands (SG_IO).
pub struct Drive {
    file: File,
    timeout_ms: u32,
}

impl Drive {
    pub fn open(path: &str) -> io::Result<Self> {
        Ok(Drive {
            file: OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_CLOEXEC)
                .open(path)?,
            timeout_ms: TIMEOUT_MS,
        })
    }

    /// The same, with a shorter command timeout: for checking a path that may be failing.
    pub fn open_for_check(path: &str) -> io::Result<Self> {
        Ok(Drive {
            timeout_ms: 5_000,
            ..Drive::open(path)?
        })
    }

    /// Send one command and wait for it. Returns the number of bytes transferred.
    pub fn command(&self, cdb: &[u8], direction: i32, data: &mut [u8]) -> io::Result<usize> {
        let mut cmd = Cmd::new();
        cmd.prepare(cdb, direction, data.as_mut_ptr(), data.len(), 0);
        cmd.hdr.timeout = self.timeout_ms;
        // SAFETY: the header points at `cmd` and `data`, which outlive the blocking ioctl.
        if unsafe { libc::ioctl(self.file.as_raw_fd(), SG_IO, &mut cmd.hdr) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if failed(&cmd.hdr) {
            let sense = &cmd.sense[..usize::from(cmd.hdr.sb_len_wr).min(32)];
            return Err(io::Error::other(format!(
                "SCSI command 0x{:02x} failed: {}",
                cdb[0],
                describe(&cmd.hdr, sense)
            )));
        }
        Ok(data.len().saturating_sub(cmd.hdr.resid.max(0) as usize))
    }

    pub fn capacity(&self) -> io::Result<Capacity> {
        let mut cdb = [0u8; 16];
        cdb[0] = 0x9e;
        cdb[1] = 0x10;
        cdb[13] = 32;
        let mut b = [0u8; 32];
        if self.command(&cdb, DXFER_FROM_DEV, &mut b)? < 16 {
            return Err(io::Error::other("short READ CAPACITY(16) response"));
        }
        Ok(Capacity {
            blocks: u64::from_be_bytes(b[0..8].try_into().unwrap()) + 1,
            block_size: u32::from_be_bytes(b[8..12].try_into().unwrap()) as usize,
            per_physical_exp: b[13] & 0x0f,
            lbpme: b[14] & 0x80 != 0,
            lbprz: b[14] & 0x40 != 0,
        })
    }

    /// One page of vital product data, or `None` if the drive does not have it.
    pub fn vpd(&self, page: u8) -> Option<Vec<u8>> {
        let mut b = vec![0u8; 252];
        let n = self
            .command(&[0x12, 0x01, page, 0, 252, 0], DXFER_FROM_DEV, &mut b)
            .ok()?;
        b.truncate(n);
        (b.len() >= 4 && b[1] == page).then_some(b)
    }

    /// WCE bit of the caching mode page (current values). A drive without the page is treated
    /// as having a volatile cache, so flushes are never skipped by mistake.
    pub fn write_cache(&self) -> io::Result<bool> {
        let mut b = [0u8; 252];
        // MODE SENSE(10), DBD=1, current values, caching page 0x08
        let n = self.command(
            &[0x5a, 0x08, 0x08, 0, 0, 0, 0, 0, 252, 0],
            DXFER_FROM_DEV,
            &mut b,
        )?;
        let descriptors = usize::from(u16::from_be_bytes([b[6], b[7]]));
        let page = 8 + descriptors;
        if n < page + 3 || b[page] & 0x3f != 0x08 {
            return Ok(true);
        }
        Ok(b[page + 2] & 0x04 != 0)
    }

    pub fn read(&self, lba: u64, blocks: u32, data: &mut [u8]) -> io::Result<()> {
        self.command(&rw16(false, lba, blocks), DXFER_FROM_DEV, data)
            .map(drop)
    }

    /// WRITE SAME(16) of one zero block over `blocks` blocks, with UNMAP if asked.
    pub fn write_same_zero(
        &self,
        lba: u64,
        blocks: u32,
        unmap: bool,
        block_size: usize,
    ) -> io::Result<()> {
        let mut cdb = [0u8; 16];
        cdb[0] = 0x93;
        cdb[1] = if unmap { 0x08 } else { 0 };
        cdb[2..10].copy_from_slice(&lba.to_be_bytes());
        cdb[10..14].copy_from_slice(&blocks.to_be_bytes());
        self.command(&cdb, DXFER_TO_DEV, &mut vec![0u8; block_size])
            .map(drop)
    }

    pub fn synchronize_cache(&self) -> io::Result<()> {
        self.command(&SYNCHRONIZE_CACHE10, DXFER_NONE, &mut [])
            .map(drop)
    }

    pub fn test_unit_ready(&self) -> io::Result<()> {
        self.command(&[0; 6], DXFER_NONE, &mut []).map(drop)
    }

    /// Does the drive behind this very descriptor have the WWID `wwid` (sysfs form,
    /// `naa.5000c500bb3502bc`)? Read from the NAA designator of the logical unit (VPD page
    /// 0x83). A WWID of another kind cannot be checked this way and counts as a match.
    pub fn has_wwid(&self, wwid: &str) -> bool {
        let Some(naa) = wwid.strip_prefix("naa.") else {
            return true;
        };
        self.vpd(0x83)
            .is_some_and(|page| naa_designators(&page).any(|d| d.eq_ignore_ascii_case(naa)))
    }
}

/// Hex strings of the NAA designators of the logical unit in a VPD page 0x83.
fn naa_designators(page: &[u8]) -> impl Iterator<Item = String> + '_ {
    let end = (4 + usize::from(u16::from_be_bytes([page[2], page[3]]))).min(page.len());
    let mut at = 4;
    std::iter::from_fn(move || {
        while at + 4 <= end {
            let d = &page[at..];
            let len = usize::from(d[3]);
            at += 4 + len;
            // designator type 3 (NAA), association 0 (the logical unit)
            if d[1] & 0x0f == 3 && d[1] & 0x30 == 0 && 4 + len <= d.len() {
                return Some(d[4..4 + len].iter().map(|b| format!("{b:02x}")).collect());
            }
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr(status: u8, host: u16, driver: u16) -> SgIoHdr {
        // SAFETY: plain data; all zero is valid.
        let mut h: SgIoHdr = unsafe { std::mem::zeroed() };
        h.status = status;
        h.host_status = host;
        h.driver_status = driver;
        h
    }

    fn fixed(key: u8, asc: u8, ascq: u8) -> Vec<u8> {
        let mut s = vec![0u8; 18];
        s[0] = 0x70;
        s[2] = key;
        s[12] = asc;
        s[13] = ascq;
        s
    }

    #[test]
    fn classify_host_codes() {
        assert_eq!(classify(&hdr(0, 0, 0), &[]), Outcome::Ok);
        for host in [0x01, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x0e, 0x0f, 0x14] {
            assert_eq!(
                classify(&hdr(0, host, 0), &[]),
                Outcome::Path,
                "host {host:#x}"
            );
        }
        for host in [0x02, 0x0b, 0x0c, 0x0d] {
            assert_eq!(
                classify(&hdr(0, host, 0), &[]),
                Outcome::Retry,
                "host {host:#x}"
            );
        }
        assert_eq!(classify(&hdr(0, 0x0a, 0), &[]), Outcome::Fail);
        assert_eq!(classify(&hdr(0, 0, 0x06), &[]), Outcome::Path);
    }

    #[test]
    fn classify_answers_of_the_drive() {
        let check = |key, asc, ascq| classify(&hdr(0x02, 0, 0x08), &fixed(key, asc, ascq));
        assert_eq!(check(0x06, 0x29, 0x00), Outcome::Retry); // power on, reset
        assert_eq!(check(0x0b, 0x47, 0x00), Outcome::Retry); // aborted command
        assert_eq!(check(0x02, 0x04, 0x0a), Outcome::Retry);
        assert_eq!(check(0x02, 0x04, 0x0b), Outcome::Path);
        assert_eq!(check(0x03, 0x11, 0x00), Outcome::Fail); // unrecovered read error
        assert_eq!(check(0x04, 0x44, 0x00), Outcome::Fail);
        assert_eq!(check(0x05, 0x21, 0x00), Outcome::Fail); // LBA out of range
        assert_eq!(check(0x02, 0x3a, 0x00), Outcome::Fail); // medium not present
        assert_eq!(classify(&hdr(0x08, 0, 0), &[]), Outcome::Retry);
        assert_eq!(classify(&hdr(0x28, 0, 0), &[]), Outcome::Retry);
        assert_eq!(classify(&hdr(0x18, 0, 0), &[]), Outcome::Fail); // reservation conflict
                                                                    // descriptor format sense
        let desc = [0x72, 0x03, 0x11, 0x00, 0, 0, 0, 0];
        assert_eq!(classify(&hdr(0x02, 0, 0), &desc), Outcome::Fail);
        let desc = [0x72, 0x06, 0x29, 0x00, 0, 0, 0, 0];
        assert_eq!(classify(&hdr(0x02, 0, 0), &desc), Outcome::Retry);
    }

    #[test]
    fn naa_of_the_logical_unit() {
        // T10 vendor id (type 1), NAA of the target port (association 1), NAA of the LU
        let mut page = vec![0x00, 0x83, 0x00, 0x00];
        page.extend([0x02, 0x01, 0x00, 0x04, b'I', b'B', b'M', b' ']);
        page.extend([
            0x01, 0x93, 0x00, 0x08, 0x50, 0, 0xc5, 0, 0xbb, 0x35, 0x02, 0xbe,
        ]);
        page.extend([
            0x01, 0x03, 0x00, 0x08, 0x50, 0, 0xc5, 0, 0xbb, 0x35, 0x02, 0xbc,
        ]);
        page[3] = (page.len() - 4) as u8;
        let found: Vec<String> = naa_designators(&page).collect();
        assert_eq!(found, ["5000c500bb3502bc"]);
    }
}
