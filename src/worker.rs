//! `sectorwrap run`: serve one drive as `/dev/ublkbN` over all its paths until stopped.
//! systemd runs it as `sectorwrap@<wwid>.service`.
//!
//! Every 5 s the worker looks for paths of the drive that are new, have come back or have
//! vanished. It checks a path through a descriptor it keeps open (the path's anchor, see
//! `paths.rs`): the drive's identity, TEST UNIT READY, capacity. Then it brings the path up and
//! the queues start using it.
//!
//! If a worker dies, the kernel keeps the block device and holds new I/O (ublk user recovery);
//! the next worker for the same key takes the device over and the kernel reissues what was in
//! flight. A takeover is refused, and the device removed so that its users see errors instead
//! of waiting, if the drive does not come back within 30 s or the worker died more than three
//! times within a minute.

use crate::device::{self, DrivePath};
use crate::log;
use crate::paths::{PathInfo, Paths, MAX_PATHS};
use crate::queue::{self, Queue};
use crate::scsi::{Capacity, Drive};
use crate::state::{PathState, State};
use crate::trailer::Geometry;
use crate::ublk::{self, Control, DevInfo, Params};
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEPTH: u16 = 64;
/// Largest request in bytes of payload.
const MAX_IO: usize = 512 << 10;
const WAIT_FOR_DRIVE: Duration = Duration::from_secs(30);
const MAX_RECOVERIES_PER_MINUTE: usize = 3;
const PATH_CHECK: Duration = Duration::from_secs(5);

struct Drv {
    wwid: String,
    /// The paths that answered, each with its anchor.
    paths: Vec<(DrivePath, Drive)>,
    cap: Capacity,
    geo: Geometry,
    write_cache: bool,
    max_io: usize,
}

