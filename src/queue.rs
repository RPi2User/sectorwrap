//! One ublk queue: a thread with its own io_uring that carries the ublk commands of the queue
//! and a poll on each sg descriptor. Every block request becomes one SCSI command, sent with
//! the non-blocking sg v3 `write()`; nothing in this thread ever waits for the disk.

use crate::scsi::{self, Cmd, SgIoHdr};
use crate::trailer::Geometry;
use crate::ublk::{self, IoCmd, IoDesc};
use io_uring::{opcode, squeue, types, IoUring};
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

/// The sg driver queues at most 16 commands per open descriptor; tag `t` uses descriptor t/16.
const SG_PER_FD: usize = 16;
const RETRIES: u8 = 5;
/// user_data of poll completions; ublk completions carry the tag.
const POLL: u64 = 1 << 32;
const LOGGED_ERRORS: u64 = 100;

pub struct Config {
    pub q: u16,
    pub depth: u16,
    pub cdev: RawFd,
    pub sg: String,
    pub geo: Geometry,
    pub max_io: usize,
    pub write_cache: bool,
    pub name: String,
}

struct Tag {
    cmd: Box<Cmd>,
    op: u8,
    lba: u64,
    blocks: u32,
    len: usize,
    retries: u8,
    on_sg: bool,
}

/// Anonymous or device memory mapped for the lifetime of the queue.
struct Map {
    ptr: *mut u8,
    len: usize,
}

