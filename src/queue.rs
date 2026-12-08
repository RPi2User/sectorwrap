//! One ublk queue: a thread with its own io_uring that carries the ublk commands of the queue
//! and a poll on each sg descriptor. Every block request becomes one SCSI command, sent with
//! the non-blocking sg v3 `write()` on one of the drive's paths; nothing in this thread ever
//! waits for the disk.
//!
//! Paths: each request goes to the usable path with the fewest commands of this queue on it.
//! A command that fails because of its path (`scsi::Outcome::Path`) takes the path down and is
//! sent again on another one. Only commands whose end has been read back are sent again: the
//! SCSI layer has aborted them, so a late copy cannot reach the drive. (sg copies the data of a
//! write when it is submitted; with O_NONBLOCK, finished commands stay readable while their
//! device goes away.) Without any path, requests wait up to `NO_PATH_HOLD` for one to return.

use crate::paths::{Paths, MAX_PATHS};
use crate::scsi::{self, Cmd, Outcome, SgIoHdr};
use crate::trailer::Geometry;
use crate::ublk::{self, IoCmd, IoDesc};
use io_uring::{opcode, squeue, types, IoUring};
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The sg driver queues at most 16 commands per open descriptor; tag `t` uses descriptor t/16
/// of whichever path it is sent on.
const SG_PER_FD: usize = 16;
const RETRIES: u8 = 5;
/// How long requests wait for a path when none is left.
const NO_PATH_HOLD: Duration = Duration::from_secs(30);
// user_data: ublk completions carry the tag; the others are marked by a bit above it.
const POLL: u64 = 1 << 32; // | generation (low 16 bits) << 16 | slot << 8 | descriptor
const WAKE: u64 = 1 << 33;
const TICK: u64 = 1 << 34;
const LOGGED_ERRORS: u64 = 100;

pub struct Config {
    pub q: u16,
    pub depth: u16,
    pub cdev: RawFd,
    pub paths: Arc<Paths>,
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
    path_errors: u8,
    /// The path slot the command is queued on.
    on: Option<usize>,
    /// Waiting for a path since.
    parked: Option<Instant>,
}

/// The descriptors of one path in this queue.
#[derive(Default)]
struct Link {
    /// Generation of the path the descriptors were opened for (0: never opened).
    generation: u32,
    files: Vec<File>,
    armed: Vec<bool>,
    inflight: usize,
    /// The device is going away (POLLHUP): its remaining completions are collected by the
    /// tick, because a poll would fire continuously.
    hup: bool,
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
    links: Vec<Link>,
    tags: Vec<Tag>,
    parked: Vec<usize>,
    /// Where the search for a path starts next, so that equal paths take turns.
    next: usize,
    tick_armed: bool,
    tick: Box<types::Timespec>,
    /// Requests are waiting because no path is left (logged once per outage).
    holding: bool,
    aborted: usize,
    errors: u64,
}

