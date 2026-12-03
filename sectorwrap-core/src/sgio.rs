#![cfg(target_os = "linux")]

use crate::{Backend, Geometry, SectorError};
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;

const SG_IO: u64 = 0x2285;
const SG_DXFER_FROM_DEV: i32 = -3;
const SG_DXFER_TO_DEV: i32 = -2;
const SG_DXFER_NONE: i32 = -1;
const MAX_SCSI_BLOCKS_PER_COMMAND: u64 = 128;
const SG_BUFFER_ALIGNMENT: usize = 4096;

pub struct AlignedBuffer {
    ptr: *mut u8,
    len: usize,
}

impl AlignedBuffer {
    pub fn new(len: usize) -> Result<Self, SectorError> {
        let layout = Layout::from_size_align(len, SG_BUFFER_ALIGNMENT)
            .map_err(|_| SectorError::OutOfRange)?;
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(SectorError::Io(io::Error::other(
                "aligned SG buffer allocation failed",
            )));
        }
        Ok(Self { ptr, len })
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        let layout = Layout::from_size_align(self.len, SG_BUFFER_ALIGNMENT).unwrap();
        unsafe { dealloc(self.ptr, layout) };
    }
}

#[repr(C)]
pub struct SgIoHdr {
    interface_id: i32,
    dxfer_direction: i32,
    cmd_len: u8,
    mx_sb_len: u8,
    iovec_count: u16,
    dxfer_len: u32,
    dxferp: *mut std::ffi::c_void,
    cmdp: *mut u8,
    sbp: *mut u8,
    timeout: u32,
    flags: u32,
    pack_id: i32,
    usr_ptr: *mut std::ffi::c_void,
    status: u8,
    masked_status: u8,
    msg_status: u8,
    sb_len_wr: u8,
    host_status: u16,
    driver_status: u16,
    resid: i32,
    duration: u32,
    info: u32,
}

pub struct SgIoBackend {
    file: File,
    geometry: Geometry,
    timeout_ms: u32,
    blocks_per_physical: u32,
    raw_payload: bool,
    /// Logical block provisioning enabled (LBPME) and deallocated blocks read as zero (LBPRZ),
    /// from READ CAPACITY(16).
    lbpme: bool,
    lbprz: bool,
}

/// How [`SgIoBackend::format`] zeroed the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatMethod {
    /// WRITE SAME(16) with UNMAP: the drive deallocates the blocks and reads them back as zeros.
    WriteSameUnmap,
    /// WRITE SAME(16) of one zero block: the drive writes the zeros itself.
    WriteSame,
    /// WRITE(16) commands carrying zero data.
    Write,
}

impl std::fmt::Display for FormatMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::WriteSameUnmap => "WRITE SAME(16) with UNMAP",
            Self::WriteSame => "WRITE SAME(16)",
            Self::Write => "WRITE(16) of zero data",
        })
    }
}

