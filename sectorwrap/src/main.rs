use clap::{Parser, Subcommand};
use sectorwrap_core::sgio::{SgAsync, SgIoBackend};
use sectorwrap_core::Geometry;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

const STATE_DIR: &str = "/run/sectorwrap";
const STATE_FILE: &str = "/run/sectorwrap/mappings";
const UBLK_CONTROL: &str = "/dev/ublk-control";
const WORKER_NAME: &str = "sectorwrap-ublk";

#[derive(Parser, Debug)]
#[command(
    name = "sectorwrap",
    about = "Manage protected ublk mappings for SCSI disks"
)]
struct Cli {
    #[command(subcommand)]
    command: CommandLine,
}

#[derive(Subcommand, Debug)]
enum CommandLine {
    Status,
    Format {
        #[arg(long)]
        yes: bool,
        #[arg(long, help = "Only format this many logical sectors")]
        sectors: Option<u64>,
        devices: Vec<PathBuf>,
    },
    Start {
        #[arg(long, help = "Expose at most this many logical sectors")]
        sectors: Option<u64>,
        #[arg(long, default_value_t = 4, help = "Number of independent ublk queues")]
        queues: u16,
        #[arg(
            long,
            help = "Skip LBA/CRC validation on reads; writes remain protected"
        )]
        raw_payload: bool,
        devices: Vec<PathBuf>,
    },
    Stop {
        device: PathBuf,
    },
}

#[derive(Debug, Clone)]
struct Mapping {
    sg: String,
    ublk: String,
    id: i32,
    pid: u32,
}

fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        CommandLine::Status => status(),
        CommandLine::Format {
            yes,
            sectors,
            devices,
        } => format_devices(yes, sectors, &devices),
        CommandLine::Start {
            sectors,
            queues,
            raw_payload,
            devices,
        } => start_devices(sectors, queues, raw_payload, &devices),
        CommandLine::Stop { device } => stop_device(&device),
    };
    if let Err(error) = result {
        eprintln!("sectorwrap: {error}");
        std::process::exit(1);
    }
}

fn format_devices(
    yes: bool,
    sector_limit: Option<u64>,
    devices: &[PathBuf],
) -> Result<(), Box<dyn std::error::Error>> {
    if devices.is_empty() {
        return Err("format requires at least one /dev/sgX device".into());
    }
    if sector_limit == Some(0) {
        return Err("--sectors must be greater than zero".into());
    }
    let mappings = read_mappings()?;
    let mut plans = Vec::new();
    for path in devices {
        check_not_mapped(path.to_str().ok_or("invalid device path")?, &mappings)
            .map_err(|e| format!("{e}; stop it first"))?;
        let mut probe = SgIoBackend::open(
            path.to_str().ok_or("invalid device path")?,
            Geometry::for_sector_size(528)?,
        )
        .map_err(|e| format!("{path:?}: {e}"))?;
        let (capacity, block_size) = probe.capacity().map_err(|e| format!("{path:?}: {e}"))?;
        if block_size == 512 {
            return Err(format!("{path:?}: native 512-byte media must not be formatted").into());
        }
        let geometry = Geometry::for_sector_size(block_size)?;
        let sectors = sector_limit.unwrap_or(capacity);
        if sectors > capacity {
            return Err(format!("{path:?}: --sectors exceeds the device capacity").into());
        }
        plans.push((path, sectors, block_size, geometry));
    }
    println!("! WARNING POTENTIAL DATA LOSS !");
    println!("Formatting Devices");
    for (path, _, _, _) in &plans {
        println!("   - {}", path.display());
    }
    match sector_limit {
        Some(limit) => {
            println!("The first {limit} logical sectors of every device will be zeroed.")
        }
        None => println!("Every logical sector of every device will be zeroed."),
    }
    if !yes {
        print!("Confirm? (y/N) ");
        io::stdout().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if !answer.trim().eq_ignore_ascii_case("y") {
            println!("Aborted.");
            return Ok(());
        }
    }
    for (path, sectors, block_size, geometry) in plans {
        println!(
            "Formatting {}: {} sectors x {} bytes, payload {} bytes, protection {:?}",
            path.display(),
            sectors,
            block_size,
            geometry.payload_bytes,
            geometry.protection
        );
        let mut backend = SgIoBackend::open(path.to_str().ok_or("invalid device path")?, geometry)?;
        backend.capacity()?;
        let started = std::time::Instant::now();
        let method = backend.format(sectors)?;
        println!(
            "Format completed: {} ({method}, {:.0} s; sample read back as zero)",
            path.display(),
            started.elapsed().as_secs_f64()
        );
    }
    Ok(())
}