pub fn run(spec: &str) -> Result<(), String> {
    let signals = block_signals();
    let mut ctl =
        Control::open().map_err(|e| format!("{}: {e} (is ublk_drv loaded?)", ublk::CONTROL))?;
    let me = std::process::id() as i32;
    let unit = crate::unit(spec);

    // The drive may not be there yet (boot, a path coming back): wait for it.
    let started = Instant::now();
    let drv = loop {
        match probe(spec) {
            Ok(drv) => break drv,
            Err(e) if started.elapsed() < WAIT_FOR_DRIVE => {
                if started.elapsed() < Duration::from_secs(1) {
                    log(5, &format!("waiting for {spec}: {e}"));
                }
                thread::sleep(Duration::from_secs(1));
            }
            Err(e) => {
                // A device left by a crashed worker would hold its I/O forever: remove it.
                if let Some(old) = State::all()
                    .into_iter()
                    .find(|s| s.key == spec || s.unit == unit)
                {
                    abandon(&mut ctl, &old, "the drive is not reachable");
                }
                return Err(e);
            }
        }
    };
    let key = drv.wwid.clone();
    let bytes = drv.cap.blocks * drv.geo.payload as u64;
    let physical = drv.geo.payload << drv.cap.per_physical_exp;
    let params = Params::basic(
        drv.geo.payload,
        physical,
        drv.max_io,
        bytes,
        drv.write_cache,
    );

    let mut state = State {
        key: key.clone(),
        unit,
        pid: me,
        bytes,
        write_cache: drv.write_cache,
        ..Default::default()
    };
    let takeover = match State::read(&key) {
        Some(old) => takeover(&mut ctl, &old, &params, me)?,
        None => None,
    };
    let queues = thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(4) as u16;
    let dev = match &takeover {
        Some(recoveries) => {
            let dev = State::read(&key).map(|s| s.dev).unwrap_or_default();
            state.recoveries = recoveries.clone();
            ctl.start_recovery(dev)
                .map_err(|e| format!("taking over /dev/ublkb{dev}: {e}"))?;
            dev
        }
        None => {
            let features = ctl.features().unwrap_or(0);
            let needed = ublk::F_USER_RECOVERY | ublk::F_USER_RECOVERY_REISSUE;
            if features & needed != needed {
                return Err("the kernel's ublk driver lacks user recovery".into());
            }
            let mut info = DevInfo {
                nr_hw_queues: queues,
                queue_depth: DEPTH,
                max_io_buf_bytes: drv.max_io as u32,
                dev_id: u32::MAX,
                ublksrv_pid: me,
                flags: ublk::F_CMD_IOCTL_ENCODE | needed | (features & ublk::F_SAFE_STOP_DEV),
                ublksrv_flags: ublk::OWNER_TAG,
                ..Default::default()
            };
            ctl.add(&mut info)
                .map_err(|e| format!("cannot create a ublk device: {e}"))?;
            if let Err(e) = ctl.set_params(info.dev_id, &params) {
                let _ = ctl.delete(info.dev_id);
                return Err(format!("ublk parameters: {e}"));
            }
            info.dev_id
        }
    };
    state.dev = dev;
    let name = format!("/dev/ublkb{dev} ← {key}");

    // Paths: bring up the ones that answered; their descriptors become the anchors.
    let paths = Paths::new(&name, usize::from(queues))
        .map_err(|e| fail(&mut ctl, &state, format!("eventfd: {e}")))?;
    let paths = Arc::new(paths);
    let mut anchors: Vec<Option<Drive>> = (0..MAX_PATHS).map(|_| None).collect();
    for (path, anchor) in drv.paths {
        if let Some(slot) = paths.bring_up(info(&path)) {
            anchors[slot] = Some(anchor);
        }
    }
    state.paths = path_states(&paths);
    state
        .write()
        .map_err(|e| fail(&mut ctl, &state, format!("{}: {e}", crate::state::DIR)))?;

    // Queues: each thread opens its sg descriptors, submits its fetch commands, then reports.
    let cdev = open_char_device(dev).map_err(|e| fail(&mut ctl, &state, e))?;
    let (ready_tx, ready_rx) = mpsc::channel();
    let mut threads = Vec::new();
    for q in 0..queues {
        let cfg = queue::Config {
            q,
            depth: DEPTH,
            cdev: cdev.as_raw_fd(),
            paths: Arc::clone(&paths),
            geo: drv.geo,
            max_io: drv.max_io,
            write_cache: drv.write_cache,
            name: name.clone(),
        };
        let ready = ready_tx.clone();
        threads.push(thread::spawn(move || match Queue::new(cfg) {
            Ok(queue) => {
                let _ = ready.send(Ok(()));
                queue.run();
            }
            Err(e) => {
                let _ = ready.send(Err(e));
            }
        }));
    }
    for _ in 0..queues {
        if let Err(e) = ready_rx.recv().unwrap_or(Err("queue thread died".into())) {
            return Err(fail(&mut ctl, &state, e));
        }
    }
    let started = match takeover {
        Some(_) => ctl.end_recovery(dev, me),
        None => ctl.start(dev, me),
    };
    started.map_err(|e| fail(&mut ctl, &state, format!("starting the device: {e}")))?;

    let cache = if drv.write_cache {
        "write-back (drive cache on)"
    } else {
        "write-through"
    };
    let what = if takeover.is_some() {
        "took over"
    } else {
        "serving"
    };
    let summary = format!(
        "{what} {name}: {} × {} B blocks, {:.2} TB, {cache}, {queues} queues × {DEPTH}",
        drv.cap.blocks,
        drv.geo.block,
        bytes as f64 / 1e12
    );
    log(6, &format!("{summary}; paths: {}", state.paths_text()));
    notify(&format!("READY=1\nSTATUS={}", status_line(&paths, &state)));

    // Run until a stop signal, or until the device was stopped from outside (`sectorwrap stop`).
    // Meanwhile watch the paths.
    // The path checks run in a thread of their own: a SCSI command to a path whose host
    // adapter is in error recovery waits until the recovery ends, however short its timeout.
    let check = Check {
        wwid: key.clone(),
        cap: drv.cap,
        geo: drv.geo,
        max_io: drv.max_io,
        name: name.clone(),
    };
    let checked_paths = Arc::clone(&paths);
    thread::Builder::new()
        .name("paths".into())
        .spawn(move || {
            let mut ignored: Vec<String> = Vec::new();
            loop {
                thread::sleep(PATH_CHECK);
                check.paths(&checked_paths, &mut anchors, &mut ignored);
            }
        })
        .map_err(|e| fail(&mut ctl, &state, format!("path check thread: {e}")))?;
    let reason = loop {
        if let Some(signal) = wait_signal(&signals, Duration::from_secs(1)) {
            break format!("signal {signal}");
        }
        if threads.iter().any(|t| t.is_finished()) {
            break "device stopped".to_owned();
        }
        let now = path_states(&paths);
        if now != state.paths {
            state.paths = now;
            if let Err(e) = state.write() {
                log(3, &format!("{name}: {}: {e}", crate::state::DIR));
            }
            notify(&format!("STATUS={}", status_line(&paths, &state)));
        }
    };
    notify("STOPPING=1");
    log(6, &format!("{name}: stopping ({reason})"));
    let _ = ctl.stop(dev);
    for t in threads {
        let _ = t.join();
    }
    drop(cdev);
    if let Err(e) = ctl.delete(dev) {
        log(3, &format!("{name}: cannot delete the device: {e}"));
    }
    State::remove(&key);
    log(6, &format!("{name}: stopped"));
    Ok(())
}