impl SgIoBackend {
    pub fn open(path: &str, geometry: Geometry) -> Result<Self, SectorError> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Self {
            file,
            geometry,
            timeout_ms: 60_000,
            blocks_per_physical: 1,
            raw_payload: false,
            lbpme: false,
            lbprz: false,
        })
    }

    pub fn capacity(&mut self) -> Result<(u64, usize), SectorError> {
        let mut cdb = [0u8; 16];
        cdb[0] = 0x9e;
        cdb[1] = 0x10;
        cdb[10..14].copy_from_slice(&32u32.to_be_bytes());
        let mut response = [0u8; 32];
        self.command(&mut cdb, SG_DXFER_FROM_DEV, Some(&mut response))?;
        let last_lba = u64::from_be_bytes(response[0..8].try_into().unwrap());
        let block_size = u32::from_be_bytes(response[8..12].try_into().unwrap()) as usize;
        let exponent = response[13] & 0x0f;
        self.blocks_per_physical = 1u32 << exponent;
        self.lbpme = response[14] & 0x80 != 0;
        self.lbprz = response[14] & 0x40 != 0;
        Ok((
            last_lba.checked_add(1).ok_or(SectorError::OutOfRange)?,
            block_size,
        ))
    }

    pub fn try_clone(&self) -> Result<Self, SectorError> {
        Ok(Self {
            file: self.file.try_clone()?,
            geometry: self.geometry,
            timeout_ms: self.timeout_ms,
            blocks_per_physical: self.blocks_per_physical,
            raw_payload: self.raw_payload,
            lbpme: self.lbpme,
            lbprz: self.lbprz,
        })
    }

    pub fn geometry(&self) -> Geometry {
        self.geometry
    }

    pub fn set_raw_payload(&mut self, enabled: bool) {
        self.raw_payload = enabled;
    }

    /// Format the first `sectors` logical blocks by zeroing them: sectorwrap reads an all-zero
    /// block as unwritten (zero payload), so a zeroed device is an empty protected device.
    ///
    /// Call [`capacity`](Self::capacity) first. The fastest method the drive supports is used:
    /// WRITE SAME(16) with UNMAP if deallocated blocks read as zeros, otherwise WRITE SAME(16)
    /// of a zero block, otherwise ordinary zero WRITEs. A sample of blocks spread over the range
    /// is read back and must be zero.
    pub fn format(&mut self, sectors: u64) -> Result<FormatMethod, SectorError> {
        let group = u64::from(self.blocks_per_physical);
        if sectors == 0 || !sectors.is_multiple_of(group) {
            return Err(SectorError::Unaligned);
        }
        let limits = self.inquiry_vpd(0xb0);
        let field = |range: std::ops::Range<usize>| -> u64 {
            limits
                .as_deref()
                .and_then(|page| page.get(range))
                .map(|bytes| {
                    bytes
                        .iter()
                        .fold(0u64, |value, b| value << 8 | u64::from(*b))
                })
                .unwrap_or(0)
        };
        let max_unmap = field(20..24);
        let max_write_same = field(36..44);
        let write_same_unmap = self.lbpme
            && self.lbprz
            && self
                .inquiry_vpd(0xb2)
                .and_then(|page| page.get(5).copied())
                .is_some_and(|flags| flags & 0x40 != 0);

        let mut methods = Vec::new();
        if write_same_unmap {
            methods.push(FormatMethod::WriteSameUnmap);
        }
        methods.extend([FormatMethod::WriteSame, FormatMethod::Write]);
        let chunk = |method: FormatMethod| -> u64 {
            let limit = match method {
                FormatMethod::WriteSameUnmap => [max_unmap, max_write_same, 0x8_0000]
                    .into_iter()
                    .filter(|value| *value > 0)
                    .min()
                    .unwrap(),
                FormatMethod::WriteSame => [max_write_same, 0x8_0000]
                    .into_iter()
                    .filter(|value| *value > 0)
                    .min()
                    .unwrap(),
                FormatMethod::Write => 2048,
            };
            (limit / group * group).max(group)
        };

        let counter_width = sectors.to_string().len();
        let mut chosen = 0;
        let mut lba = 0;
        let mut last_report = std::time::Instant::now();
        while lba < sectors {
            let method = methods[chosen];
            let count = (sectors - lba).min(chunk(method));
            match self.zero_range(method, lba, count) {
                Ok(()) => lba += count,
                Err(error) if lba == 0 && chosen + 1 < methods.len() => {
                    eprintln!("{method} not usable ({error}); trying the next method");
                    chosen += 1;
                    continue;
                }
                Err(error) => return Err(error),
            }
            if last_report.elapsed() >= std::time::Duration::from_secs(1) || lba == sectors {
                last_report = std::time::Instant::now();
                let percent = lba as f64 * 100.0 / sectors as f64;
                eprint!("\rFormatting: {lba:>counter_width$} / {sectors} ({percent:.1}%)");
                io::stderr().flush()?;
            }
        }
        eprintln!();
        self.flush()?;
        self.verify_zeroed(sectors)?;
        Ok(methods[chosen])
    }

    fn zero_range(
        &mut self,
        method: FormatMethod,
        lba: u64,
        count: u64,
    ) -> Result<(), SectorError> {
        let blocks = u32::try_from(count).map_err(|_| SectorError::OutOfRange)?;
        let mut cdb = [0u8; 16];
        cdb[2..10].copy_from_slice(&lba.to_be_bytes());
        cdb[10..14].copy_from_slice(&blocks.to_be_bytes());
        let data_blocks = match method {
            FormatMethod::WriteSameUnmap | FormatMethod::WriteSame => {
                cdb[0] = 0x93;
                if method == FormatMethod::WriteSameUnmap {
                    cdb[1] = 0x08;
                }
                1
            }
            FormatMethod::Write => {
                cdb[0] = 0x8a;
                usize::try_from(count).map_err(|_| SectorError::OutOfRange)?
            }
        };
        let mut zeros = AlignedBuffer::new(data_blocks * self.geometry.physical_bytes)?;
        self.command(&mut cdb, SG_DXFER_TO_DEV, Some(zeros.as_mut_slice()))
    }

    /// Read back the first and last physical block and 62 spread between them; all must be zero.
    fn verify_zeroed(&mut self, sectors: u64) -> Result<(), SectorError> {
        let group = u64::from(self.blocks_per_physical);
        let groups = sectors / group;
        let mut buffer = AlignedBuffer::new(self.geometry.physical_bytes * group as usize)?;
        let samples = 64u64.min(groups);
        for sample in 0..samples {
            let index = if samples > 1 {
                sample * (groups - 1) / (samples - 1)
            } else {
                0
            };
            self.read_blocks(index, 1, buffer.as_mut_slice())?;
            if buffer.as_mut_slice().iter().any(|byte| *byte != 0) {
                return Err(SectorError::Io(io::Error::other(format!(
                    "format verification failed: block {} is not zero",
                    index * group
                ))));
            }
        }
        Ok(())
    }

    /// INQUIRY for one vital product data page, or `None` if the drive does not return it.
    fn inquiry_vpd(&mut self, page: u8) -> Option<Vec<u8>> {
        let mut cdb = [0x12, 0x01, page, 0, 252, 0];
        let mut buffer = AlignedBuffer::new(252).ok()?;
        let resid = self
            .transfer(&mut cdb, SG_DXFER_FROM_DEV, Some(buffer.as_mut_slice()))
            .ok()?;
        let data = &buffer.as_mut_slice()[..252usize.saturating_sub(resid)];
        (data.len() >= 4 && data[1] == page).then(|| data.to_vec())
    }

    fn read_blocks(&mut self, lba: u64, count: u32, out: &mut [u8]) -> Result<(), SectorError> {
        let mut cdb = [0u8; 16];
        cdb[0] = 0x88;
        cdb[2..10].copy_from_slice(
            &lba.checked_mul(u64::from(self.blocks_per_physical))
                .ok_or(SectorError::OutOfRange)?
                .to_be_bytes(),
        );
        cdb[10..14].copy_from_slice(
            &count
                .checked_mul(self.blocks_per_physical)
                .ok_or(SectorError::OutOfRange)?
                .to_be_bytes(),
        );
        self.command(&mut cdb, SG_DXFER_FROM_DEV, Some(out))
    }

    fn write_blocks(&mut self, lba: u64, count: u32, data: &[u8]) -> Result<(), SectorError> {
        let mut cdb = [0u8; 16];
        cdb[0] = 0x8a;
        cdb[2..10].copy_from_slice(
            &lba.checked_mul(u64::from(self.blocks_per_physical))
                .ok_or(SectorError::OutOfRange)?
                .to_be_bytes(),
        );
        cdb[10..14].copy_from_slice(
            &count
                .checked_mul(self.blocks_per_physical)
                .ok_or(SectorError::OutOfRange)?
                .to_be_bytes(),
        );
        let mut aligned = AlignedBuffer::new(data.len())?;
        aligned.as_mut_slice().copy_from_slice(data);
        self.command(&mut cdb, SG_DXFER_TO_DEV, Some(aligned.as_mut_slice()))
    }

    fn command(
        &mut self,
        cdb: &mut [u8],
        direction: i32,
        data: Option<&mut [u8]>,
    ) -> Result<(), SectorError> {
        if self.transfer(cdb, direction, data)? != 0 && direction == SG_DXFER_FROM_DEV {
            return Err(SectorError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short SCSI data transfer",
            )));
        }
        Ok(())
    }

    /// Run one command; returns the residual count (bytes not transferred).
    fn transfer(
        &mut self,
        cdb: &mut [u8],
        direction: i32,
        data: Option<&mut [u8]>,
    ) -> Result<usize, SectorError> {
        let mut sense = [0u8; 64];
        let (ptr, len) = data
            .map(|buffer| (buffer.as_mut_ptr(), buffer.len()))
            .unwrap_or((std::ptr::null_mut(), 0));
        let mut header = SgIoHdr {
            interface_id: i32::from(b'S'),
            dxfer_direction: direction,
            cmd_len: cdb.len() as u8,
            mx_sb_len: sense.len() as u8,
            iovec_count: 0,
            dxfer_len: len as u32,
            dxferp: ptr.cast(),
            cmdp: cdb.as_mut_ptr(),
            sbp: sense.as_mut_ptr(),
            timeout: self.timeout_ms,
            flags: 0,
            pack_id: 0,
            usr_ptr: std::ptr::null_mut(),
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
        let result = unsafe { ioctl(self.file.as_raw_fd(), SG_IO, &mut header) };
        if result < 0 {
            return Err(SectorError::Io(io::Error::last_os_error()));
        }
        if header.status != 0 || header.host_status != 0 || header.driver_status != 0 {
            return Err(SectorError::Io(io::Error::other(format!(
                "SCSI command failed: status={} host={} driver={}",
                header.status, header.host_status, header.driver_status
            ))));
        }
        Ok(usize::try_from(header.resid.max(0)).unwrap_or(0))
    }
}