fn start_devices(
    sector_limit: Option<u64>,
    queues: u16,
    raw_payload: bool,
    devices: &[PathBuf],
) -> Result<(), Box<dyn std::error::Error>> {
    if devices.is_empty() {
        return Err("start requires at least one /dev/sgX device".into());
    }
    if sector_limit == Some(0) {
        return Err("--sectors must be greater than zero".into());
    }
    if queues == 0 {
        return Err("--queues must be greater than zero".into());
    }
    fs::create_dir_all(STATE_DIR)?;
    ensure_ublk_driver()?;
    let mut mappings = read_mappings()?;
    let worker = std::env::current_exe()?.with_file_name(WORKER_NAME);
    for path in devices {
        let sg = path.to_str().ok_or("invalid device path")?.to_owned();
        check_not_mapped(&sg, &mappings)?;
        let mut probe = SgIoBackend::open(&sg, Geometry::for_sector_size(528)?)?;
        let (capacity, block_size) = probe.capacity()?;
        let geometry = if block_size == 512 {
            None
        } else {
            Some(Geometry::for_sector_size(block_size)?)
        };
        let sectors = sector_limit.unwrap_or(capacity);
        if sectors > capacity {
            return Err(format!("{sg}: --sectors exceeds the device capacity").into());
        }
        let sector_size = geometry.map(|g| g.physical_bytes).unwrap_or(512);
        let id = next_id(&mappings);
        let mut command = Command::new(&worker);
        command
            .arg("--device")
            .arg(&sg)
            .arg("--sector-size")
            .arg(sector_size.to_string())
            .arg("--id")
            .arg(id.to_string())
            .arg("--queues")
            .arg(queues.to_string())
            .arg("--depth")
            .arg("64");
        if raw_payload {
            command.arg("--raw-payload");
        }
        if let Some(sector_limit) = sector_limit {
            command.arg("--sectors").arg(sector_limit.to_string());
        }
        // The worker's diagnostics go to a log file, not to the caller's terminal: a terminal
        // that goes away (SSH logout) must not break the worker.
        let log = log_path(id);
        let mut log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .map_err(|e| format!("{log}: {e}"))?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        writeln!(
            log_file,
            "--- start {sg} as /dev/ublkb{id} (unix time {now})"
        )?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file));
        // SAFETY: setsid is async-signal-safe. A new session detaches the worker from the
        // caller's terminal, so neither Ctrl-C nor a hangup there reaches it.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut child = command.spawn().map_err(|e| format!("start {sg}: {e}"))?;
        let ublk = format!("/dev/ublkb{id}");
        for _ in 0..100 {
            if Path::new(&ublk).exists() {
                break;
            }
            if let Some(status) = child.try_wait()? {
                return Err(format!(
                    "worker for {sg} exited ({status}) before creating {ublk}{}",
                    log_tail(&log)
                )
                .into());
            }
            thread::sleep(Duration::from_millis(100));
        }
        if !Path::new(&ublk).exists() {
            unsafe {
                libc::kill(child.id() as i32, libc::SIGTERM);
            }
            return Err(format!("timed out waiting for {ublk}{}", log_tail(&log)).into());
        }
        mappings.push(Mapping {
            sg: sg.clone(),
            ublk: ublk.clone(),
            id,
            pid: child.id(),
        });
        // Record every running worker at once, so a failure with a later device does not
        // leave an earlier worker unrecorded.
        write_mappings(&mappings)?;
        println!("{sg} -> {ublk} (log {log})");
    }
    Ok(())
}

