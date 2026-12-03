//! ublk worker: exposes a 528-byte (or other tail-carrying) SCSI disk as a
//! 512-byte block device.
//!
//! Every ublk request becomes exactly one SCSI command. The commands are sent
//! through the non-blocking sg v3 interface and complete via `poll` on the sg
//! descriptors inside the queue's own io_uring, so nothing in the queue thread
//! ever blocks on the disk and the full ublk queue depth reaches the device.
//! Each sg descriptor carries at most 16 commands, so a queue of depth D uses
//! ceil(D / 16) descriptors; tag `t` always uses descriptor `t / 16`.
//!
//! The device reports a volatile write cache only if the drive has one (WCE=1
//! in the caching mode page). With WCE=0 every completed WRITE is already
//! durable, so the device is exported as write-through and the kernel sends no
//! FLUSH; each FLUSH would otherwise cost a SYNCHRONIZE CACHE round trip.
//!
//! SIGTERM and SIGINT stop and delete the ublk device before the worker exits,
//! so its ID is free again as soon as the process is gone.

use clap::Parser;

/// `eprintln!` without the panic: a diagnostic that cannot be written (the terminal that started
/// a manual run is gone, the log file system is full) must not take an I/O thread down.
macro_rules! diag {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}
use io_uring::{opcode, types};
use libublk::helpers::IoBuf;
use libublk::io::{BufDescList, UblkDev, UblkIOCtx, UblkQueue};
use libublk::{ctrl::UblkCtrl, BufDesc, UblkError, UblkFlags, UblkIORes};
use sectorwrap_core::sgio::{
    rw16_cdb, AlignedBuffer, SgAsync, SgCmd, SgDirection, SgDone, SG_MAX_QUEUE_PER_FD,
};
use sectorwrap_core::{Geometry, Protection, SectorError};
use std::sync::Arc;

/// `op` field of the user_data of our poll SQEs (any value that is not a ublk op).
const OP_SG_POLL: u32 = 0x40;
const SG_TIMEOUT_MS: u32 = 60_000;
const MAX_RETRIES: u8 = 4;

#[derive(Parser, Debug)]
struct Args {
    #[arg(long, help = "SCSI generic device, for example /dev/sg5")]
    device: String,
    #[arg(long, default_value_t = 528)]
    sector_size: usize,
    #[arg(long, help = "Expose only this many logical sectors")]
    sectors: Option<u64>,
    #[arg(long, default_value_t = -1)]
    id: i32,
    #[arg(long, default_value_t = 4)]
    queues: u16,
    #[arg(long, default_value_t = 64)]
    depth: u16,
    #[arg(
        long,
        default_value_t = 512,
        help = "Largest request in KiB of payload"
    )]
    max_io_kib: u32,
    #[arg(
        long,
        help = "Skip LBA/CRC validation on reads; writes remain protected"
    )]
    raw_payload: bool,
    #[arg(
        long,
        help = "Report a volatile write cache even if the drive has none (WCE=0), so every \
                flush reaches the drive as SYNCHRONIZE CACHE; for comparisons"
    )]
    force_write_back: bool,
}

struct Config {
    device: String,
    geometry: Geometry,
    raw_payload: bool,
    depth: u16,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Idle,
    Read,
    Write,
    Flush,
}

struct Slot {
    kind: Kind,
    lba: u64,
    blocks: u32,
    retries: u8,
    raw: AlignedBuffer,
    cmd: Box<SgCmd>,
}

struct QueueState {
    geometry: Geometry,
    raw_payload: bool,
    fds: Vec<SgAsync>,
    slots: Vec<Slot>,
    bufs: Vec<IoBuf<u8>>,
    logged_errors: u32,
}

fn errno(error: &SectorError) -> i32 {
    match error {
        SectorError::Unaligned | SectorError::OutOfRange | SectorError::UnsupportedOperation => {
            libc::EINVAL
        }
        _ => libc::EIO,
    }
}

/// Transient conditions worth a resubmit: BUSY, TASK SET FULL, UNIT ATTENTION,
/// ABORTED COMMAND and a few host-side hiccups.
fn is_transient(done: &SgDone, sense: &[u8]) -> bool {
    let sense_key = match sense.first().map(|b| b & 0x7f) {
        Some(0x70 | 0x71) if sense.len() > 2 => sense[2] & 0x0f,
        Some(0x72 | 0x73) if sense.len() > 1 => sense[1] & 0x0f,
        _ => 0,
    };
    match done.status {
        0x08 | 0x28 => true,
        0x02 => matches!(sense_key, 0x06 | 0x0b),
        0 => matches!(done.host_status, 0x02 | 0x0b | 0x0d),
        _ => false,
    }
}

