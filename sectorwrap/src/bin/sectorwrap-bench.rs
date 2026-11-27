//! Native baseline for 528-byte SCSI media: READ(16)/WRITE(16) through the
//! asynchronous sg v3 interface, without any sectorwrap translation layer.
//!
//! Reads by default. Writes (`--write`) send all-zero sectors, which are valid
//! "unwritten" sectors in the trailer v2 format, so a write run does not
//! invalidate the medium for sectorwrap. Still destructive for real data.

use clap::{Parser, ValueEnum};
use sectorwrap_core::sgio::{
    rw16_cdb, AlignedBuffer, SgAsync, SgCmd, SgDirection, SG_MAX_QUEUE_PER_FD,
};
use std::fs::OpenOptions;
use std::io::Write;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, ValueEnum, Debug, PartialEq, Eq)]
enum Pattern {
    Seq,
    Rand,
}

#[derive(Parser, Debug)]
#[command(about = "Native sg v3 async baseline for 528-byte SCSI devices")]
struct Args {
    /// SCSI generic device, e.g. /dev/sg5
    device: String,
    #[arg(long, value_enum, default_value_t = Pattern::Seq)]
    pattern: Pattern,
    /// Commands per request in 528-byte blocks (128 blocks = 64 KiB payload)
    #[arg(long, default_value_t = 256)]
    blocks: u32,
    /// Outstanding commands per thread
    #[arg(long, default_value_t = 16)]
    qd: usize,
    #[arg(long, default_value_t = 1)]
    threads: usize,
    #[arg(long, default_value_t = 10)]
    runtime: u64,
    /// First LBA of the test range
    #[arg(long, default_value_t = 0)]
    start: u64,
    /// Test range in blocks (default: min(capacity, 4 Mi blocks))
    #[arg(long)]
    range: Option<u64>,
    /// Send WRITE(16) with all-zero data instead of reading
    #[arg(long)]
    write: bool,
    #[arg(long, requires = "write")]
    yes_destroy_data: bool,
    /// Append one CSV row to this file
    #[arg(long)]
    csv: Option<String>,
    #[arg(long, default_value = "")]
    label: String,
}

#[derive(Default)]
struct Stats {
    ios: u64,
    errors: u64,
    latencies_us: Vec<u32>,
}