fn stop_device(device: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let wanted = device.to_string_lossy();
    let mut mappings = read_mappings()?;
    let index = mappings
        .iter()
        .position(|mapping| mapping.ublk == wanted)
        .ok_or_else(|| format!("{wanted} is not managed by sectorwrap"))?;
    let mapping = mappings[index].clone();
    // Only signal the PID if it still is our worker; after a crash it may have been reused.
    let was_running = worker_running(mapping.pid);
    if was_running {
        unsafe {
            libc::kill(mapping.pid as i32, libc::SIGTERM);
        }
        let mut stopped = false;
        for _ in 0..100 {
            if !worker_running(mapping.pid) {
                stopped = true;
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        if !stopped {
            return Err(format!("worker {} did not stop; mapping was kept", mapping.pid).into());
        }
    } else {
        eprintln!(
            "worker {} is not running; removing the stale mapping",
            mapping.pid
        );
    }
    // A worker that stops normally deletes its device on the way out; wait until the kernel
    // has released the ID, so an immediate `start` cannot collide with it.
    for _ in 0..if was_running { 50 } else { 0 } {
        if !ublk_id_in_use(mapping.id) {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    // A worker that crashed or was killed leaves its device behind.
    if ublk_id_in_use(mapping.id) {
        match delete_orphaned_device(mapping.id, mapping.pid) {
            Ok(true) => println!(
                "Deleted ublk device {} left behind by worker {}.",
                mapping.id, mapping.pid
            ),
            Ok(false) => eprintln!(
                "warning: ublk device {} is live or recoverable; left in place",
                mapping.id
            ),
            Err(error) => eprintln!(
                "warning: the kernel still holds ublk device {} ({error}); `start` will use another ID",
                mapping.id
            ),
        }
    }
    mappings.remove(index);
    write_mappings(&mappings)?;
    println!("Stopped {}. {} is IDLE.", mapping.ublk, mapping.sg);
    Ok(())
}

fn status() -> Result<(), Box<dyn std::error::Error>> {
    println!("SCSI devices:");
    let mut entries = fs::read_dir("/dev")?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("sg"))
        .collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let mut probe = match SgIoBackend::open(
            path.to_str().unwrap_or_default(),
            Geometry::for_sector_size(528)?,
        ) {
            Ok(value) => value,
            Err(error) => {
                println!("  {}  unavailable ({error})", path.display());
                continue;
            }
        };
        match probe.capacity() {
            Ok((sectors, block_size)) => println!(
                "  {}  {} B  {} sectors  {}",
                path.display(),
                block_size,
                sectors,
                capacity_string(sectors, block_size)
            ),
            Err(error) => println!("  {}  probe failed ({error})", path.display()),
        }
    }
    println!("\nActive mappings:");
    let mappings = read_mappings()?;
    for mapping in &mappings {
        println!(
            "  {} -> {}  pid={}  {}  log {}",
            mapping.sg,
            mapping.ublk,
            mapping.pid,
            if worker_running(mapping.pid) {
                "running"
            } else {
                "stale"
            },
            log_path(mapping.id)
        );
    }
    let mut unmanaged: Vec<i32> = fs::read_dir("/sys/class/ublk-char")
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()?
                .strip_prefix("ublkc")?
                .parse()
                .ok()
        })
        .filter(|id| mappings.iter().all(|mapping| mapping.id != *id))
        .collect();
    unmanaged.sort_unstable();
    if !unmanaged.is_empty() {
        println!("\nOther ublk devices (not managed by sectorwrap, or left behind by a crash):");
        for id in unmanaged {
            println!("  /dev/ublkc{id}");
        }
    }
    Ok(())
}

fn capacity_string(sectors: u64, bytes: usize) -> String {
    let total = sectors.saturating_mul(bytes as u64);
    format!("{total} bytes ({:.1} GiB)", total as f64 / 1_073_741_824.0)
}

/// Refuse a device that is mapped already, also when the mapping uses another path
/// (a dual-ported drive appears as one sg device per port).
fn check_not_mapped(sg: &str, mappings: &[Mapping]) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(mapping) = mappings.iter().find(|mapping| mapping.sg == sg) {
        return Err(format!("{sg} is mapped as {}", mapping.ublk).into());
    }
    let Some(wanted) = device_identity(sg) else {
        eprintln!("warning: {sg} reports no device identity; only its path is checked");
        return Ok(());
    };
    for mapping in mappings {
        if device_identity(&mapping.sg).as_deref() == Some(wanted.as_str()) {
            return Err(format!(
                "{sg} is another path to {} ({wanted}), which is mapped as {}",
                mapping.sg, mapping.ublk
            )
            .into());
        }
    }
    Ok(())
}

fn device_identity(sg: &str) -> Option<String> {
    SgAsync::open(sg).ok()?.identity()
}