impl QueueState {
    fn arm_poll(&self, q: &UblkQueue, fd_index: usize) {
        let sqe = opcode::PollAdd::new(types::Fd(self.fds[fd_index].raw_fd()), libc::POLLIN as u32)
            .build()
            .user_data(UblkIOCtx::build_user_data(
                fd_index as u16,
                OP_SG_POLL,
                0,
                true,
            ));
        q.ublk_submit_sqe_sync(sqe).expect("arm sg poll");
    }

    fn complete(&mut self, q: &UblkQueue, tag: u16, result: Result<usize, i32>) {
        self.slots[tag as usize].kind = Kind::Idle;
        let res = match result {
            Ok(bytes) => Ok(UblkIORes::Result(bytes as i32)),
            Err(code) => Err(UblkError::OtherError(-code)),
        };
        q.complete_io_cmd_unified(tag, BufDesc::Slice(self.bufs[tag as usize].as_slice()), res)
            .expect("complete ublk io");
    }

    fn submit(&mut self, q: &UblkQueue, tag: u16) {
        let slot = &mut self.slots[tag as usize];
        let (cdb, direction, len) = match slot.kind {
            Kind::Read => (
                rw16_cdb(false, slot.lba, slot.blocks, false),
                SgDirection::FromDevice,
                slot.blocks as usize * self.geometry.physical_bytes,
            ),
            Kind::Write => (
                rw16_cdb(true, slot.lba, slot.blocks, false),
                SgDirection::ToDevice,
                slot.blocks as usize * self.geometry.physical_bytes,
            ),
            Kind::Flush => {
                let mut cdb = [0u8; 16];
                cdb[0] = 0x35; // SYNCHRONIZE CACHE(10)
                (cdb, SgDirection::None, 0)
            }
            Kind::Idle => unreachable!(),
        };
        let data = slot.raw.as_mut_slice().as_mut_ptr();
        let fd = tag as usize / SG_MAX_QUEUE_PER_FD;
        if let Err(error) = self.fds[fd].submit(
            &mut slot.cmd,
            cdb,
            direction,
            data,
            len,
            u32::from(tag),
            SG_TIMEOUT_MS,
        ) {
            diag!("sg submit failed (tag {tag}): {error}");
            self.complete(q, tag, Err(libc::EIO));
        }
    }

    fn start(&mut self, q: &UblkQueue, tag: u16) {
        let iod = q.get_iod(tag);
        let op = iod.op_flags & 0xff;
        let lba = iod.start_sector;
        let sectors = iod.nr_sectors as usize;
        let slot = &mut self.slots[tag as usize];
        slot.lba = lba;
        slot.retries = 0;
        slot.blocks = 0;
        match op {
            libublk::sys::UBLK_IO_OP_READ | libublk::sys::UBLK_IO_OP_WRITE => {
                // ublk sectors are 512 bytes, which is exactly one payload unit
                // of the 528-byte format: user LBA n is device LBA n.
                if sectors == 0 || self.geometry.payload_bytes != 512 {
                    return self.complete(q, tag, Err(libc::EINVAL));
                }
                slot.blocks = sectors as u32;
                if op == libublk::sys::UBLK_IO_OP_WRITE {
                    let data = &self.bufs[tag as usize].as_slice()[..sectors * 512];
                    let raw =
                        &mut slot.raw.as_mut_slice()[..sectors * self.geometry.physical_bytes];
                    if let Err(error) = self.geometry.encode_run(lba, data, raw) {
                        return self.complete(q, tag, Err(errno(&error)));
                    }
                    slot.kind = Kind::Write;
                } else {
                    slot.kind = Kind::Read;
                }
            }
            libublk::sys::UBLK_IO_OP_FLUSH => slot.kind = Kind::Flush,
            _ => return self.complete(q, tag, Err(libc::EOPNOTSUPP)),
        }
        self.submit(q, tag);
    }

    fn finish(&mut self, q: &UblkQueue, done: SgDone) {
        let tag = done.tag as u16;
        let kind = self.slots[tag as usize].kind;
        if kind == Kind::Idle {
            return;
        }
        if !done.is_ok() {
            let sense = self.slots[tag as usize].cmd.sense().to_vec();
            if self.slots[tag as usize].retries < MAX_RETRIES && is_transient(&done, &sense) {
                self.slots[tag as usize].retries += 1;
                return self.submit(q, tag);
            }
            if self.logged_errors < 10 {
                self.logged_errors += 1;
                let slot = &self.slots[tag as usize];
                diag!(
                    "SCSI error: lba {} blocks {} status {:#x} host {:#x} driver {:#x} resid {} sense {:02x?}",
                    slot.lba, slot.blocks, done.status, done.host_status, done.driver_status,
                    done.resid, sense
                );
            }
            return self.complete(q, tag, Err(libc::EIO));
        }
        let slot = &mut self.slots[tag as usize];
        let sectors = slot.blocks as usize;
        if kind == Kind::Read {
            let physical = self.geometry.physical_bytes;
            let payload = self.geometry.payload_bytes;
            let raw = &slot.raw.as_mut_slice()[..sectors * physical];
            let out = &mut self.bufs[tag as usize].as_mut_slice()[..sectors * payload];
            let result = if self.raw_payload || self.geometry.protection == Protection::None {
                for (src, dst) in raw
                    .chunks_exact(physical)
                    .zip(out.chunks_exact_mut(payload))
                {
                    dst.copy_from_slice(&src[..payload]);
                }
                Ok(())
            } else {
                self.geometry.decode_run(slot.lba, raw, out)
            };
            if let Err(error) = result {
                if self.logged_errors < 10 {
                    self.logged_errors += 1;
                    diag!("read verification failed: {error}");
                }
                return self.complete(q, tag, Err(errno(&error)));
            }
        }
        let bytes = if kind == Kind::Flush {
            0
        } else {
            sectors * 512
        };
        self.complete(q, tag, Ok(bytes));
    }