impl Backend for SgIoBackend {
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), SectorError> {
        if out.len() != self.geometry.payload_bytes {
            return Err(SectorError::InvalidSectorLength {
                actual: out.len(),
                expected: self.geometry.payload_bytes,
            });
        }
        let group = self.blocks_per_physical as usize;
        let index = usize::try_from(lba % u64::from(self.blocks_per_physical)).unwrap();
        let mut data = vec![0u8; self.geometry.physical_bytes * group];
        self.read_blocks(lba / u64::from(self.blocks_per_physical), 1, &mut data)?;
        let payload = self.geometry.decode_sector(
            lba,
            &data[index * self.geometry.physical_bytes..(index + 1) * self.geometry.physical_bytes],
        )?;
        out.copy_from_slice(&payload);
        Ok(())
    }

    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), SectorError> {
        if data.len() != self.geometry.payload_bytes {
            return Err(SectorError::InvalidSectorLength {
                actual: data.len(),
                expected: self.geometry.payload_bytes,
            });
        }
        let encoded = self.geometry.encode_sector(lba, data)?;
        let group = self.blocks_per_physical as usize;
        let index = usize::try_from(lba % u64::from(self.blocks_per_physical)).unwrap();
        let mut group_data = vec![0u8; self.geometry.physical_bytes * group];
        if self.blocks_per_physical > 1 {
            self.read_blocks(
                lba / u64::from(self.blocks_per_physical),
                1,
                &mut group_data,
            )?;
        }
        group_data
            [index * self.geometry.physical_bytes..(index + 1) * self.geometry.physical_bytes]
            .copy_from_slice(&encoded);
        self.write_blocks(lba / u64::from(self.blocks_per_physical), 1, &group_data)
    }

    fn read_sectors(
        &mut self,
        lba: u64,
        out: &mut [u8],
        sector_bytes: usize,
    ) -> Result<(), SectorError> {
        if sector_bytes != self.geometry.payload_bytes
            || out.is_empty()
            || !out.len().is_multiple_of(sector_bytes)
        {
            return Err(SectorError::Unaligned);
        }
        let group = u64::from(self.blocks_per_physical);
        let total = out.len() / sector_bytes;
        let mut completed = 0usize;
        while completed < total {
            let current_lba = lba + completed as u64;
            let max_groups = (MAX_SCSI_BLOCKS_PER_COMMAND / group).max(1);
            let available = max_groups * group - current_lba % group;
            let count = available.min((total - completed) as u64) as usize;
            let first_group = current_lba / group;
            let group_count = (current_lba % group + count as u64).div_ceil(group);
            let group_count_u32 =
                u32::try_from(group_count).map_err(|_| SectorError::OutOfRange)?;
            let bytes = group_count
                .checked_mul(u64::from(self.blocks_per_physical))
                .and_then(|value| value.checked_mul(self.geometry.physical_bytes as u64))
                .and_then(|value| usize::try_from(value).ok())
                .ok_or(SectorError::OutOfRange)?;
            let mut raw = AlignedBuffer::new(bytes)?;
            self.read_blocks(first_group, group_count_u32, raw.as_mut_slice())?;
            for index in 0..count {
                let sector_lba = current_lba + index as u64;
                let group_index = usize::try_from(sector_lba / group - first_group)
                    .map_err(|_| SectorError::OutOfRange)?;
                let in_group =
                    usize::try_from(sector_lba % group).map_err(|_| SectorError::OutOfRange)?;
                let start = (group_index * self.blocks_per_physical as usize + in_group)
                    * self.geometry.physical_bytes;
                let physical = &raw.as_mut_slice()[start..start + self.geometry.physical_bytes];
                let output = &mut out
                    [(completed + index) * sector_bytes..(completed + index + 1) * sector_bytes];
                if self.raw_payload {
                    output.copy_from_slice(&physical[..self.geometry.payload_bytes]);
                } else {
                    output.copy_from_slice(&self.geometry.decode_sector(sector_lba, physical)?);
                }
            }
            completed += count;
        }
        Ok(())
    }

    fn write_sectors(
        &mut self,
        lba: u64,
        data: &[u8],
        sector_bytes: usize,
    ) -> Result<(), SectorError> {
        if sector_bytes != self.geometry.payload_bytes
            || data.is_empty()
            || !data.len().is_multiple_of(sector_bytes)
        {
            return Err(SectorError::Unaligned);
        }
        let group = u64::from(self.blocks_per_physical);
        let total = data.len() / sector_bytes;
        let mut completed = 0usize;
        while completed < total {
            let current_lba = lba + completed as u64;
            let max_groups = (MAX_SCSI_BLOCKS_PER_COMMAND / group).max(1);
            let available = max_groups * group - current_lba % group;
            let count = available.min((total - completed) as u64) as usize;
            let first_group = current_lba / group;
            let group_count = (current_lba % group + count as u64).div_ceil(group);
            let group_count_u32 =
                u32::try_from(group_count).map_err(|_| SectorError::OutOfRange)?;
            let bytes = group_count
                .checked_mul(u64::from(self.blocks_per_physical))
                .and_then(|value| value.checked_mul(self.geometry.physical_bytes as u64))
                .and_then(|value| usize::try_from(value).ok())
                .ok_or(SectorError::OutOfRange)?;
            let mut raw = AlignedBuffer::new(bytes)?;
            if group > 1 {
                self.read_blocks(first_group, group_count_u32, raw.as_mut_slice())?;
            }
            for index in 0..count {
                let sector_lba = current_lba + index as u64;
                let group_index = usize::try_from(sector_lba / group - first_group)
                    .map_err(|_| SectorError::OutOfRange)?;
                let in_group =
                    usize::try_from(sector_lba % group).map_err(|_| SectorError::OutOfRange)?;
                let start = (group_index * self.blocks_per_physical as usize + in_group)
                    * self.geometry.physical_bytes;
                let encoded = self.geometry.encode_sector(
                    sector_lba,
                    &data[(completed + index) * sector_bytes
                        ..(completed + index + 1) * sector_bytes],
                )?;
                raw.as_mut_slice()[start..start + self.geometry.physical_bytes]
                    .copy_from_slice(&encoded);
            }
            self.write_blocks(first_group, group_count_u32, raw.as_mut_slice())?;
            completed += count;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), SectorError> {
        let mut cdb = [0u8; 10];
        cdb[0] = 0x35;
        self.command(&mut cdb, SG_DXFER_NONE, None)
    }
}

