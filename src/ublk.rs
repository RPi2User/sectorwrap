//! The part of the ublk interface (`<linux/ublk_cmd.h>`) sectorwrap uses. Sizes, offsets and
//! command codes were checked against the kernel header with a C compiler.

use io_uring::{cqueue, opcode, squeue, types, IoUring};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;

pub const CONTROL: &str = "/dev/ublk-control";

const CMD_GET_DEV_INFO: u32 = 0x8020_7502;
const CMD_ADD_DEV: u32 = 0xc020_7504;
const CMD_START_DEV: u32 = 0xc020_7506;
const CMD_STOP_DEV: u32 = 0xc020_7507;
const CMD_SET_PARAMS: u32 = 0xc020_7508;
const CMD_GET_PARAMS: u32 = 0x8020_7509;
const CMD_START_USER_RECOVERY: u32 = 0xc020_7510;
const CMD_END_USER_RECOVERY: u32 = 0xc020_7511;
const CMD_GET_FEATURES: u32 = 0x8020_7513;
const CMD_DEL_DEV_ASYNC: u32 = 0x8020_7514;
const CMD_TRY_STOP_DEV: u32 = 0xc020_7517;
pub const IO_FETCH_REQ: u32 = 0xc010_7520;
pub const IO_COMMIT_AND_FETCH_REQ: u32 = 0xc010_7521;

pub const F_USER_RECOVERY: u64 = 1 << 3;
pub const F_USER_RECOVERY_REISSUE: u64 = 1 << 4;
pub const F_CMD_IOCTL_ENCODE: u64 = 1 << 6;
pub const F_SAFE_STOP_DEV: u64 = 1 << 17;

pub const S_DEV_DEAD: u16 = 0;
pub const S_DEV_LIVE: u16 = 1;
pub const S_DEV_QUIESCED: u16 = 2;
pub const S_DEV_FAIL_IO: u16 = 3;

pub const IO_OP_READ: u8 = 0;
pub const IO_OP_WRITE: u8 = 1;
pub const IO_OP_FLUSH: u8 = 2;
/// Result of a fetch command when the device goes away: no more requests for this tag.
pub const IO_RES_ABORT: i32 = -libc::ENODEV;

const ATTR_VOLATILE_CACHE: u32 = 1 << 2;
const PARAM_TYPE_BASIC: u32 = 1 << 0;
/// The per-queue descriptor area is mmapped at `queue * MAX_DESC_AREA` (UBLK_MAX_QUEUE_DEPTH
/// descriptors of 24 bytes).
pub const MAX_DESC_AREA: i64 = 4096 * 24;
/// `ublksrv_flags` value that marks a device as created by sectorwrap.
pub const OWNER_TAG: u64 = 0x5357_0002;

#[repr(C)]
#[derive(Default)]
struct CtrlCmd {
    dev_id: u32,
    queue_id: u16,
    len: u16,
    addr: u64,
    data: u64,
    dev_path_len: u16,
    pad: u16,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DevInfo {
    pub nr_hw_queues: u16,
    pub queue_depth: u16,
    pub state: u16,
    pub io_desc_size: u16,
    pub max_io_buf_bytes: u32,
    pub dev_id: u32,
    pub ublksrv_pid: i32,
    pub pad1: u32,
    pub flags: u64,
    pub ublksrv_flags: u64,
    pub owner_uid: u32,
    pub owner_gid: u32,
    pub reserved1: u64,
    pub reserved2: u64,
}

/// One request, written by the kernel into the mmapped descriptor area of its queue.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct IoDesc {
    pub op_flags: u32,
    pub nr_sectors: u32,
    pub start_sector: u64,
    pub addr: u64,
}

/// Payload of FETCH_REQ and COMMIT_AND_FETCH_REQ.
#[repr(C)]
pub struct IoCmd {
    pub q_id: u16,
    pub tag: u16,
    pub result: i32,
    pub addr: u64,
}

impl IoCmd {
    pub fn bytes(&self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0..2].copy_from_slice(&self.q_id.to_ne_bytes());
        b[2..4].copy_from_slice(&self.tag.to_ne_bytes());
        b[4..8].copy_from_slice(&self.result.to_ne_bytes());
        b[8..16].copy_from_slice(&self.addr.to_ne_bytes());
        b
    }
}

/// `struct ublk_params` (152 bytes) with only the basic parameters in use.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Params {
    pub len: u32,
    pub types: u32,
    pub attrs: u32,
    pub logical_bs_shift: u8,
    pub physical_bs_shift: u8,
    pub io_opt_shift: u8,
    pub io_min_shift: u8,
    pub max_sectors: u32,
    pub chunk_sectors: u32,
    pub dev_sectors: u64,
    pub virt_boundary_mask: u64,
    rest: [u8; 112],
}

impl Params {
    pub fn basic(
        logical: usize,
        physical: usize,
        max_bytes: usize,
        bytes: u64,
        volatile_cache: bool,
    ) -> Self {
        let shift = |n: usize| n.trailing_zeros() as u8;
        Params {
            len: std::mem::size_of::<Params>() as u32,
            types: PARAM_TYPE_BASIC,
            attrs: if volatile_cache {
                ATTR_VOLATILE_CACHE
            } else {
                0
            },
            logical_bs_shift: shift(logical),
            physical_bs_shift: shift(physical),
            io_opt_shift: 0,
            io_min_shift: shift(physical),
            max_sectors: (max_bytes >> 9) as u32,
            chunk_sectors: 0,
            dev_sectors: bytes >> 9,
            virt_boundary_mask: 0,
            rest: [0; 112],
        }
    }
}