    fn on_event(&mut self, q: &UblkQueue, tag: u16, io: &UblkIOCtx) {
        if io.is_tgt_io() {
            let fd_index = tag as usize;
            loop {
                match self.fds[fd_index].reap() {
                    Ok(Some(done)) => self.finish(q, done),
                    Ok(None) => break,
                    Err(error) => {
                        diag!("sg reap failed: {error}");
                        break;
                    }
                }
            }
            if io.result() >= 0 {
                self.arm_poll(q, fd_index);
            }
        } else {
            self.start(q, tag);
        }
    }
}

fn queue_handler(qid: u16, dev: &UblkDev, config: Arc<Config>) {
    let depth = usize::from(config.depth);
    let fd_count = depth.div_ceil(SG_MAX_QUEUE_PER_FD);
    let fds: Vec<SgAsync> = (0..fd_count)
        .map(|_| SgAsync::open(&config.device).expect("open sg device"))
        .collect();
    let max_io = dev.dev_info.max_io_buf_bytes as usize;
    let raw_len = max_io / config.geometry.payload_bytes * config.geometry.physical_bytes;
    let slots = (0..depth)
        .map(|_| Slot {
            kind: Kind::Idle,
            lba: 0,
            blocks: 0,
            retries: 0,
            raw: AlignedBuffer::new(raw_len).expect("raw buffer"),
            cmd: SgCmd::new(),
        })
        .collect();
    let bufs = dev.alloc_queue_io_bufs();
    let queue = UblkQueue::new(qid, dev)
        .unwrap()
        .submit_fetch_commands_unified(BufDescList::Slices(Some(&bufs)))
        .unwrap();
    let mut state = QueueState {
        geometry: config.geometry,
        raw_payload: config.raw_payload,
        fds,
        slots,
        bufs,
        logged_errors: 0,
    };
    for fd_index in 0..fd_count {
        state.arm_poll(&queue, fd_index);
    }
    queue.wait_and_handle_io(move |q: &UblkQueue, tag: u16, io: &UblkIOCtx| {
        state.on_event(q, tag, io)
    });
}

/// Largest single transfer the SCSI midlayer accepts for this device, in bytes.
fn max_transfer_bytes(device: &str) -> Option<usize> {
    let name = device.rsplit('/').next()?;
    let base = format!("/sys/class/scsi_generic/{name}/device/block");
    for entry in std::fs::read_dir(base).ok()?.flatten() {
        let path = entry.path().join("queue/max_sectors_kb");
        if let Ok(text) = std::fs::read_to_string(path) {
            return text.trim().parse::<usize>().ok().map(|kib| kib * 1024);
        }
    }
    None
}

fn fail(message: String) -> ! {
    diag!("{message}");
    std::process::exit(2);
}

/// Signals the worker reacts to. They are blocked in every thread and taken by
/// [`spawn_signal_thread`] with `sigwait`, so no handler runs inside an I/O path.
fn shutdown_signals() -> libc::sigset_t {
    // SAFETY: sigset_t is plain data, initialised by sigemptyset.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGHUP);
        set
    }
}

fn block_shutdown_signals() {
    let set = shutdown_signals();
    // SAFETY: called before any other thread exists; the mask is inherited by all threads.
    let rc = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
    if rc != 0 {
        fail(format!("cannot block signals: error {rc}"));
    }
}

/// On SIGTERM or SIGINT, stop the device. The queue threads then finish, `run_target`
/// returns and dropping the control deletes the device. SIGHUP is ignored.
fn spawn_signal_thread(dev_id: u32) {
    std::thread::spawn(move || {
        let set = shutdown_signals();
        loop {
            let mut signal = 0;
            // SAFETY: set is initialised, signal is a valid out pointer.
            if unsafe { libc::sigwait(&set, &mut signal) } != 0 || signal == libc::SIGHUP {
                continue;
            }
            diag!("signal {signal}: stopping /dev/ublkb{dev_id}");
            match UblkCtrl::new_simple(dev_id as i32).and_then(|ctrl| ctrl.kill_dev()) {
                Ok(_) => break,
                Err(error) => diag!("cannot stop device {dev_id}: {error:?}"),
            }
        }
    });
}