unsafe fn ioctl(fd: i32, request: u64, arg: *mut SgIoHdr) -> i32 {
    unsafe extern "C" {
        fn ioctl(fd: i32, request: u64, ...) -> i32;
    }
    ioctl(fd, request, arg)
}

/// Maximum number of outstanding commands per `/dev/sg*` file descriptor
/// (`SG_MAX_QUEUE` in the sg v3 driver). A further `write()` fails with EDOM.
pub const SG_MAX_QUEUE_PER_FD: usize = 16;

/// One SCSI command slot for the asynchronous sg interface. It owns the CDB and
/// sense buffer, so it must stay alive (and not move) from `submit` until the
/// matching completion has been reaped. Keep it boxed.
pub struct SgCmd {
    hdr: SgIoHdr,
    cdb: [u8; 16],
    sense: [u8; 32],
}

impl SgCmd {
    pub fn new() -> Box<Self> {
        // SAFETY: SgIoHdr is plain old data; all-zero is a valid value.
        Box::new(Self {
            hdr: unsafe { std::mem::zeroed() },
            cdb: [0; 16],
            sense: [0; 32],
        })
    }

    pub fn sense(&self) -> &[u8] {
        &self.sense[..usize::from(self.hdr.sb_len_wr).min(self.sense.len())]
    }
}