const _: () = assert!(std::mem::size_of::<CtrlCmd>() == 32);
const _: () = assert!(std::mem::size_of::<DevInfo>() == 64);
const _: () = assert!(std::mem::size_of::<IoDesc>() == 24);
const _: () = assert!(std::mem::size_of::<Params>() == 152);

/// `/dev/ublk-control` with a small ring for its commands.
pub struct Control {
    file: File,
    ring: IoUring<squeue::Entry128, cqueue::Entry>,
}

impl Control {
    pub fn open() -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(CONTROL)?;
        Ok(Control {
            file,
            ring: IoUring::builder().build(4)?,
        })
    }

    fn command(
        &mut self,
        op: u32,
        dev_id: u32,
        addr: u64,
        len: usize,
        data: u64,
    ) -> io::Result<i32> {
        let cmd = CtrlCmd {
            dev_id,
            queue_id: u16::MAX,
            len: len as u16,
            addr,
            data,
            ..Default::default()
        };
        let mut bytes = [0u8; 80];
        // SAFETY: CtrlCmd is plain data of 32 bytes.
        bytes[..32].copy_from_slice(unsafe {
            std::slice::from_raw_parts((&cmd as *const CtrlCmd).cast(), 32)
        });
        let sqe = opcode::UringCmd80::new(types::Fd(self.file.as_raw_fd()), op)
            .cmd(bytes)
            .build();
        // SAFETY: `addr` points at memory of the caller that lives until the command completes,
        // because we wait for the completion right here.
        unsafe {
            self.ring
                .submission()
                .push(&sqe)
                .map_err(|_| io::Error::other("control ring full"))?
        };
        self.ring.submit_and_wait(1)?;
        let result = self
            .ring
            .completion()
            .next()
            .ok_or(io::Error::other("no completion"))?
            .result();
        if result < 0 {
            return Err(io::Error::from_raw_os_error(-result));
        }
        Ok(result)
    }

    pub fn features(&mut self) -> io::Result<u64> {
        let mut features = 0u64;
        self.command(
            CMD_GET_FEATURES,
            u32::MAX,
            &mut features as *mut u64 as u64,
            8,
            0,
        )?;
        Ok(features)
    }

    /// Create a device; the kernel picks the ID if `info.dev_id` is `u32::MAX`.
    pub fn add(&mut self, info: &mut DevInfo) -> io::Result<()> {
        self.command(CMD_ADD_DEV, info.dev_id, info as *mut DevInfo as u64, 64, 0)
            .map(drop)
    }

    pub fn info(&mut self, dev: u32) -> io::Result<DevInfo> {
        let mut info = DevInfo::default();
        self.command(
            CMD_GET_DEV_INFO,
            dev,
            &mut info as *mut DevInfo as u64,
            64,
            0,
        )?;
        Ok(info)
    }

    pub fn set_params(&mut self, dev: u32, params: &Params) -> io::Result<()> {
        self.command(CMD_SET_PARAMS, dev, params as *const Params as u64, 152, 0)
            .map(drop)
    }

    pub fn params(&mut self, dev: u32) -> io::Result<Params> {
        let mut params = Params::basic(512, 512, 0, 0, false);
        self.command(
            CMD_GET_PARAMS,
            dev,
            &mut params as *mut Params as u64,
            152,
            0,
        )?;
        Ok(params)
    }

    /// Blocks until every queue has fetch commands outstanding.
    pub fn start(&mut self, dev: u32, pid: i32) -> io::Result<()> {
        self.command(CMD_START_DEV, dev, 0, 0, pid as u64).map(drop)
    }

    pub fn start_recovery(&mut self, dev: u32) -> io::Result<()> {
        self.command(CMD_START_USER_RECOVERY, dev, 0, 0, 0)
            .map(drop)
    }

    /// Like `start`, for a device taken over from a previous worker.
    pub fn end_recovery(&mut self, dev: u32, pid: i32) -> io::Result<()> {
        self.command(CMD_END_USER_RECOVERY, dev, 0, 0, pid as u64)
            .map(drop)
    }

    pub fn stop(&mut self, dev: u32) -> io::Result<()> {
        self.command(CMD_STOP_DEV, dev, 0, 0, 0).map(drop)
    }

    /// Stop only if nobody has the block device open (EBUSY otherwise).
    pub fn try_stop(&mut self, dev: u32) -> io::Result<()> {
        self.command(CMD_TRY_STOP_DEV, dev, 0, 0, 0).map(drop)
    }

    /// Remove a stopped device without waiting for its last user (md, a mount) to let go.
    pub fn delete(&mut self, dev: u32) -> io::Result<()> {
        self.command(CMD_DEL_DEV_ASYNC, dev, 0, 0, 0).map(drop)
    }
}

pub fn state_name(state: u16) -> &'static str {
    match state {
        S_DEV_LIVE => "live",
        S_DEV_QUIESCED => "recovering",
        S_DEV_FAIL_IO => "failing I/O",
        S_DEV_DEAD => "stopped",
        _ => "unknown",
    }
}