fn main() {
    env_logger::init();
    block_shutdown_signals();
    let args = Args::parse();
    let geometry = Geometry::for_sector_size(args.sector_size)
        .unwrap_or_else(|e| fail(format!("invalid sector geometry: {e}")));
    if args.depth == 0 || args.queues == 0 {
        fail("--depth and --queues must be greater than zero".into());
    }
    let probe = SgAsync::open(&args.device)
        .unwrap_or_else(|e| fail(format!("cannot open {}: {e}", args.device)));
    let (capacity, block_size) = probe
        .read_capacity16()
        .unwrap_or_else(|e| fail(format!("cannot read capacity from {}: {e}", args.device)));
    let volatile_cache = args.force_write_back
        || match probe.write_cache_enabled() {
            Ok(Some(false)) => false,
            Ok(Some(true)) => true,
            Ok(None) => {
                diag!(
                    "{}: no caching mode page; assuming a volatile write cache",
                    args.device
                );
                true
            }
            Err(error) => {
                diag!(
                "{}: cannot read the caching mode page ({error}); assuming a volatile write cache",
                args.device
            );
                true
            }
        };
    drop(probe);
    if block_size as usize != geometry.physical_bytes {
        fail(format!(
            "device reports {block_size}-byte sectors, but --sector-size is {}",
            geometry.physical_bytes
        ));
    }
    let sectors = args.sectors.unwrap_or(capacity);
    if sectors > capacity {
        fail(format!(
            "--sectors exceeds the device capacity ({capacity})"
        ));
    }
    // Keep one request within the midlayer's transfer limit (528 raw bytes per 512 payload bytes).
    let mut max_payload = args.max_io_kib as usize * 1024;
    if let Some(limit) = max_transfer_bytes(&args.device) {
        max_payload = max_payload.min(limit / geometry.physical_bytes * geometry.payload_bytes);
    }
    let max_payload = max_payload / 4096 * 4096;
    if max_payload == 0 {
        fail("transfer limit of the device is below 4 KiB".into());
    }
    diag!(
        "WARNING: writes through this ublk device modify {}; \
         do not use the underlying device simultaneously",
        args.device
    );
    diag!(
        "{} sectors x {} B -> {} MiB exposed, max request {} KiB, {} queues x depth {} ({} sg fds each)",
        sectors,
        block_size,
        (sectors * geometry.payload_bytes as u64) >> 20,
        max_payload / 1024,
        args.queues,
        args.depth,
        usize::from(args.depth).div_ceil(SG_MAX_QUEUE_PER_FD)
    );
    diag!(
        "{}",
        if args.force_write_back {
            "write-back forced: device is write-back, FLUSH is sent as SYNCHRONIZE CACHE"
        } else if volatile_cache {
            "drive write cache on (WCE=1): device is write-back, FLUSH is sent as SYNCHRONIZE CACHE"
        } else {
            "drive write cache off (WCE=0): device is write-through, no FLUSH needed; \
             restart the mapping if WCE is ever enabled"
        }
    );
    let config = Arc::new(Config {
        device: args.device.clone(),
        geometry,
        raw_payload: args.raw_payload,
        depth: args.depth,
    });
    let ctrl = UblkCtrl::new(
        Some("sectorwrap".to_owned()),
        args.id,
        u32::from(args.queues),
        u32::from(args.depth),
        max_payload as u32,
        0,
        0,
        UblkFlags::UBLK_DEV_F_ADD_DEV,
    )
    .unwrap_or_else(|e| {
        fail(format!(
            "cannot create ublk device {}: {e:?} (is ublk_drv loaded, is the ID still in use?)",
            args.id
        ))
    });
    spawn_signal_thread(ctrl.dev_info().dev_id);
    let size = geometry.payload_bytes as u64 * sectors;
    if let Err(error) = ctrl.run_target(
        move |dev| {
            dev.set_default_params(size);
            if !volatile_cache {
                dev.tgt.params.basic.attrs &= !libublk::sys::UBLK_ATTR_VOLATILE_CACHE;
            }
            Ok(())
        },
        move |qid, dev| queue_handler(qid, dev, config.clone()),
        |_ctrl| {},
    ) {
        diag!("ublk device failed: {error:?}");
        drop(ctrl);
        std::process::exit(2);
    }
    // Dropping the control deletes the device and frees its ID.
    drop(ctrl);
    diag!("device removed, worker exits");
}