/// The path for the next command: the usable one with the fewest commands on it, searched
/// from `start` on so that ties take turns.
fn choose(usable: &[bool], inflight: &[usize], start: usize) -> Option<usize> {
    let n = usable.len();
    (0..n)
        .map(|k| (start + k) % n)
        .filter(|&s| usable[s])
        .min_by_key(|&s| inflight[s])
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
        let tags = (0..depth)
            .map(|_| Tag {
                cmd: Cmd::new(),
                op: 0,
                lba: 0,
                blocks: 0,
                len: 0,
                retries: 0,
                path_errors: 0,
                on: None,
                parked: None,
            })
            .collect();
        let mut q = Queue {
            cfg,
            ring,
            descs,
            payload,
            raw,
            raw_slot,
            links: (0..MAX_PATHS).map(|_| Link::default()).collect(),
            tags,
            parked: Vec::new(),
            next: 0,
            tick_armed: false,
            tick: Box::new(types::Timespec::new().sec(1)),
            holding: false,
            aborted: 0,
            errors: 0,
        };
        let opened = (0..q.cfg.paths.count()).filter(|&s| q.open(s)).count();
        if opened == 0 {
            return Err("no path to the drive can be opened".into());
        }
        for tag in 0..depth {
            q.ublk_command(ublk::IO_FETCH_REQ, tag, -1);
        }
        q.arm_wake();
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
                    let (slot, fd) = (((data >> 8) & 0xff) as usize, (data & 0xff) as usize);
                    self.reap(slot, fd, (data >> 16) as u16, result);
                } else if data & WAKE != 0 {
                    self.wake();
                } else if data & TICK != 0 {
                    self.on_tick();
                } else {
                    self.request(data as usize, result);
                }
            }
        }
    }

    fn push(&mut self, sqe: squeue::Entry) {
        // SAFETY: every buffer an SQE points to (tag buffers, sg descriptors, the eventfd, the
        // tick's timespec) lives as long as the queue. The ring has room for one command per
        // tag plus one poll per sg descriptor, the wake poll and the tick.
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
        self.tags[tag].parked = None;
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
        t.path_errors = 0;
        t.parked = None;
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
                self.dispatch(tag);
            }
            ublk::IO_OP_FLUSH if self.cfg.write_cache => self.dispatch(tag),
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

    /// Can this queue send on `slot` now? Opens the path's descriptors when the worker has
    /// brought it up (again). Descriptors of an older generation are replaced only once no
    /// command is left on them.
    fn usable(&mut self, slot: usize) -> bool {
        if !self.cfg.paths.is_up(slot) {
            return false;
        }
        let l = &self.links[slot];
        if l.generation == self.cfg.paths.generation(slot) && !l.files.is_empty() && !l.hup {
            return true;
        }
        l.inflight == 0 && self.open(slot)
    }

    fn open(&mut self, slot: usize) -> bool {
        let paths = Arc::clone(&self.cfg.paths);
        let l = &self.links[slot];
        if !paths.is_up(slot) || l.inflight > 0 || l.armed.iter().any(|&a| a) {
            return false;
        }
        let (generation, path) = paths.current(slot);
        let count = usize::from(self.cfg.depth).div_ceil(SG_PER_FD);
        let files = (0..count)
            .map(|_| {
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                    .open(&path.sg)
            })
            .collect::<Result<Vec<_>, _>>();
        let files = match files {
            Ok(files) => files,
            Err(e) => {
                paths.take_down(slot, generation, &format!("cannot open {}: {e}", path.sg));
                return false;
            }
        };
        // The worker's anchor kept the device number from moving to another drive while the
        // generation we read was current; if it changed meanwhile, start over later.
        if paths.generation(slot) != generation {
            return false;
        }
        self.links[slot] = Link {
            generation,
            armed: vec![false; count],
            files,
            inflight: 0,
            hup: false,
        };
        true
    }

    /// Send the request of `tag` on a path, or park it if there is none.
    fn dispatch(&mut self, tag: usize) {
        loop {
            let slots = self.cfg.paths.count();
            let mut usable = [false; MAX_PATHS];
            let mut inflight = [0; MAX_PATHS];
            for s in 0..slots {
                usable[s] = self.usable(s);
                inflight[s] = self.links[s].inflight;
            }
            let Some(slot) = choose(&usable[..slots], &inflight[..slots], self.next) else {
                return self.park(tag);
            };
            self.next = (slot + 1) % slots;
            match self.submit(tag, slot) {
                Ok(()) => return,
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENODEV | libc::ENXIO)) => {
                    let reason = format!("{}: cannot submit: {e}", self.describe(tag));
                    if !self.path_failed(tag, slot, &reason) {
                        return;
                    }
                }
                Err(e) => {
                    self.error(format!("{}: cannot submit: {e}", self.describe(tag)));
                    return self.commit(tag, -libc::EIO);
                }
            }
        }
    }

    /// Write the SCSI command of `tag` to a descriptor of `slot`.
    fn submit(&mut self, tag: usize, slot: usize) -> std::io::Result<()> {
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
        let sg = self.links[slot].files[fd].as_raw_fd();
        // SAFETY: the header and the buffers it points to belong to `tag` until it is reaped.
        let n = unsafe { libc::write(sg, (&t.cmd.hdr as *const SgIoHdr).cast(), size) };
        if n != size as isize {
            return Err(std::io::Error::last_os_error());
        }
        t.on = Some(slot);
        t.parked = None;
        self.holding = false;
        self.links[slot].inflight += 1;
        if !self.links[slot].armed[fd] {
            self.arm_poll(slot, fd);
        }
        Ok(())
    }

    /// A command of `tag` failed because of path `slot`: take the path down. Returns whether
    /// the request may be sent again; if not, it has ended with EIO.
    fn path_failed(&mut self, tag: usize, slot: usize, reason: &str) -> bool {
        let generation = self.links[slot].generation;
        self.cfg.paths.take_down(slot, generation, reason);
        let t = &mut self.tags[tag];
        t.path_errors += 1;
        if usize::from(t.path_errors) > 2 * self.cfg.paths.count() {
            self.error(format!("{reason} (failed on every path)"));
            self.commit(tag, -libc::EIO);
            return false;
        }
        true
    }

    fn park(&mut self, tag: usize) {
        if !self.holding {
            self.holding = true;
            crate::log(
                3,
                &format!(
                    "{}: queue {}: no path to the drive, holding I/O for up to {} s",
                    self.cfg.name,
                    self.cfg.q,
                    NO_PATH_HOLD.as_secs()
                ),
            );
        }
        self.tags[tag].parked.get_or_insert_with(Instant::now);
        self.parked.push(tag);
        self.arm_tick();
    }

    /// Send the parked requests again (they park anew if there is still no path).
    fn resume(&mut self) {
        let parked = std::mem::take(&mut self.parked);
        for tag in parked {
            self.dispatch(tag);
        }
    }

    fn arm_poll(&mut self, slot: usize, fd: usize) {
        let l = &mut self.links[slot];
        l.armed[fd] = true;
        let sg = l.files[fd].as_raw_fd();
        let generation = u64::from(l.generation as u16);
        let poll = opcode::PollAdd::new(types::Fd(sg), libc::POLLIN as u32).build();
        self.push(poll.user_data(POLL | generation << 16 | (slot as u64) << 8 | fd as u64));
    }

    fn arm_wake(&mut self) {
        let fd = self.cfg.paths.wake_fd(usize::from(self.cfg.q));
        let poll = opcode::PollAdd::new(types::Fd(fd), libc::POLLIN as u32).build();
        self.push(poll.user_data(WAKE));
    }

    fn arm_tick(&mut self) {
        if !self.tick_armed {
            self.tick_armed = true;
            let timeout = opcode::Timeout::new(&*self.tick).build();
            self.push(timeout.user_data(TICK));
        }
    }

    /// The worker brought a path up.
    fn wake(&mut self) {
        let mut count = 0u64;
        let fd = self.cfg.paths.wake_fd(usize::from(self.cfg.q));
        // SAFETY: reads the 8-byte counter of the eventfd into a local.
        unsafe { libc::read(fd, (&mut count as *mut u64).cast(), 8) };
        self.arm_wake();
        self.resume();
    }

    /// Once a second while requests are parked or a vanishing device still has commands:
    /// collect those, retry the parked requests, and fail the ones that waited too long.
    fn on_tick(&mut self) {
        self.tick_armed = false;
        for slot in 0..MAX_PATHS {
            if self.links[slot].hup && self.links[slot].inflight > 0 {
                for fd in 0..self.links[slot].files.len() {
                    self.collect(slot, fd);
                }
            }
        }
        self.resume();
        let now = Instant::now();
        let (expired, waiting): (Vec<usize>, Vec<usize>) = std::mem::take(&mut self.parked)
            .into_iter()
            .partition(|&t| {
                self.tags[t]
                    .parked
                    .is_some_and(|since| now - since >= NO_PATH_HOLD)
            });
        self.parked = waiting;
        if !expired.is_empty() {
            self.error(format!(
                "no path to the drive for {} s: {} requests fail",
                NO_PATH_HOLD.as_secs(),
                expired.len()
            ));
        }
        for tag in expired {
            self.commit(tag, -libc::EIO);
        }
        let draining = self.links.iter().any(|l| l.hup && l.inflight > 0);
        if !self.parked.is_empty() || draining {
            self.arm_tick();
        }
    }

    /// A poll on an sg descriptor fired.
    fn reap(&mut self, slot: usize, fd: usize, generation: u16, events: i32) {
        if self.links[slot].generation as u16 != generation {
            return; // armed on descriptors that have been replaced since
        }
        self.links[slot].armed[fd] = false;
        if events < 0 || events & i32::from(libc::POLLHUP | libc::POLLERR) != 0 {
            // The device is going away: its commands end with errors; collect them by tick.
            if !self.links[slot].hup {
                self.links[slot].hup = true;
                let reason = if events < 0 {
                    format!("poll: {}", std::io::Error::from_raw_os_error(-events))
                } else {
                    format!("{} is going away", self.cfg.paths.current(slot).1.sg)
                };
                let generation = self.links[slot].generation;
                self.cfg.paths.take_down(slot, generation, &reason);
            }
        }
        self.collect(slot, fd);
        if self.pending(slot, fd) && !self.links[slot].armed[fd] {
            if self.links[slot].hup {
                self.arm_tick();
            } else {
                self.arm_poll(slot, fd);
            }
        }
    }

    fn pending(&self, slot: usize, fd: usize) -> bool {
        (fd * SG_PER_FD..((fd + 1) * SG_PER_FD).min(self.tags.len()))
            .any(|t| self.tags[t].on == Some(slot))
    }

    /// Read every finished command from one descriptor.
    fn collect(&mut self, slot: usize, fd: usize) {
        loop {
            // SAFETY: plain data, filled by the kernel.
            let mut h: SgIoHdr = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<SgIoHdr>();
            let n = unsafe {
                libc::read(
                    self.links[slot].files[fd].as_raw_fd(),
                    (&mut h as *mut SgIoHdr).cast(),
                    size,
                )
            };
            if n == size as isize {
                let tag = h.usr_ptr as usize;
                self.tags[tag].on = None;
                self.links[slot].inflight -= 1;
                self.finish(tag, slot, &h);
                continue;
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EAGAIN) {
                // Never expected with O_NONBLOCK. The commands' fate is unknown: they must not
                // be sent again, so they fail.
                let sg = self.cfg.paths.current(slot).1.sg;
                self.error(format!("{sg}: sg read failed: {error}"));
                let generation = self.links[slot].generation;
                self.cfg.paths.take_down(slot, generation, "sg read failed");
                for tag in fd * SG_PER_FD..((fd + 1) * SG_PER_FD).min(self.tags.len()) {
                    if self.tags[tag].on == Some(slot) {
                        self.tags[tag].on = None;
                        self.links[slot].inflight -= 1;
                        self.commit(tag, -libc::EIO);
                    }
                }
            }
            break;
        }
    }

    fn finish(&mut self, tag: usize, slot: usize, h: &SgIoHdr) {
        let t = &mut self.tags[tag];
        let (op, lba, len) = (t.op, t.lba, t.len as i32);
        let sense = t.cmd.sense[..usize::from(h.sb_len_wr).min(32)].to_vec();
        match scsi::classify(h, &sense) {
            Outcome::Ok => {}
            Outcome::Retry if t.retries < RETRIES => {
                t.retries += 1;
                return self.dispatch(tag);
            }
            Outcome::Path => {
                let reason = format!("{}: {}", self.describe(tag), scsi::describe(h, &sense));
                if self.path_failed(tag, slot, &reason) {
                    self.dispatch(tag);
                }
                return;
            }
            Outcome::Retry | Outcome::Fail => {
                self.error(format!(
                    "{}: {}",
                    self.describe(tag),
                    scsi::describe(h, &sense)
                ));
                return self.commit(tag, -libc::EIO);
            }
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

#[cfg(test)]
mod tests {
    use super::choose;

    #[test]
    fn path_choice() {
        // fewest commands wins
        assert_eq!(choose(&[true, true], &[3, 1], 0), Some(1));
        // ties take turns, starting at `start`
        assert_eq!(choose(&[true, true], &[2, 2], 0), Some(0));
        assert_eq!(choose(&[true, true], &[2, 2], 1), Some(1));
        // a path that is down is never chosen
        assert_eq!(choose(&[false, true], &[0, 9], 0), Some(1));
        assert_eq!(choose(&[false, false], &[0, 0], 0), None);
        assert_eq!(choose(&[], &[], 0), None);
    }
}
