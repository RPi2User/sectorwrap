//! sectorwrap: SCSI disks with 528-byte (and similar) blocks as ordinary Linux block devices.
//! Every block carries a CRC32C and its own LBA, checked on every read.

mod device;
mod paths;
mod queue;
mod scsi;
mod state;
mod trailer;
mod ublk;
mod worker;

use state::State;
use std::io::Write;
use std::process::{Command, ExitCode};
use std::time::Instant;
use trailer::Geometry;

const USAGE: &str = "\
usage: sectorwrap status
       sectorwrap start DRIVE...        map drives now (systemd unit sectorwrap@WWID)
       sectorwrap stop [--force] DEV... unmap; refuses devices in use unless --force
       sectorwrap enable DRIVE...       map now and at every boot
       sectorwrap disable DRIVE...      no longer map at boot (does not stop)
       sectorwrap format [--yes] DRIVE  zero the whole drive (destroys all data)
       sectorwrap run DRIVE             serve in the foreground (used by systemd)

DRIVE: any path to a drive: /dev/sgN, /dev/sdX, a /dev/disk/by-* link, a drive port
       address (0x5000...), or the drive's WWID (naa....). A drive is always served over
       all its paths. DEV: a DRIVE or /dev/ublkbN.";

/// Log line for the journal: `<priority>message` (3 error, 4 warning, 5 notice, 6 info).
pub fn log(priority: u8, message: &str) {
    let _ = writeln!(std::io::stderr(), "<{priority}>{message}");
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("run") {
        // `sectorwrap status | head` ends quietly, like any Unix tool. The worker keeps
        // ignoring SIGPIPE: a restarted journal must not take it down.
        // SAFETY: restores the default action of one signal before any thread exists.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    let flag = |f: &str| args.iter().any(|a| a == f);
    let operands: Vec<&str> = args
        .iter()
        .skip(1)
        .filter(|a| !a.starts_with("--"))
        .map(String::as_str)
        .collect();
    let result = match (args.first().map(String::as_str), operands.as_slice()) {
        (Some("status") | None, []) => status(),
        (Some("start"), [_, ..]) => each(&operands, start),
        (Some("stop"), [_, ..]) => each(&operands, |d| stop(d, flag("--force"))),
        (Some("enable"), [_, ..]) => each(&operands, |d| {
            systemctl(&["enable"], d).and_then(|_| start(d))
        }),
        (Some("disable"), [_, ..]) => each(&operands, disable),
        (Some("format"), [drive]) => format(drive, flag("--yes")),
        (Some("run"), [drive]) => worker::run(drive),
        _ => Err(USAGE.to_owned()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sectorwrap: {e}");
            ExitCode::FAILURE
        }
    }
}

fn each(items: &[&str], mut f: impl FnMut(&str) -> Result<(), String>) -> Result<(), String> {
    let mut failed = false;
    for item in items {
        if let Err(e) = f(item) {
            eprintln!("sectorwrap: {e}");
            failed = true;
        }
    }
    if failed {
        Err("not every device succeeded".into())
    } else {
        Ok(())
    }
}

pub fn unit(instance: &str) -> String {
    format!("sectorwrap@{instance}.service")
}

/// Run `systemctl <args> sectorwrap@<wwid>.service` for a drive; returns the WWID.
fn systemctl(args: &[&str], drive: &str) -> Result<String, String> {
    let key = device::resolve(drive)?.wwid;
    let ok = Command::new("systemctl")
        .args(args)
        .arg(unit(&key))
        .status()
        .map_err(|e| format!("systemctl: {e}"))?;
    if !ok.success() {
        return Err(format!(
            "systemctl {} {} failed",
            args.join(" "),
            unit(&key)
        ));
    }
    Ok(key)
}

/// sectorwrap 0.1 named units and state files after a path (drive port address): disable
/// those too, so that an old unit does not map the drive at boot.
fn disable(drive: &str) -> Result<(), String> {
    let key = systemctl(&["disable"], drive)?;
    for path in device::paths_of(&key) {
        let old = unit(&path.id);
        let enabled = Command::new("systemctl")
            .args(["--quiet", "is-enabled", &old])
            .status()
            .is_ok_and(|s| s.success());
        if enabled {
            let _ = Command::new("systemctl").args(["disable", &old]).status();
        }
    }
    Ok(())
}

fn start(drive: &str) -> Result<(), String> {
    let path = device::resolve(drive)?;
    let key = path.wwid.clone();
    if let Some(s) = State::read(&key) {
        println!(
            "{} already serves {} ({})",
            s.block_device(),
            key,
            s.paths_text()
        );
        return Ok(());
    }
    if let Some(s) = State::all()
        .into_iter()
        .find(|s| s.paths.iter().any(|p| p.sg == path.sg || p.id == path.id))
    {
        return Err(format!(
            "{}: drive {} is mapped by an older sectorwrap as {} ({}); stop it first",
            path.sg,
            key,
            s.block_device(),
            s.unit
        ));
    }
    let cap = scsi::Drive::open(&path.sg)
        .and_then(|d| d.capacity())
        .map_err(|e| format!("{}: {e}", path.sg))?;
    if Geometry::new(cap.block_size).is_none() {
        return Err(format!(
            "{}: {}-byte blocks are not supported",
            path.sg, cap.block_size
        ));
    }
    let status = Command::new("systemctl")
        .args(["start", &unit(&key)])
        .status()
        .map_err(|e| format!("systemctl: {e}"))?;
    match State::read(&key) {
        Some(s) if status.success() => {
            println!("{} ← {} ({})", s.block_device(), key, s.paths_text());
            Ok(())
        }
        _ => Err(format!(
            "{} did not start; see: journalctl -u {}",
            unit(&key),
            unit(&key)
        )),
    }
}

fn stop(dev: &str, force: bool) -> Result<(), String> {
    let all = State::all();
    let named = |s: &State| {
        s.block_device() == dev
            || s.key == dev
            || s.paths.iter().any(|p| p.sg == dev || p.id == dev)
    };
    let s = match all.iter().find(|s| named(s)).cloned() {
        Some(s) => s,
        None => {
            let path = device::resolve(dev)?;
            all.into_iter()
                .find(|s| s.key == path.wwid || s.paths.iter().any(|p| p.id == path.id))
                .ok_or(format!("{dev} is not mapped"))?
        }
    };
    let mut ctl = ublk::Control::open().map_err(|e| format!("{}: {e}", ublk::CONTROL))?;
    // udev opens a new device for a moment to probe it: retry a busy device for 3 s
    let mut stopped = if force {
        ctl.stop(s.dev)
    } else {
        ctl.try_stop(s.dev)
    };
    for _ in 0..30 {
        if force || !matches!(&stopped, Err(e) if e.raw_os_error() == Some(libc::EBUSY)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        stopped = ctl.try_stop(s.dev);
    }
    match stopped {
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
            return Err(format!(
                "{} is in use (mounted, part of md/LVM, or open); release it first or use --force",
                s.block_device()
            ))
        }
        Err(e) if e.raw_os_error() != Some(libc::ENODEV) => {
            return Err(format!("{}: {e}", s.block_device()))
        }
        _ => {}
    }
    let unit = if s.unit.is_empty() {
        unit(&s.key)
    } else {
        s.unit.clone()
    };
    let _ = Command::new("systemctl").args(["stop", &unit]).status();
    if State::read(&s.key).is_some() {
        // no worker cleaned up (it was not running): remove the device here
        let _ = ctl.delete(s.dev);
        State::remove(&s.key);
    }
    println!("stopped {} ({})", s.block_device(), s.key);
    Ok(())
}

fn status() -> Result<(), String> {
    let mapped = State::all();
    let mut ctl = ublk::Control::open().ok();
    if mapped.is_empty() {
        println!("no drives mapped");
    } else {
        println!(
            "{:<12} {:<22} {:>9}  {:<14} {:<6} PATHS",
            "DEVICE", "DRIVE", "SIZE", "CACHE", "STATE"
        );
        for s in &mapped {
            let info = ctl.as_mut().and_then(|c| c.info(s.dev).ok());
            let state = match info {
                Some(i) if i.ublksrv_flags == ublk::OWNER_TAG => ublk::state_name(i.state),
                _ => "gone",
            };
            let cache = if s.write_cache {
                "write-back"
            } else {
                "write-through"
            };
            println!(
                "{:<12} {:<22} {:>9}  {:<14} {:<6} {}",
                s.block_device(),
                s.key,
                size(s.bytes),
                cache,
                state,
                s.paths_text()
            );
        }
    }
    // unmapped drives that sectorwrap can serve, each with all its paths
    let mut drives: Vec<(String, Vec<device::DrivePath>)> = Vec::new();
    for p in device::all() {
        if mapped.iter().any(|s| s.key == p.wwid) {
            continue;
        }
        match drives.iter_mut().find(|(wwid, _)| *wwid == p.wwid) {
            Some((_, paths)) => paths.push(p),
            None => drives.push((p.wwid.clone(), vec![p])),
        }
    }
    let mut free = Vec::new();
    for (wwid, paths) in drives {
        let cap = paths
            .iter()
            .find_map(|p| scsi::Drive::open(&p.sg).and_then(|d| d.capacity()).ok());
        if let Some(cap) = cap {
            if let Some(geo) = Geometry::new(cap.block_size) {
                free.push((wwid, paths, cap, geo));
            }
        }
    }
    if !free.is_empty() {
        println!("\nunmapped drives:");
        println!("{:<22} {:>6} {:>9}  PATHS", "DRIVE", "BLOCK", "SIZE");
        for (wwid, paths, cap, geo) in free {
            let bytes = cap.blocks * geo.payload as u64;
            let paths: Vec<String> = paths
                .iter()
                .map(|p| {
                    let sg = p.sg.trim_start_matches("/dev/");
                    match &p.hba_port {
                        Some(port) => format!("{sg} {port}"),
                        None => sg.to_owned(),
                    }
                })
                .collect();
            println!(
                "{:<22} {:>6} {:>9}  {}",
                wwid,
                cap.block_size,
                size(bytes),
                paths.join(", ")
            );
        }
    }
    Ok(())
}

fn size(bytes: u64) -> String {
    format!("{:.2} TB", bytes as f64 / 1e12)
}

/// Zero the drive. sectorwrap reads an all-zero block as unwritten, so a zeroed drive is ready.
fn format(drive: &str, yes: bool) -> Result<(), String> {
    let path = device::resolve(drive)?;
    if let Some(s) = State::all()
        .into_iter()
        .find(|s| s.key == path.wwid || s.paths.iter().any(|p| p.id == path.id))
    {
        return Err(format!(
            "drive {} is mapped as {}; stop it first",
            path.wwid,
            s.block_device()
        ));
    }
    let d = scsi::Drive::open(&path.sg).map_err(|e| format!("{}: {e}", path.sg))?;
    let cap = d.capacity().map_err(|e| format!("{}: {e}", path.sg))?;
    let geo = Geometry::new(cap.block_size).ok_or(format!(
        "{}: {}-byte blocks are not supported",
        path.sg, cap.block_size
    ))?;
    println!(
        "{} ({}): {} blocks of {} bytes, {} for sectorwrap. Formatting destroys all data on it.",
        path.sg,
        path.wwid,
        cap.blocks,
        cap.block_size,
        size(cap.blocks * geo.payload as u64)
    );
    if !yes {
        let name = path.sg.trim_start_matches("/dev/");
        print!("Type '{name}' to format: ");
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        std::io::stdin()
            .read_line(&mut answer)
            .map_err(|e| e.to_string())?;
        if answer.trim() != name {
            return Err("not formatted".into());
        }
    }
    // WRITE SAME with UNMAP deallocates; that reads back as zeros only with LBPRZ.
    let field = |page: &Option<Vec<u8>>, from: usize, to: usize| -> u64 {
        page.as_ref()
            .and_then(|p| p.get(from..to))
            .map_or(0, |b| b.iter().fold(0, |v, x| v << 8 | u64::from(*x)))
    };
    let limits = d.vpd(0xb0);
    let lbpws = d
        .vpd(0xb2)
        .and_then(|p| p.get(5).copied())
        .is_some_and(|f| f & 0x40 != 0);
    let mut unmap = cap.lbpme && cap.lbprz && lbpws;
    let chunk = |unmap: bool| -> u64 {
        let max_unmap = if unmap { field(&limits, 20, 24) } else { 0 };
        let group = 1u64 << cap.per_physical_exp;
        let limit = [max_unmap, field(&limits, 36, 44), 0x8_0000]
            .into_iter()
            .filter(|v| *v > 0)
            .min()
            .unwrap_or(0x8_0000);
        (limit / group * group).max(group)
    };
    let started = Instant::now();
    let mut lba = 0;
    let mut reported = Instant::now();
    while lba < cap.blocks {
        let count = (cap.blocks - lba).min(chunk(unmap));
        match d.write_same_zero(lba, count as u32, unmap, cap.block_size) {
            Ok(()) => lba += count,
            Err(e) if unmap && lba == 0 => {
                println!("WRITE SAME with UNMAP failed ({e}); writing zeros instead");
                unmap = false;
            }
            Err(e) => return Err(format!("{}: WRITE SAME at block {lba}: {e}", path.sg)),
        }
        if reported.elapsed().as_secs() >= 1 || lba == cap.blocks {
            reported = Instant::now();
            print!("\r{:5.1} %", lba as f64 * 100.0 / cap.blocks as f64);
            let _ = std::io::stdout().flush();
        }
    }
    println!();
    d.synchronize_cache()
        .map_err(|e| format!("{}: {e}", path.sg))?;
    // read back 64 blocks spread over the drive: all must be zero
    let mut buf = vec![0u8; cap.block_size];
    for i in 0..64u64 {
        let block = i * (cap.blocks - 1) / 63;
        d.read(block, 1, &mut buf)
            .map_err(|e| format!("{}: reading block {block}: {e}", path.sg))?;
        if buf.iter().any(|b| *b != 0) {
            return Err(format!(
                "{}: block {block} is not zero after formatting",
                path.sg
            ));
        }
    }
    let method = if unmap {
        "WRITE SAME + UNMAP"
    } else {
        "WRITE SAME"
    };
    println!(
        "{} formatted in {:.0} s ({method}), verified",
        path.sg,
        started.elapsed().as_secs_f64()
    );
    Ok(())
}