/// Find the drive and check every path to it: identity, readiness, block size, capacity; then
/// the write cache and the transfer limit. At least one path must answer.
fn probe(spec: &str) -> Result<Drv, String> {
    let wwid = device::resolve(spec)?.wwid;
    let mut answered: Vec<(DrivePath, Drive, Capacity)> = Vec::new();
    let mut errors = Vec::new();
    for path in device::paths_of(&wwid) {
        match check_path(&path, &wwid) {
            Ok((drive, cap)) => answered.push((path, drive, cap)),
            Err(e) => errors.push(e),
        }
    }
    let Some((first, drive, cap)) = answered.first() else {
        return Err(if errors.is_empty() {
            format!("no path to {wwid}")
        } else {
            errors.join("; ")
        });
    };
    let geo = Geometry::new(cap.block_size).ok_or(format!(
        "{}: {}-byte blocks are not supported",
        first.sg, cap.block_size
    ))?;
    let write_cache = drive
        .write_cache()
        .map_err(|e| format!("{}: MODE SENSE: {e}", first.sg))?;
    let cap = *cap;
    let mut paths = Vec::new();
    for (path, drive, c) in answered {
        if c.blocks != cap.blocks || c.block_size != cap.block_size {
            log(
                4,
                &format!(
                    "{}: another capacity than the first path; not used",
                    path.sg
                ),
            );
            continue;
        }
        paths.push((path, drive));
    }
    let max_io = paths
        .iter()
        .map(|(p, _)| max_io(p, geo))
        .min()
        .unwrap_or(MAX_IO);
    Ok(Drv {
        wwid,
        paths,
        cap,
        geo,
        write_cache,
        max_io,
    })
}

/// Open a path and check that it reaches the drive `wwid` and that the drive is ready.
/// Returns the open descriptor (the path's anchor) and the capacity.
fn check_path(path: &DrivePath, wwid: &str) -> Result<(Drive, Capacity), String> {
    let sg = &path.sg;
    let drive = Drive::open_for_check(sg).map_err(|e| format!("{sg}: {e}"))?;
    if !drive.has_wwid(wwid) {
        return Err(format!("{sg} does not reach {wwid}"));
    }
    // A path that has just come back reports a UNIT ATTENTION (reset, nexus loss) first.
    let mut ready = drive.test_unit_ready();
    for _ in 0..2 {
        if ready.is_ok() {
            break;
        }
        ready = drive.test_unit_ready();
    }
    ready.map_err(|e| format!("{sg}: TEST UNIT READY: {e}"))?;
    let cap = drive
        .capacity()
        .map_err(|e| format!("{sg}: READ CAPACITY: {e}"))?;
    Ok((drive, cap))
}