/// Build a READ(16)/WRITE(16) CDB. `lba` and `blocks` count device (528-byte) blocks.
pub fn rw16_cdb(write: bool, lba: u64, blocks: u32, fua: bool) -> [u8; 16] {
    let mut cdb = [0u8; 16];
    cdb[0] = if write { 0x8a } else { 0x88 };
    cdb[1] = if fua { 0x08 } else { 0 };
    cdb[2..10].copy_from_slice(&lba.to_be_bytes());
    cdb[10..14].copy_from_slice(&blocks.to_be_bytes());
    cdb
}

#[derive(Debug, Clone, Copy)]
pub struct SgDone {
    pub tag: u32,
    pub status: u8,
    pub host_status: u16,
    pub driver_status: u16,
    pub resid: i32,
    /// Command duration measured by the sg driver, in milliseconds.
    pub duration_ms: u32,
}

impl SgDone {
    pub fn is_ok(&self) -> bool {
        self.status == 0 && self.host_status == 0 && self.driver_status == 0 && self.resid == 0
    }
}

/// Non-blocking sg v3 interface: `write()` queues a command, `read()` returns
/// a finished one, and the descriptor is pollable. At most
/// [`SG_MAX_QUEUE_PER_FD`] commands may be outstanding per instance; open the
/// device several times for deeper queues.
pub struct SgAsync {
    file: File,
}

