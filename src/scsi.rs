//! SCSI commands through the sg driver (`/dev/sgN`, sg v3 interface).

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;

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

/// Worth an immediate retry: BUSY, TASK SET FULL, UNIT ATTENTION, ABORTED COMMAND and the
/// host adapter's "try again" codes.
pub fn transient(h: &SgIoHdr, sense: &[u8]) -> bool {
    match h.status {
        0x08 | 0x28 => true,
        0x02 => matches!(sense_code(sense).0, 0x06 | 0x0b),
        0 => matches!(h.host_status, 0x02 | 0x0b | 0x0c | 0x0d),
        _ => false,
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
}

impl Drive {
    pub fn open(path: &str) -> io::Result<Self> {
        Ok(Drive {
            file: OpenOptions::new().read(true).write(true).open(path)?,
        })
    }

    /// Send one command and wait for it. Returns the number of bytes transferred.
    pub fn command(&self, cdb: &[u8], direction: i32, data: &mut [u8]) -> io::Result<usize> {
        let mut cmd = Cmd::new();
        cmd.prepare(cdb, direction, data.as_mut_ptr(), data.len(), 0);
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
}