fn capacity(dev: &SgAsync) -> Result<(u64, u32), String> {
    // READ CAPACITY(16) is tiny; do it through a blocking wait on the async interface.
    let mut cmd = SgCmd::new();
    let mut cdb = [0u8; 16];
    cdb[0] = 0x9e;
    cdb[1] = 0x10;
    cdb[10..14].copy_from_slice(&32u32.to_be_bytes());
    let mut buf = AlignedBuffer::new(4096).map_err(|e| e.to_string())?;
    dev.submit(
        &mut cmd,
        cdb,
        SgDirection::FromDevice,
        buf.as_mut_slice().as_mut_ptr(),
        32,
        0,
        10_000,
    )
    .map_err(|e| e.to_string())?;
    let started = Instant::now();
    loop {
        if let Some(done) = dev.reap().map_err(|e| e.to_string())? {
            if !done.is_ok() {
                return Err(format!("READ CAPACITY failed: {done:?}"));
            }
            break;
        }
        if started.elapsed() > Duration::from_secs(10) {
            return Err("READ CAPACITY timed out".into());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let b = buf.as_mut_slice();
    let last = u64::from_be_bytes(b[0..8].try_into().unwrap());
    let size = u32::from_be_bytes(b[8..12].try_into().unwrap());
    Ok((last + 1, size))
}

fn next_rand(state: &mut u64) -> u64 {
    // xorshift64*
    *state ^= *state >> 12;
    *state ^= *state << 25;
    *state ^= *state >> 27;
    state.wrapping_mul(0x2545_f491_4f6c_dd1d)
}

fn worker(args: &Args, index: usize, block_size: u32, range: u64, deadline: Instant) -> Stats {
    let fd_count = args.qd.div_ceil(SG_MAX_QUEUE_PER_FD);
    let fds: Vec<SgAsync> = (0..fd_count)
        .map(|_| SgAsync::open(&args.device).expect("open sg device"))
        .collect();
    let bytes = args.blocks as usize * block_size as usize;
    let mut buffers: Vec<AlignedBuffer> = (0..args.qd)
        .map(|_| AlignedBuffer::new(bytes).expect("buffer"))
        .collect();
    let mut cmds: Vec<Box<SgCmd>> = (0..args.qd).map(|_| SgCmd::new()).collect();
    let mut slot_fd = vec![0usize; args.qd];
    let mut started: Vec<Option<Instant>> = vec![None; args.qd];
    let mut inflight_per_fd = vec![0usize; fd_count];
    let mut free: Vec<usize> = (0..args.qd).rev().collect();
    let mut stats = Stats::default();
    let slots_in_range = range / u64::from(args.blocks);
    let mut cursor = (index as u64 * slots_in_range / args.threads.max(1) as u64) % slots_in_range;
    let mut rng = 0x9e37_79b9_7f4a_7c15u64 ^ (index as u64 + 1).wrapping_mul(0xdead_beef);
    let direction = if args.write {
        SgDirection::ToDevice
    } else {
        SgDirection::FromDevice
    };
    let mut pollfds: Vec<libc::pollfd> = fds
        .iter()
        .map(|f| libc::pollfd {
            fd: f.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let mut inflight = 0usize;
    loop {
        let running = Instant::now() < deadline;
        while running && !free.is_empty() {
            let Some(fd) = (0..fd_count).find(|&f| inflight_per_fd[f] < SG_MAX_QUEUE_PER_FD) else {
                break;
            };
            let slot = free.pop().unwrap();
            let chunk = match args.pattern {
                Pattern::Seq => {
                    let c = cursor;
                    cursor = (cursor + 1) % slots_in_range;
                    c
                }
                Pattern::Rand => next_rand(&mut rng) % slots_in_range,
            };
            let lba = args.start + chunk * u64::from(args.blocks);
            let ptr = buffers[slot].as_mut_slice().as_mut_ptr();
            started[slot] = Some(Instant::now());
            fds[fd]
                .submit(
                    &mut cmds[slot],
                    rw16_cdb(args.write, lba, args.blocks, false),
                    direction,
                    ptr,
                    bytes,
                    slot as u32,
                    60_000,
                )
                .unwrap_or_else(|e| {
                    panic!(
                        "submit failed (fd {fd}, inflight {}): {e}",
                        inflight_per_fd[fd]
                    )
                });
            slot_fd[slot] = fd;
            inflight_per_fd[fd] += 1;
            inflight += 1;
        }
        if inflight == 0 {
            break;
        }
        for p in pollfds.iter_mut() {
            p.revents = 0;
        }
        unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as _, 100) };
        for (fd_index, dev) in fds.iter().enumerate() {
            while let Some(done) = dev.reap().expect("reap") {
                let slot = done.tag as usize;
                let latency = started[slot].take().unwrap().elapsed();
                stats.ios += 1;
                if !done.is_ok() {
                    stats.errors += 1;
                    if stats.errors <= 3 {
                        eprintln!("command failed: {done:?} sense={:02x?}", cmds[slot].sense());
                    }
                }
                stats
                    .latencies_us
                    .push(latency.as_micros().min(u128::from(u32::MAX)) as u32);
                inflight_per_fd[fd_index] -= 1;
                inflight -= 1;
                free.push(slot);
            }
        }
    }
    stats
}

fn percentile(sorted: &[u32], p: f64) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[((sorted.len() as f64 - 1.0) * p).round() as usize]
}

fn main() {
    let args = Args::parse();
    if args.write && !args.yes_destroy_data {
        eprintln!("--write needs --yes-destroy-data");
        std::process::exit(2);
    }
    if args.qd == 0 || args.threads == 0 || args.blocks == 0 {
        eprintln!("--qd, --threads and --blocks must be greater than zero");
        std::process::exit(2);
    }
    let probe = SgAsync::open(&args.device).unwrap_or_else(|e| {
        eprintln!("cannot open {}: {e}", args.device);
        std::process::exit(2);
    });
    let (total, block_size) = capacity(&probe).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(2);
    });
    drop(probe);
    let range = args
        .range
        .unwrap_or_else(|| (total - args.start.min(total)).min(4 << 20));
    if args.start + range > total || range < u64::from(args.blocks) {
        eprintln!(
            "test range {}+{} does not fit the device ({total} blocks)",
            args.start, range
        );
        std::process::exit(2);
    }
    let bytes = args.blocks as usize * block_size as usize;
    eprintln!(
        "{}: {total} blocks x {block_size} B; {} {:?}, {} B/command ({} B payload), qd {} x {} threads, {} s",
        args.device,
        if args.write { "write" } else { "read" },
        args.pattern,
        bytes,
        args.blocks as usize * 512,
        args.qd,
        args.threads,
        args.runtime
    );
    let begin = Instant::now();
    let deadline = begin + Duration::from_secs(args.runtime);
    let results: Vec<Stats> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..args.threads)
            .map(|index| {
                let args = &args;
                scope.spawn(move || worker(args, index, block_size, range, deadline))
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let elapsed = begin.elapsed().as_secs_f64();
    let ios: u64 = results.iter().map(|r| r.ios).sum();
    let errors: u64 = results.iter().map(|r| r.errors).sum();
    let mut lat: Vec<u32> = results.into_iter().flat_map(|r| r.latencies_us).collect();
    lat.sort_unstable();
    let mean = if lat.is_empty() {
        0.0
    } else {
        lat.iter().map(|v| f64::from(*v)).sum::<f64>() / lat.len() as f64
    };
    let iops = ios as f64 / elapsed;
    let raw_mbps = iops * bytes as f64 / 1e6;
    let payload_mbps = iops * (args.blocks as f64 * 512.0) / 1e6;
    let (p50, p95, p99) = (
        percentile(&lat, 0.50),
        percentile(&lat, 0.95),
        percentile(&lat, 0.99),
    );
    println!(
        "ios={ios} errors={errors} iops={iops:.0} raw={raw_mbps:.1} MB/s payload={payload_mbps:.1} MB/s \
         lat_us mean={mean:.0} p50={p50} p95={p95} p99={p99}"
    );
    if let Some(path) = &args.csv {
        let new = !std::path::Path::new(path).exists();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("csv");
        if new {
            writeln!(file, "label,device,rw,pattern,blocks,bytes_per_cmd,qd,threads,runtime_s,ios,errors,iops,raw_mb_s,payload_mb_s,lat_mean_us,lat_p50_us,lat_p95_us,lat_p99_us").unwrap();
        }
        writeln!(
            file,
            "{},{},{},{:?},{},{},{},{},{:.2},{ios},{errors},{iops:.1},{raw_mbps:.2},{payload_mbps:.2},{mean:.0},{p50},{p95},{p99}",
            args.label,
            args.device,
            if args.write { "write" } else { "read" },
            args.pattern,
            args.blocks,
            bytes,
            args.qd,
            args.threads,
            elapsed
        )
        .unwrap();
    }
    if errors > 0 {
        std::process::exit(1);
    }
}