impl SgAsync {
    pub fn open(path: &str) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc_o_nonblock())
            .open(path)?;
        Ok(Self { file })
    }

    pub fn raw_fd(&self) -> i32 {
        self.file.as_raw_fd()
    }

    /// Queue a command. `data` must stay valid until the completion is reaped.
    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        &self,
        cmd: &mut SgCmd,
        cdb: [u8; 16],
        direction: SgDirection,
        data: *mut u8,
        len: usize,
        tag: u32,
        timeout_ms: u32,
    ) -> io::Result<()> {
        self.submit_cdb(cmd, &cdb, direction, data, len, tag, timeout_ms)
    }

    /// Like [`submit`](Self::submit), but sends the CDB with its own length (6, 10, 12 or 16 bytes).
    #[allow(clippy::too_many_arguments)]
    fn submit_cdb(
        &self,
        cmd: &mut SgCmd,
        cdb: &[u8],
        direction: SgDirection,
        data: *mut u8,
        len: usize,
        tag: u32,
        timeout_ms: u32,
    ) -> io::Result<()> {
        if cdb.is_empty() || cdb.len() > cmd.cdb.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "CDB length must be 1..=16",
            ));
        }
        cmd.cdb = [0; 16];
        cmd.cdb[..cdb.len()].copy_from_slice(cdb);
        cmd.hdr = SgIoHdr {
            interface_id: i32::from(b'S'),
            dxfer_direction: match direction {
                SgDirection::FromDevice => SG_DXFER_FROM_DEV,
                SgDirection::ToDevice => SG_DXFER_TO_DEV,
                SgDirection::None => SG_DXFER_NONE,
            },
            cmd_len: cdb.len() as u8,
            mx_sb_len: cmd.sense.len() as u8,
            iovec_count: 0,
            dxfer_len: len as u32,
            dxferp: data.cast(),
            cmdp: cmd.cdb.as_mut_ptr(),
            sbp: cmd.sense.as_mut_ptr(),
            timeout: timeout_ms,
            flags: 0,
            pack_id: tag as i32,
            usr_ptr: tag as usize as *mut std::ffi::c_void,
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
        let size = std::mem::size_of::<SgIoHdr>();
        let written = unsafe { write(self.raw_fd(), (&cmd.hdr as *const SgIoHdr).cast(), size) };
        if written < 0 {
            return Err(io::Error::last_os_error());
        }
        if written as usize != size {
            return Err(io::Error::other("short write to sg device"));
        }
        Ok(())
    }

    /// Send one command with a data-in phase and wait for it by polling. Use it only on a
    /// descriptor with no other commands in flight. Returns the bytes the device transferred
    /// (a short transfer is not an error).
    pub fn command_in(&self, name: &str, cdb: &[u8], len: usize) -> io::Result<Vec<u8>> {
        const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
        let mut cmd = SgCmd::new();
        let mut buf = AlignedBuffer::new(len.max(1).next_multiple_of(SG_BUFFER_ALIGNMENT))
            .map_err(|e| io::Error::other(e.to_string()))?;
        self.submit_cdb(
            &mut cmd,
            cdb,
            SgDirection::FromDevice,
            buf.as_mut_slice().as_mut_ptr(),
            len,
            0,
            TIMEOUT.as_millis() as u32,
        )?;
        let started = std::time::Instant::now();
        let done = loop {
            if let Some(done) = self.reap()? {
                break done;
            }
            if started.elapsed() > TIMEOUT {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{name} timed out"),
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        if done.status != 0 || done.host_status != 0 || done.driver_status != 0 {
            return Err(io::Error::other(format!(
                "{name} failed: {done:?}, sense {:02x?}",
                cmd.sense()
            )));
        }
        let transferred = len.saturating_sub(usize::try_from(done.resid.max(0)).unwrap_or(0));
        Ok(buf.as_mut_slice()[..transferred].to_vec())
    }

    /// READ CAPACITY(16): `(blocks, block_size)`.
    pub fn read_capacity16(&self) -> io::Result<(u64, u32)> {
        let mut cdb = [0u8; 16];
        cdb[0] = 0x9e;
        cdb[1] = 0x10;
        cdb[10..14].copy_from_slice(&32u32.to_be_bytes());
        let b = self.command_in("READ CAPACITY(16)", &cdb, 32)?;
        if b.len() < 12 {
            return Err(io::Error::other(
                "READ CAPACITY(16) returned too little data",
            ));
        }
        let last = u64::from_be_bytes(b[0..8].try_into().unwrap());
        let size = u32::from_be_bytes(b[8..12].try_into().unwrap());
        Ok((last.saturating_add(1), size))
    }

    /// INQUIRY for one vital product data page.
    pub fn inquiry_vpd(&self, page: u8) -> io::Result<Vec<u8>> {
        let len: u16 = 252;
        let [hi, lo] = len.to_be_bytes();
        self.command_in("INQUIRY", &[0x12, 0x01, page, hi, lo, 0], usize::from(len))
    }

    /// State of the drive's volatile write cache (WCE bit of the caching mode page, current
    /// values), or `None` if the drive does not report the page.
    pub fn write_cache_enabled(&self) -> io::Result<Option<bool>> {
        let len: u16 = 252;
        let [hi, lo] = len.to_be_bytes();
        // MODE SENSE(10), DBD=1, PC=0 (current), page 0x08 (caching), subpage 0
        let data = self.command_in(
            "MODE SENSE(10)",
            &[0x5a, 0x08, 0x08, 0, 0, 0, 0, hi, lo, 0],
            usize::from(len),
        )?;
        Ok(caching_wce(&data))
    }

    /// Identity of the logical unit, the same on every path to it (see [`device_identity`]).
    pub fn identity(&self) -> Option<String> {
        let vpd83 = self.inquiry_vpd(0x83).ok();
        let vpd80 = self.inquiry_vpd(0x80).ok();
        device_identity(vpd83.as_deref(), vpd80.as_deref())
    }

    /// Fetch one finished command, or `None` if nothing has completed yet.
    pub fn reap(&self) -> io::Result<Option<SgDone>> {
        // SAFETY: plain old data, overwritten by the kernel on success.
        let mut hdr: SgIoHdr = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<SgIoHdr>();
        let got = unsafe { read(self.raw_fd(), (&mut hdr as *mut SgIoHdr).cast(), size) };
        if got < 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::WouldBlock {
                Ok(None)
            } else {
                Err(error)
            };
        }
        if got as usize != size {
            return Err(io::Error::other("short read from sg device"));
        }
        Ok(Some(SgDone {
            tag: hdr.usr_ptr as usize as u32,
            status: hdr.status,
            host_status: hdr.host_status,
            driver_status: hdr.driver_status,
            resid: hdr.resid,
            duration_ms: hdr.duration,
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SgDirection {
    FromDevice,
    ToDevice,
    None,
}

fn libc_o_nonblock() -> i32 {
    0o4000 // O_NONBLOCK on Linux
}

/// WCE bit of the caching mode page (0x08) in a MODE SENSE(10) response, or `None` if the
/// response does not contain that page.
pub fn caching_wce(mode_sense10: &[u8]) -> Option<bool> {
    let block_descriptors = usize::from(u16::from_be_bytes([
        *mode_sense10.get(6)?,
        *mode_sense10.get(7)?,
    ]));
    let page = mode_sense10.get(8 + block_descriptors..8 + block_descriptors + 3)?;
    if page[0] & 0x3f != 0x08 {
        return None;
    }
    Some(page[2] & 0x04 != 0)
}

/// Identity of a logical unit from its device identification page (VPD 0x83) or, failing
/// that, its unit serial number page (VPD 0x80). Only designators associated with the logical
/// unit are used, never those of a target port, so every path to a multi-ported drive yields
/// the same value.
pub fn device_identity(vpd83: Option<&[u8]>, vpd80: Option<&[u8]>) -> Option<String> {
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    if let Some(page) = vpd83.filter(|p| p.len() >= 4 && p[1] == 0x83) {
        let end = (4 + usize::from(u16::from_be_bytes([page[2], page[3]]))).min(page.len());
        let mut best: Option<(u8, String)> = None;
        let mut offset = 4;
        while offset + 4 <= end {
            let desc = &page[offset..];
            let association = (desc[1] >> 4) & 0x03;
            let designator_type = desc[1] & 0x0f;
            let len = usize::from(desc[3]);
            let Some(value) = desc.get(4..4 + len) else {
                break;
            };
            if association == 0 {
                // lower rank wins: NAA, then EUI-64, then SCSI name string
                let candidate = match designator_type {
                    3 => Some((0, format!("naa.{}", hex(value)))),
                    2 => Some((1, format!("eui.{}", hex(value)))),
                    8 => Some((
                        2,
                        String::from_utf8_lossy(value)
                            .trim_end_matches('\0')
                            .trim()
                            .to_owned(),
                    )),
                    _ => None,
                };
                if let Some((rank, id)) = candidate {
                    if !id.is_empty() && best.as_ref().is_none_or(|(r, _)| rank < *r) {
                        best = Some((rank, id));
                    }
                }
            }
            offset += 4 + len;
        }
        if let Some((_, id)) = best {
            return Some(id);
        }
    }
    let page = vpd80.filter(|p| p.len() >= 4 && p[1] == 0x80)?;
    let end = (4 + usize::from(u16::from_be_bytes([page[2], page[3]]))).min(page.len());
    let serial = String::from_utf8_lossy(&page[4..end])
        .trim_matches(|c: char| c == '\0' || c.is_whitespace())
        .to_owned();
    (!serial.is_empty()).then(|| format!("serial.{serial}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caching_page_wce() {
        // MODE SENSE(10) header (8 bytes, no block descriptors), caching page with WCE=1
        let mut data = vec![0, 26, 0, 0x10, 0, 0, 0, 0, 0x88, 0x12, 0x04, 0];
        data.resize(28, 0);
        assert_eq!(caching_wce(&data), Some(true));
        data[10] = 0x00;
        assert_eq!(caching_wce(&data), Some(false));
        // with an 8-byte block descriptor in front of the page
        let mut with_bd = vec![0, 34, 0, 0, 0, 0, 0, 8];
        with_bd.extend_from_slice(&[0; 8]);
        with_bd.extend_from_slice(&[0x08, 0x12, 0x04]);
        assert_eq!(caching_wce(&with_bd), Some(true));
        // another page or a truncated response
        assert_eq!(
            caching_wce(&[0, 10, 0, 0, 0, 0, 0, 0, 0x0a, 0x0a, 0x04]),
            None
        );
        assert_eq!(caching_wce(&[0, 6, 0, 0, 0, 0, 0, 0]), None);
    }

    fn descriptor(association: u8, designator_type: u8, value: &[u8]) -> Vec<u8> {
        let mut d = vec![
            0x01,
            (association << 4) | designator_type,
            0,
            value.len() as u8,
        ];
        d.extend_from_slice(value);
        d
    }

    fn vpd83(descriptors: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = descriptors.concat();
        let mut page = vec![0, 0x83];
        page.extend_from_slice(&(body.len() as u16).to_be_bytes());
        page.extend_from_slice(&body);
        page
    }

    #[test]
    fn identity_prefers_logical_unit_naa_over_port_designators() {
        let lu = [0x50, 0x00, 0xc5, 0x00, 0x12, 0x34, 0x56, 0x78];
        // port A and port B of the same drive: different target-port NAA, same LU NAA
        let port_a = vpd83(&[
            descriptor(1, 3, &[0x50, 0, 0, 0, 0, 0, 0, 0xa1]),
            descriptor(0, 3, &lu),
        ]);
        let port_b = vpd83(&[
            descriptor(1, 3, &[0x50, 0, 0, 0, 0, 0, 0, 0xb1]),
            descriptor(0, 3, &lu),
        ]);
        let a = device_identity(Some(&port_a), None).unwrap();
        assert_eq!(a, "naa.5000c50012345678");
        assert_eq!(device_identity(Some(&port_b), None).unwrap(), a);
        // EUI-64 only if there is no NAA
        let eui = vpd83(&[descriptor(0, 2, &[1, 2, 3, 4, 5, 6, 7, 8])]);
        assert_eq!(
            device_identity(Some(&eui), None).unwrap(),
            "eui.0102030405060708"
        );
        let both = vpd83(&[descriptor(0, 2, &[1; 8]), descriptor(0, 3, &lu)]);
        assert_eq!(
            device_identity(Some(&both), None).unwrap(),
            "naa.5000c50012345678"
        );
    }

    #[test]
    fn identity_falls_back_to_serial_number() {
        let only_port = vpd83(&[descriptor(1, 3, &[0x50; 8])]);
        let serial = [&[0u8, 0x80, 0, 22][..], b"  ZAL163YC0000822150Z3"].concat();
        assert_eq!(
            device_identity(Some(&only_port), Some(&serial)).unwrap(),
            "serial.ZAL163YC0000822150Z3"
        );
        assert_eq!(device_identity(None, None), None);
        assert_eq!(device_identity(None, Some(&[0, 0x80, 0, 0])), None);
        // truncated descriptor list does not panic
        let mut broken = vpd83(&[descriptor(0, 3, &lu_bytes())]);
        broken.truncate(9);
        assert_eq!(device_identity(Some(&broken), None), None);
    }

    fn lu_bytes() -> [u8; 8] {
        [0x50, 0, 0, 0, 0, 0, 0, 1]
    }
}

unsafe extern "C" {
    fn write(fd: i32, buf: *const std::ffi::c_void, count: usize) -> isize;
    fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
}