/// Load ublk_drv if its control device is missing.
fn ensure_ublk_driver() -> Result<(), Box<dyn std::error::Error>> {
    if Path::new(UBLK_CONTROL).exists() {
        return Ok(());
    }
    let result = Command::new("modprobe").arg("ublk_drv").status();
    for _ in 0..50 {
        if Path::new(UBLK_CONTROL).exists() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    let detail = match result {
        Ok(status) => status.to_string(),
        Err(error) => error.to_string(),
    };
    Err(
        format!("{UBLK_CONTROL} is missing and `modprobe ublk_drv` did not create it ({detail})")
            .into(),
    )
}

/// True if `pid` is a live (not zombie) sectorwrap worker.
fn worker_running(pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // "pid (comm) state ...": comm may contain spaces, the state follows the last ')'
    let Some((head, tail)) = stat.rsplit_once(')') else {
        return false;
    };
    let comm = head
        .split_once('(')
        .map(|(_, comm)| comm)
        .unwrap_or_default();
    let state = tail.trim_start().chars().next().unwrap_or('X');
    comm == WORKER_NAME && !matches!(state, 'Z' | 'X' | 'x')
}

/// Delete ublk device `id`, left behind by worker `pid`, if nobody can use it any more: the
/// kernel reports it dead with no server process, and it was not created for user recovery.
/// Returns false, and leaves the device alone, if it is live or recoverable.
#[cfg(feature = "ublk")]
fn delete_orphaned_device(id: i32, pid: u32) -> Result<bool, String> {
    use libublk::sys::{UBLK_F_USER_RECOVERY, UBLK_S_DEV_DEAD};
    let ctrl = libublk::ctrl::UblkCtrl::new_simple(id).map_err(|e| format!("{e:?}"))?;
    let info = ctrl.dev_info();
    // When its server exits, the kernel marks the device dead and clears the server PID.
    let no_server = info.ublksrv_pid <= 0 || u32::try_from(info.ublksrv_pid).ok() == Some(pid);
    let dead = u32::from(info.state) == UBLK_S_DEV_DEAD;
    let recoverable = info.flags & u64::from(UBLK_F_USER_RECOVERY) != 0;
    if !dead || !no_server || recoverable || worker_running(pid) {
        return Ok(false);
    }
    ctrl.del_dev()
        .map_err(|e| format!("delete failed: {e:?}"))?;
    Ok(true)
}

#[cfg(not(feature = "ublk"))]
fn delete_orphaned_device(_id: i32, _pid: u32) -> Result<bool, String> {
    Err("this build has no ublk support".to_owned())
}

/// The kernel still has a ublk device with this ID (also one whose worker died).
fn ublk_id_in_use(id: i32) -> bool {
    Path::new(&format!("/sys/class/ublk-char/ublkc{id}")).exists()
        || Path::new(&format!("/dev/ublkb{id}")).exists()
}

fn next_id(mappings: &[Mapping]) -> i32 {
    (0..1024)
        .find(|id| mappings.iter().all(|mapping| mapping.id != *id) && !ublk_id_in_use(*id))
        .unwrap_or(0)
}

fn log_path(id: i32) -> String {
    format!("{STATE_DIR}/worker-{id}.log")
}

/// Last lines of a worker log, formatted for an error message.
fn log_tail(path: &str) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(5)..].join("\n  ");
    if tail.is_empty() {
        String::new()
    } else {
        format!("\n  {tail}")
    }
}

fn read_mappings() -> Result<Vec<Mapping>, Box<dyn std::error::Error>> {
    let file = match OpenOptions::new().read(true).open(STATE_FILE) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut result = Vec::new();
    for line in io::BufReader::new(file).lines() {
        let fields = line?.split('\t').map(str::to_owned).collect::<Vec<_>>();
        if fields.len() == 4 {
            result.push(Mapping {
                sg: fields[0].clone(),
                ublk: fields[1].clone(),
                id: fields[2].parse()?,
                pid: fields[3].parse()?,
            });
        }
    }
    Ok(result)
}

fn write_mappings(mappings: &[Mapping]) -> Result<(), Box<dyn std::error::Error>> {
    fs::create_dir_all(STATE_DIR)?;
    let temporary = format!("{STATE_FILE}.tmp.{}", std::process::id());
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary)?;
    for mapping in mappings {
        writeln!(
            file,
            "{}\t{}\t{}\t{}",
            mapping.sg, mapping.ublk, mapping.id, mapping.pid
        )?;
    }
    file.sync_all()?;
    fs::rename(temporary, STATE_FILE)?;
    Ok(())
}