fn info(path: &DrivePath) -> PathInfo {
    PathInfo {
        id: path.id.clone(),
        sg: path.sg.clone(),
        hba_port: path.hba_port.clone().unwrap_or_default(),
    }
}

fn path_states(paths: &Paths) -> Vec<PathState> {
    paths
        .all()
        .into_iter()
        .map(|(p, up)| PathState {
            id: p.id,
            sg: p.sg,
            hba_port: p.hba_port,
            up,
        })
        .collect()
}

fn status_line(paths: &Paths, state: &State) -> String {
    format!(
        "{} of {} paths up: {}",
        paths.up_count(),
        paths.count(),
        state.paths_text()
    )
}

/// What a path must match to be used.
struct Check {
    wwid: String,
    cap: Capacity,
    geo: Geometry,
    max_io: usize,
    name: String,
}

impl Check {
    /// Take down paths whose device has vanished; check paths that are down or new and bring
    /// up those that pass. `ignored` remembers paths already reported as unusable.
    fn paths(&self, paths: &Paths, anchors: &mut [Option<Drive>], ignored: &mut Vec<String>) {
        let found = device::paths_of(&self.wwid);
        for slot in 0..paths.count() {
            let (generation, p) = paths.current(slot);
            if paths.is_up(slot) && !found.iter().any(|f| f.id == p.id && f.sg == p.sg) {
                paths.take_down(slot, generation, &format!("{} has vanished", p.sg));
            }
        }
        for path in found {
            if paths.slot_of(&path.id).is_some_and(|s| paths.is_up(s)) {
                continue;
            }
            let Ok((anchor, cap)) = check_path(&path, &self.wwid) else {
                continue; // still down; checked again in 5 s
            };
            let unusable = if cap.blocks != self.cap.blocks || cap.block_size != self.cap.block_size
            {
                Some("another capacity")
            } else if max_io(&path, self.geo) < self.max_io {
                Some("a smaller transfer limit")
            } else {
                None
            };
            let slot = match unusable {
                Some(_) => None,
                None => paths.bring_up(info(&path)),
            };
            match slot {
                Some(slot) => {
                    // the old anchor closes only now, after the generation has moved on
                    anchors[slot] = Some(anchor);
                    ignored.retain(|id| *id != path.id);
                    log(
                        5,
                        &format!(
                            "{}: path {} ({}) is up, {} of {} paths up",
                            self.name,
                            path.id,
                            path.sg,
                            paths.up_count(),
                            paths.count()
                        ),
                    );
                }
                None if !ignored.contains(&path.id) => {
                    ignored.push(path.id.clone());
                    let why = unusable.unwrap_or("more paths than sectorwrap uses");
                    log(
                        4,
                        &format!(
                            "{}: path {} ({}) not used: {why}",
                            self.name, path.id, path.sg
                        ),
                    );
                }
                None => {}
            }
        }
    }
}

/// Largest request: 512 KiB of payload, less if the host adapter cannot transfer that much.
fn max_io(path: &DrivePath, geo: Geometry) -> usize {
    let name = path.sg.trim_start_matches("/dev/");
    let limit = std::fs::read_dir(format!("/sys/class/scsi_generic/{name}/device/block"))
        .ok()
        .and_then(|mut d| d.next()?.ok())
        .and_then(|e| std::fs::read_to_string(e.path().join("queue/max_hw_sectors_kb")).ok())
        .and_then(|t| t.trim().parse::<usize>().ok())
        .map_or(usize::MAX, |kb| kb * 1024 / geo.block * geo.payload);
    MAX_IO.min(limit) / 4096 * 4096
}