impl Map {
    fn new(len: usize, prot: i32, flags: i32, fd: RawFd, offset: i64) -> Result<Map, String> {
        // SAFETY: a fresh mapping; the kernel checks the arguments.
        let ptr = unsafe { libc::mmap(std::ptr::null_mut(), len, prot, flags, fd, offset) };
        if ptr == libc::MAP_FAILED {
            return Err(format!(
                "mmap of {len} bytes: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Map {
            ptr: ptr.cast(),
            len,
        })
    }

    fn anonymous(len: usize) -> Result<Map, String> {
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        Map::new(len, libc::PROT_READ | libc::PROT_WRITE, flags, -1, 0)
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: unmaps exactly what `new` mapped.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

pub struct Queue {
    cfg: Config,
    ring: IoUring,
    descs: Map,
    payload: Map,
    raw: Map,
    raw_slot: usize,
    sg: Vec<File>,
    armed: Vec<bool>,
    tags: Vec<Tag>,
    aborted: usize,
    errors: u64,
}

impl Queue {
    pub fn new(cfg: Config) -> Result<Queue, String> {
        let depth = usize::from(cfg.depth);
        let ring = IoUring::new(2 * cfg.depth as u32).map_err(|e| format!("io_uring: {e}"))?;
        let desc_len = (depth * std::mem::size_of::<IoDesc>()).next_multiple_of(4096);
        let descs = Map::new(
            desc_len,
            libc::PROT_READ,
            libc::MAP_SHARED | libc::MAP_POPULATE,
            cfg.cdev,
            i64::from(cfg.q) * ublk::MAX_DESC_AREA,
        )?;
        let raw_slot = (cfg.max_io / cfg.geo.payload * cfg.geo.block).next_multiple_of(4096);
        let payload = Map::anonymous(depth * cfg.max_io)?;
        let raw = Map::anonymous(depth * raw_slot)?;
        let sg = (0..depth.div_ceil(SG_PER_FD))
            .map(|_| {
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&cfg.sg)
                    .map_err(|e| format!("{}: {e}", cfg.sg))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let tags = (0..depth)
            .map(|_| Tag {
                cmd: Cmd::new(),
                op: 0,
                lba: 0,
                blocks: 0,
                len: 0,
                retries: 0,
                on_sg: false,
            })
            .collect();
        let armed = vec![false; sg.len()];
        let mut q = Queue {
            cfg,
            ring,
            descs,
            payload,
            raw,
            raw_slot,
            sg,
            armed,
            tags,
            aborted: 0,
            errors: 0,
        };
        for tag in 0..depth {
            q.ublk_command(ublk::IO_FETCH_REQ, tag, -1);
        }
        q.ring.submit().map_err(|e| format!("fetch: {e}"))?;
        Ok(q)
    }

    /// Serve requests until the device is stopped (every tag aborted).
    pub fn run(mut self) {
        let mut done: Vec<(u64, i32)> = Vec::with_capacity(4 * usize::from(self.cfg.depth));
        while self.aborted < self.tags.len() {
            if let Err(e) = self.ring.submit_and_wait(1) {
                if e.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                panic!("{}: queue {}: io_uring: {e}", self.cfg.name, self.cfg.q);
            }
            done.clear();
            done.extend(self.ring.completion().map(|c| (c.user_data(), c.result())));
            for &(data, result) in &done {
                if data & POLL != 0 {
                    self.reap((data & 0xffff) as usize);
                } else {
                    self.request(data as usize, result);
                }
            }
        }
    }

    fn push(&mut self, sqe: squeue::Entry) {
        // SAFETY: every buffer an SQE points to (tag buffers, sg descriptors) lives as long as
        // the queue. The ring has room for one command per tag plus one poll per sg descriptor.
        while unsafe { self.ring.submission().push(&sqe) }.is_err() {
            self.ring.submit().expect("io_uring submit");
        }
    }

    fn ublk_command(&mut self, op: u32, tag: usize, result: i32) {
        let addr = self.payload.ptr as u64 + (tag * self.cfg.max_io) as u64;
        let cmd = IoCmd {
            q_id: self.cfg.q,
            tag: tag as u16,
            result,
            addr,
        };
        let sqe = opcode::UringCmd16::new(types::Fd(self.cfg.cdev), op)
            .cmd(cmd.bytes())
            .build()
            .user_data(tag as u64);
        self.push(sqe);
    }

    fn commit(&mut self, tag: usize, result: i32) {
        self.ublk_command(ublk::IO_COMMIT_AND_FETCH_REQ, tag, result);
    }

    /// A ublk command completed: a new request for `tag`, or the end of the device.
    fn request(&mut self, tag: usize, result: i32) {
        if result == ublk::IO_RES_ABORT {
            self.aborted += 1;
            return;
        }
        assert_eq!(
            result, 0,
            "{}: unexpected ublk result {result} for tag {tag}",
            self.cfg.name
        );
        // SAFETY: the kernel wrote the descriptor of `tag` before completing its fetch.
        let d: IoDesc =
            unsafe { std::ptr::read_volatile(self.descs.ptr.cast::<IoDesc>().add(tag)) };
        let op = (d.op_flags & 0xff) as u8;
        let (start, len) = (d.start_sector << 9, d.nr_sectors as usize * 512);
        let geo = self.cfg.geo;
        let p = geo.payload;
        let t = &mut self.tags[tag];
        t.op = op;
        t.retries = 0;
        t.len = len;
        t.lba = start / p as u64;
        t.blocks = (len / p) as u32;
        match op {
            ublk::IO_OP_READ | ublk::IO_OP_WRITE => {
                if start % p as u64 != 0 || len % p != 0 || len == 0 || len > self.cfg.max_io {
                    return self.commit(tag, -libc::EINVAL);
                }
                if op == ublk::IO_OP_WRITE {
                    let (payload, raw) = self.buffers(tag);
                    geo.encode(start / p as u64, &payload[..len], raw);
                }
                self.submit(tag);
            }
            ublk::IO_OP_FLUSH if self.cfg.write_cache => self.submit(tag),
            ublk::IO_OP_FLUSH => self.commit(tag, 0),
            _ => self.commit(tag, -libc::EOPNOTSUPP),
        }
    }

    /// Payload buffer and device-format buffer of a tag, sized for its current request.
    fn buffers(&mut self, tag: usize) -> (&mut [u8], &mut [u8]) {
        let t = &self.tags[tag];
        let raw_len = t.blocks as usize * self.cfg.geo.block;
        // SAFETY: both slots belong to `tag` alone and lie inside their mappings.
        unsafe {
            (
                std::slice::from_raw_parts_mut(
                    self.payload.ptr.add(tag * self.cfg.max_io),
                    self.cfg.max_io,
                ),
                std::slice::from_raw_parts_mut(self.raw.ptr.add(tag * self.raw_slot), raw_len),
            )
        }
    }

    /// Send the SCSI command for the request of `tag`.
    fn submit(&mut self, tag: usize) {
        let raw = self.raw.ptr.wrapping_add(tag * self.raw_slot);
        let block = self.cfg.geo.block;
        let t = &mut self.tags[tag];
        match t.op {
            ublk::IO_OP_FLUSH => t.cmd.prepare(
                &scsi::SYNCHRONIZE_CACHE10,
                scsi::DXFER_NONE,
                std::ptr::null_mut(),
                0,
                tag,
            ),
            op => {
                let write = op == ublk::IO_OP_WRITE;
                let direction = if write {
                    scsi::DXFER_TO_DEV
                } else {
                    scsi::DXFER_FROM_DEV
                };
                t.cmd.prepare(
                    &scsi::rw16(write, t.lba, t.blocks),
                    direction,
                    raw,
                    t.blocks as usize * block,
                    tag,
                );
            }
        }
        let fd = tag / SG_PER_FD;
        let size = std::mem::size_of::<SgIoHdr>();
        // SAFETY: the header and the buffers it points to belong to `tag` until it is reaped.
        let n = unsafe {
            libc::write(
                self.sg[fd].as_raw_fd(),
                (&t.cmd.hdr as *const SgIoHdr).cast(),
                size,
            )
        };
        t.on_sg = n == size as isize;
        if !t.on_sg {
            let error = std::io::Error::last_os_error();
            self.error(format!("{}: cannot submit: {error}", self.describe(tag)));
            return self.commit(tag, -libc::EIO);
        }
        if !self.armed[fd] {
            self.armed[fd] = true;
            let poll =
                opcode::PollAdd::new(types::Fd(self.sg[fd].as_raw_fd()), libc::POLLIN as u32)
                    .build();
            self.push(poll.user_data(POLL | fd as u64));
        }
    }

    /// An sg descriptor became readable: collect every finished command on it.
    fn reap(&mut self, fd: usize) {
        self.armed[fd] = false;
        loop {
            // SAFETY: plain data, filled by the kernel.
            let mut h: SgIoHdr = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<SgIoHdr>();
            let n = unsafe {
                libc::read(
                    self.sg[fd].as_raw_fd(),
                    (&mut h as *mut SgIoHdr).cast(),
                    size,
                )
            };
            if n == size as isize {
                let tag = h.usr_ptr as usize;
                self.tags[tag].on_sg = false;
                self.finish(tag, &h);
                continue;
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EAGAIN) {
                // The descriptor is broken (device gone): fail what is still queued on it.
                self.error(format!("{}: sg read failed: {error}", self.cfg.sg));
                for tag in fd * SG_PER_FD..((fd + 1) * SG_PER_FD).min(self.tags.len()) {
                    if self.tags[tag].on_sg {
                        self.tags[tag].on_sg = false;
                        self.commit(tag, -libc::EIO);
                    }
                }
            }
            break;
        }
        let pending = (fd * SG_PER_FD..((fd + 1) * SG_PER_FD).min(self.tags.len()))
            .any(|t| self.tags[t].on_sg);
        if pending && !self.armed[fd] {
            self.armed[fd] = true;
            let poll =
                opcode::PollAdd::new(types::Fd(self.sg[fd].as_raw_fd()), libc::POLLIN as u32)
                    .build();
            self.push(poll.user_data(POLL | fd as u64));
        }
    }

    fn finish(&mut self, tag: usize, h: &SgIoHdr) {
        let t = &mut self.tags[tag];
        let (op, lba, len) = (t.op, t.lba, t.len as i32);
        if scsi::failed(h) {
            let sense = t.cmd.sense[..usize::from(h.sb_len_wr).min(32)].to_vec();
            if scsi::transient(h, &sense) && t.retries < RETRIES {
                t.retries += 1;
                return self.submit(tag);
            }
            self.error(format!(
                "{}: {}",
                self.describe(tag),
                scsi::describe(h, &sense)
            ));
            return self.commit(tag, -libc::EIO);
        }
        if h.resid != 0 && op != ublk::IO_OP_FLUSH {
            self.error(format!(
                "{}: short transfer, {} bytes missing",
                self.describe(tag),
                h.resid
            ));
            return self.commit(tag, -libc::EIO);
        }
        match op {
            ublk::IO_OP_READ => {
                let geo = self.cfg.geo;
                let (payload, raw) = self.buffers(tag);
                match geo.decode(lba, raw, payload) {
                    Ok(()) => self.commit(tag, len),
                    Err((block, fault)) => {
                        self.error(format!("read of block {block}: {fault}"));
                        self.commit(tag, -libc::EIO);
                    }
                }
            }
            ublk::IO_OP_WRITE => self.commit(tag, len),
            _ => self.commit(tag, 0),
        }
    }

    fn describe(&self, tag: usize) -> String {
        let t = &self.tags[tag];
        match t.op {
            ublk::IO_OP_READ => format!("READ(16) of blocks {}+{}", t.lba, t.blocks),
            ublk::IO_OP_WRITE => format!("WRITE(16) of blocks {}+{}", t.lba, t.blocks),
            _ => "SYNCHRONIZE CACHE".to_owned(),
        }
    }

    fn error(&mut self, message: String) {
        self.errors += 1;
        if self.errors <= LOGGED_ERRORS || self.errors % 1000 == 0 {
            crate::log(
                3,
                &format!(
                    "{}: I/O error {} on queue {}: {message}",
                    self.cfg.name, self.errors, self.cfg.q
                ),
            );
        }
        if self.errors == LOGGED_ERRORS {
            crate::log(
                4,
                &format!(
                    "{}: queue {}: logging only every 1000th error from now on",
                    self.cfg.name, self.cfg.q
                ),
            );
        }
    }
}