/// May the device left behind by a dead worker be taken over? Returns the takeover history.
fn takeover(
    ctl: &mut Control,
    old: &State,
    params: &Params,
    me: i32,
) -> Result<Option<Vec<u64>>, String> {
    let dev = old.dev;
    let Ok(mut info) = ctl.info(dev) else {
        State::remove(&old.key);
        return Ok(None); // the device is gone
    };
    if info.ublksrv_flags != ublk::OWNER_TAG {
        State::remove(&old.key);
        return Ok(None); // the ID belongs to someone else by now
    }
    if info.state == ublk::S_DEV_LIVE && alive(info.ublksrv_pid) && info.ublksrv_pid != me {
        return Err(format!(
            "/dev/ublkb{dev} is still served by process {}",
            info.ublksrv_pid
        ));
    }
    // The old worker is gone; the kernel quiesces the device once its descriptors are closed.
    let deadline = Instant::now() + Duration::from_secs(10);
    while info.state == ublk::S_DEV_LIVE && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
        info = ctl.info(dev).map_err(|e| format!("/dev/ublkb{dev}: {e}"))?;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut recoveries: Vec<u64> = old
        .recoveries
        .iter()
        .copied()
        .filter(|t| now.saturating_sub(*t) < 60)
        .collect();
    recoveries.push(now);
    let same = ctl.params(dev).is_ok_and(|p| {
        p.dev_sectors == params.dev_sectors && p.logical_bs_shift == params.logical_bs_shift
    });
    let refuse = if info.state != ublk::S_DEV_QUIESCED {
        Some(format!("the device is {}", ublk::state_name(info.state)))
    } else if !same {
        Some("the drive's geometry changed".to_owned())
    } else if recoveries.len() > MAX_RECOVERIES_PER_MINUTE {
        Some(format!(
            "the worker died {} times within a minute",
            recoveries.len()
        ))
    } else {
        None
    };
    if let Some(reason) = refuse {
        abandon(ctl, old, &reason);
        return Ok(None);
    }
    log(
        4,
        &format!(
            "taking over /dev/ublkb{dev} from a worker that died (takeover {} this minute)",
            recoveries.len()
        ),
    );
    Ok(Some(recoveries))
}

/// Remove a device that cannot be taken over, so that its users get errors instead of waiting.
fn abandon(ctl: &mut Control, old: &State, reason: &str) {
    log(
        3,
        &format!(
            "removing /dev/ublkb{} ({}): {reason}; pending and new I/O fails",
            old.dev, old.key
        ),
    );
    let _ = ctl.stop(old.dev);
    let _ = ctl.delete(old.dev);
    State::remove(&old.key);
}

/// Setting up failed after the device was created or taken over: remove it.
fn fail(ctl: &mut Control, state: &State, error: String) -> String {
    abandon(ctl, state, &error);
    error
}

fn open_char_device(dev: u32) -> Result<File, String> {
    let path = format!("/dev/ublkc{dev}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        // udev creates the node shortly after the device was added
        match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => return Ok(file),
            Err(e) if Instant::now() > deadline => return Err(format!("{path}: {e}")),
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks whether the process exists.
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

/// Block the stop signals in every thread; the main thread waits for them.
fn block_signals() -> libc::sigset_t {
    // SAFETY: plain signal-set manipulation on a local set.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    }
}

fn wait_signal(set: &libc::sigset_t, timeout: Duration) -> Option<i32> {
    let ts = libc::timespec {
        tv_sec: timeout.as_secs() as libc::time_t,
        tv_nsec: 0,
    };
    // SAFETY: waits for one of the blocked signals in `set`.
    let signal = unsafe { libc::sigtimedwait(set, std::ptr::null_mut(), &ts) };
    (signal > 0).then_some(signal)
}

/// Tell systemd (Type=notify) about readiness and status.
fn notify(message: &str) {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let path = path.to_string_lossy().into_owned();
    let addr = match path.strip_prefix('@') {
        Some(name) => SocketAddr::from_abstract_name(name.as_bytes()),
        None => SocketAddr::from_pathname(&path),
    };
    if let (Ok(socket), Ok(addr)) = (UnixDatagram::unbound(), addr) {
        let _ = socket.send_to_addr(message.as_bytes(), &addr);
    }
}
