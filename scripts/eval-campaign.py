#!/usr/bin/env python3
"""sectorwrap evaluation behind measurements/analysis.ipynb: two 528-byte SAS SSDs, two SAS paths.

Usage: eval-campaign.py [phase ...]
  Without arguments all phases run in order; a phase with a marker results/.done-<phase> is skipped.
  Results go to /root/sw-eval/results (one CSV per phase, the notebook reads them unchanged).
  The low-latency C-state series is scripts/eval-cstate-probe.sh.
DESTROYS DATA ON BOTH SSDs. DEV, SERIAL and HBA_PORT describe the test host; the topology is
checked against them before anything runs. Both drives must have been formatted with
`sectorwrap format` first (logs in /root/sw-eval/fmt-ssd1.log and fmt-ssd2.log).
"""
import contextlib
import csv
import json
import os
import re
import struct
import subprocess
import sys
import tempfile
import time

OUT = "/root/sw-eval/results"
SW = "/usr/local/bin/sectorwrap"
BENCH = "/usr/local/bin/sectorwrap-bench"
# device per SSD and path; checked against serial and HBA port at start
DEV = {"s1a": "/dev/sg7", "s1b": "/dev/sg6", "s2a": "/dev/sg9", "s2b": "/dev/sg8"}
SERIAL = {"s1": "ZAL163YC0000822150Z3", "s2": "ZAL162F10000822150Z3"}
HBA_PORT = {"a": "port-6:2", "b": "port-6:3"}
GIB = 1 << 30
PREFILL = 64 * GIB             # written before any read test
NATIVE_RANGE = 16_000_000      # native tests: device LBAs [0, 16e6) = 8.2 GB payload
FIO_OFFSET, FIO_SIZE = 16 * GIB, 48 * GIB   # sectorwrap tests: payload bytes [16, 64) GiB
CLK = os.sysconf("SC_CLK_TCK")


def log(*args):
    print(time.strftime("%H:%M:%S"), *args, flush=True)


def run(cmd, **kw):
    return subprocess.run(cmd, check=True, text=True, capture_output=True, **kw).stdout


def writer(name, header):
    path = f"{OUT}/{name}.csv"
    new = not os.path.exists(path)
    f = open(path, "a", newline="")
    w = csv.writer(f)
    if new:
        w.writerow(header)
    return f, w


def done(name):
    return os.path.exists(f"{OUT}/{name}.csv") and os.path.getsize(f"{OUT}/{name}.csv") > 0


# ---------------------------------------------------------------- environment

def check_topology():
    for key, dev in DEV.items():
        serial = run(["sg_vpd", "-p", "sn", dev]).split()[-1]
        port = os.path.realpath(f"/sys/class/scsi_generic/{os.path.basename(dev)}/device")
        assert serial == SERIAL[key[:2]], (key, dev, serial)
        assert f"/{HBA_PORT[key[2]]}/" in port, (key, dev, port)
    log("topology ok:", DEV)


@contextlib.contextmanager
def cstates(deep_allowed):
    if deep_allowed:
        yield
        return
    with open("/dev/cpu_dma_latency", "wb", buffering=0) as f:
        f.write(struct.pack("i", 0))
        yield


# ---------------------------------------------------------------- sectorwrap mappings

def stop_all():
    for line in open("/run/sectorwrap/mappings").read().splitlines() if os.path.exists("/run/sectorwrap/mappings") else []:
        run([SW, "stop", line.split("\t")[1]])


def start(*keys):
    """Map the given devices; returns {key: (ublk, pid)}."""
    result = {}
    for key in keys:
        out = run([SW, "start", DEV[key]])
        ublk = re.search(r"-> (/dev/ublkb\d+)", out).group(1)
        for line in open("/run/sectorwrap/mappings").read().splitlines():
            sg, dev, _id, pid = line.split("\t")
            if dev == ublk:
                result[key] = (ublk, int(pid))
        cache = open(f"/sys/block/{os.path.basename(ublk)}/queue/write_cache").read().strip()
        log(f"mapped {key} {DEV[key]} -> {ublk} pid {result[key][1]} write_cache={cache}")
    return result


def cpu_seconds(pid):
    fields = open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / CLK


# ---------------------------------------------------------------- runners

def native(members, rw, pattern, blocks, qd, threads, runtime):
    """Run sectorwrap-bench on several sg devices at once. members: [(key, start_lba, range)]."""
    procs = []
    for key, start_lba, span in members:
        tmp = tempfile.mktemp(suffix=".csv")
        cmd = [BENCH, DEV[key], "--pattern", pattern, "--blocks", str(blocks), "--qd", str(qd),
               "--threads", str(threads), "--runtime", str(runtime), "--start", str(start_lba),
               "--range", str(span), "--csv", tmp, "--label", key]
        if rw == "write":
            cmd += ["--write", "--yes-destroy-data"]
        procs.append((key, tmp, subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)))
    rows = {}
    for key, tmp, p in procs:
        _, err = p.communicate()
        assert p.returncode == 0, (key, err)
        row = list(csv.DictReader(open(tmp)))[-1]
        os.unlink(tmp)
        rows[key] = {"mb_s": float(row["payload_mb_s"]), "iops": float(row["iops"]),
                     "p50": float(row["lat_p50_us"]), "p99": float(row["lat_p99_us"]),
                     "errors": int(row["errors"])}
    return rows


def fio(members, rw, bs, qd, jobs, runtime, extra=(), engine="io_uring", pids=None):
    """One fio process, one reporting group per member. members: [(key, ublk, offset, size)].
    runtime=None: run until `size` is done."""
    timed = [f"--runtime={runtime}", "--time_based"] if runtime else []
    cmd = ["fio", "--group_reporting", "--output-format=json", "--direct=1", f"--ioengine={engine}",
           f"--rw={rw}", f"--bs={bs}", f"--iodepth={qd}", f"--numjobs={jobs}", *timed,
           "--randrepeat=0", "--norandommap", *extra]
    for i, (key, ublk, offset, size) in enumerate(members):
        cmd += [f"--name={key}", f"--filename={ublk}", f"--offset={offset}", f"--size={size}"]
        if i:
            cmd.append("--new_group")
    before = {k: cpu_seconds(p) for k, p in (pids or {}).items()}
    t0 = time.time()
    data = json.loads(run(cmd))
    elapsed = time.time() - t0
    cpu = {k: (cpu_seconds(p) - before[k]) / elapsed * 100 for k, p in (pids or {}).items()}
    rows = {}
    for (key, *_), job in zip(members, data["jobs"]):
        assert job["error"] == 0, job
        r, w = job["read"], job["write"]
        main = r if r["io_bytes"] >= w["io_bytes"] else w
        pct = main["clat_ns"].get("percentile", {})
        rows[key] = {"mb_s": (r["io_bytes"] + w["io_bytes"]) / (main["runtime"] / 1000) / 1e6,
                     "iops": r["iops"] + w["iops"], "p50": pct.get("50.000000", 0) / 1000,
                     "p99": pct.get("99.000000", 0) / 1000, "errors": job.get("total_err", 0),
                     "fio_cpu": job["usr_cpu"] + job["sys_cpu"], "worker_cpu": cpu.get(key, ""),
                     "job": job}
    return rows


# ---------------------------------------------------------------- phases

def phase_prefill():
    m = start("s1a", "s2b")
    rows = fio([(k, m[k][0], 0, PREFILL) for k in ("s1a", "s2b")], "write", "1M", 16, 1, None,
               pids={k: m[k][1] for k in m})
    f, w = writer("prefill", ["ssd", "path", "bytes", "mb_s", "worker_cpu_pct"])
    for k, r in rows.items():
        w.writerow([k[:2], k[2], PREFILL, f"{r['mb_s']:.1f}", f"{r['worker_cpu']:.1f}"])
        log("prefill", k, f"{r['mb_s']:.0f} MB/s")
    f.close()
    stop_all()


PATH_WORKLOADS = [  # name, native (rw, pattern, blocks, qd, threads), fio (rw, bs, qd, jobs)
    ("seq read 512K", ("read", "seq", 1024, 16, 1), ("read", "512k", 16, 1)),
    ("seq write 512K", ("write", "seq", 1024, 16, 1), ("write", "512k", 16, 1)),
    ("rand read 4K", ("read", "rand", 8, 32, 2), ("randread", "4k", 32, 2)),
    ("rand write 4K", ("write", "rand", 8, 32, 2), ("randwrite", "4k", 32, 2)),
]
PATH_HEADER = ["tool", "config", "members", "workload", "device", "ssd", "path", "mb_s", "iops",
               "p50_us", "p99_us", "errors", "worker_cpu_pct"]


def phase_paths_native():
    configs = [["s1a"], ["s1b"], ["s2a"], ["s2b"], ["s1a", "s2b"], ["s1b", "s2a"], ["s1a", "s2a"],
               ["s1b", "s2b"], ["s1a", "s1b"], ["s1a", "s1b", "s2a", "s2b"]]
    f, w = writer("paths", PATH_HEADER)
    for config in configs:
        for name, nat, _ in PATH_WORKLOADS:
            members = []
            for key in config:
                # two ports of one SSD: split its range so the ports read different LBAs
                same_ssd = [k for k in config if k[:2] == key[:2]]
                share = NATIVE_RANGE // len(same_ssd)
                members.append((key, same_ssd.index(key) * share, share))
            rows = native(members, *nat, runtime=10)
            for key, r in rows.items():
                w.writerow(["native", "+".join(config), len(config), name, DEV[key], key[:2], key[2],
                            f"{r['mb_s']:.1f}", f"{r['iops']:.0f}", f"{r['p50']:.0f}", f"{r['p99']:.0f}",
                            r["errors"], ""])
            f.flush()
            log("native", "+".join(config), name, f"{sum(r['mb_s'] for r in rows.values()):.0f} MB/s",
                f"{sum(r['iops'] for r in rows.values()):.0f} IOPS")
    f.close()


def phase_paths_sectorwrap():
    sets = [(("s1a", "s2b"), [["s1a"], ["s2b"], ["s1a", "s2b"]]),
            (("s1b", "s2a"), [["s1b"], ["s2a"], ["s1b", "s2a"]]),
            (("s1a", "s2a"), [["s1a", "s2a"]]),
            (("s1b", "s2b"), [["s1b", "s2b"]])]
    f, w = writer("paths", PATH_HEADER)
    for mapped, configs in sets:
        m = start(*mapped)
        for config in configs:
            for name, _, fo in PATH_WORKLOADS:
                rows = fio([(k, m[k][0], FIO_OFFSET, FIO_SIZE) for k in config], *fo, runtime=10,
                           pids={k: m[k][1] for k in config})
                for key, r in rows.items():
                    w.writerow(["sectorwrap", "+".join(config), len(config), name, m[key][0], key[:2], key[2],
                                f"{r['mb_s']:.1f}", f"{r['iops']:.0f}", f"{r['p50']:.0f}", f"{r['p99']:.0f}",
                                r["errors"], f"{r['worker_cpu']:.1f}"])
                f.flush()
                log("sectorwrap", "+".join(config), name, f"{sum(r['mb_s'] for r in rows.values()):.0f} MB/s",
                    f"{sum(r['iops'] for r in rows.values()):.0f} IOPS")
        stop_all()
    f.close()


SWEEP_HEADER = ["tool", "rw", "bs", "qd", "mb_s", "iops", "p50_us", "p99_us", "worker_cpu_pct", "fio_cpu_pct"]
SWEEP_BS = [("4K", 8, "4k"), ("64K", 128, "64k"), ("512K", 1024, "512k")]
SWEEP_RW = [("read", "read", "seq", "read"), ("randread", "read", "rand", "randread"),
            ("write", "write", "seq", "write"), ("randwrite", "write", "rand", "randwrite")]
SWEEP_QD = [1, 4, 16, 64]


def phase_sweep():
    f, w = writer("sweep", SWEEP_HEADER)
    for label, nrw, pattern, _ in SWEEP_RW:
        for bs, blocks, _ in SWEEP_BS:
            for qd in SWEEP_QD:
                r = native([("s1a", 0, NATIVE_RANGE)], nrw, pattern, blocks, qd, 1, 6)["s1a"]
                w.writerow(["native", label, bs, qd, f"{r['mb_s']:.1f}", f"{r['iops']:.0f}",
                            f"{r['p50']:.0f}", f"{r['p99']:.0f}", "", ""])
                f.flush()
    log("native sweep done")
    m = start("s1a")
    for label, _, _, frw in SWEEP_RW:
        for bs, _, fbs in SWEEP_BS:
            for qd in SWEEP_QD:
                r = fio([("s1a", m["s1a"][0], FIO_OFFSET, FIO_SIZE)], frw, fbs, qd, 1, 6,
                        pids={"s1a": m["s1a"][1]})["s1a"]
                w.writerow(["sectorwrap", label, bs, qd, f"{r['mb_s']:.1f}", f"{r['iops']:.0f}",
                            f"{r['p50']:.0f}", f"{r['p99']:.0f}", f"{r['worker_cpu']:.1f}", f"{r['fio_cpu']:.1f}"])
                f.flush()
    log("sectorwrap sweep done")
    stop_all()
    f.close()


def phase_lowqd():
    """Queue depth 1 and 4, random 4K and 64K, with deep C-states allowed and off."""
    f, w = writer("lowqd", ["tool", "deep_cstates", "rw", "bs", "qd", "mb_s", "iops", "p50_us", "p99_us"])
    points = [(rw, bs, qd) for rw in ("randread", "randwrite") for bs in ("4K", "64K") for qd in (1, 4)]
    blocks = {"4K": 8, "64K": 128}
    for deep in (True, False):
        with cstates(deep):
            for rw, bs, qd in points:
                r = native([("s1a", 0, NATIVE_RANGE)], "read" if rw == "randread" else "write", "rand",
                           blocks[bs], qd, 1, 6)["s1a"]
                w.writerow(["native", "allowed" if deep else "off", rw, bs, qd, f"{r['mb_s']:.1f}",
                            f"{r['iops']:.0f}", f"{r['p50']:.0f}", f"{r['p99']:.0f}"])
            m = start("s1a")
            for rw, bs, qd in points:
                r = fio([("s1a", m["s1a"][0], FIO_OFFSET, FIO_SIZE)], rw, bs.lower(), qd, 1, 6)["s1a"]
                w.writerow(["sectorwrap", "allowed" if deep else "off", rw, bs, qd, f"{r['mb_s']:.1f}",
                            f"{r['iops']:.0f}", f"{r['p50']:.0f}", f"{r['p99']:.0f}"])
                log("lowqd", deep, rw, bs, qd, f"{r['p50']:.0f} us p50")
            stop_all()
            f.flush()
    f.close()


def phase_fsync():
    f, w = writer("fsync", ["threads", "write_cache", "deep_cstates", "ops_s", "read_iops", "write_iops",
                            "read_p99_us", "write_p99_us", "sync_p99_us"])
    m = start("s1a")
    blk = os.path.basename(m["s1a"][0])
    assert open(f"/sys/block/{blk}/queue/write_cache").read().strip() == "write through"
    cache = "write through"
    for deep in (True, False):
        with cstates(deep):
            for threads in (1, 5, 32):
                job = fio([("s1a", m["s1a"][0], FIO_OFFSET, GIB)], "randrw", "64k", 1, threads, 20,
                          engine="psync", extra=["--rwmixread=70", "--fdatasync=1",
                                                 f"--offset_increment={GIB}"])["s1a"]["job"]
                p99 = lambda part: part.get("percentile", {}).get("99.000000", 0) / 1000
                w.writerow([threads, cache, "allowed" if deep else "off",
                            f"{job['read']['iops'] + job['write']['iops']:.0f}", f"{job['read']['iops']:.0f}",
                            f"{job['write']['iops']:.0f}", f"{p99(job['read']['clat_ns']):.0f}",
                            f"{p99(job['write']['clat_ns']):.0f}", f"{p99(job['sync']['lat_ns']):.0f}"])
                f.flush()
                log("fsync", threads, cache, deep, f"{job['read']['iops'] + job['write']['iops']:.0f} ops/s")
    stop_all()
    f.close()


def phase_fsync_wb():
    """Write-back comparison for phase_fsync (rows appended to fsync.csv): a worker started with
    --force-write-back reports a volatile cache, so every fdatasync reaches the drive as SYNCHRONIZE
    CACHE. (Writing "write back" to sysfs does not turn a device without a cache into a write-back
    device.)"""
    stop_all()
    ublk = "/dev/ublkb9"
    worker = subprocess.Popen(["/usr/local/bin/sectorwrap-ublk", "--device", DEV["s1a"], "--sector-size", "528",
                               "--id", "9", "--force-write-back"], stdin=subprocess.DEVNULL,
                              stdout=subprocess.DEVNULL, stderr=open(f"{OUT}/fsync-wb-worker.log", "w"))
    for _ in range(100):
        if os.path.exists(ublk):
            break
        time.sleep(0.1)
    cache = open("/sys/block/ublkb9/queue/write_cache").read().strip()
    assert cache == "write back", cache
    log("fsync_wb worker", worker.pid, "write_cache", cache)
    f, w = writer("fsync", [])
    for deep in (True, False):
        with cstates(deep):
            for threads in (1, 5, 32):
                job = fio([("s1a", ublk, FIO_OFFSET, GIB)], "randrw", "64k", 1, threads, 20, engine="psync",
                          extra=["--rwmixread=70", "--fdatasync=1", f"--offset_increment={GIB}"])["s1a"]["job"]
                p99 = lambda part: part.get("percentile", {}).get("99.000000", 0) / 1000
                w.writerow([threads, "write back", "allowed" if deep else "off",
                            f"{job['read']['iops'] + job['write']['iops']:.0f}", f"{job['read']['iops']:.0f}",
                            f"{job['write']['iops']:.0f}", f"{p99(job['read']['clat_ns']):.0f}",
                            f"{p99(job['write']['clat_ns']):.0f}", f"{p99(job['sync']['lat_ns']):.0f}"])
                f.flush()
                log("fsync_wb", threads, deep, f"{job['read']['iops'] + job['write']['iops']:.0f} ops/s",
                    f"sync p99 {p99(job['sync']['lat_ns']):.0f} us")
    f.close()
    worker.terminate()
    worker.wait(timeout=30)


def phase_sustained():
    m = start("s1a", "s2b")
    with tempfile.TemporaryDirectory() as tmp:
        members = [(k, m[k][0], PREFILL, 1200 * GIB) for k in ("s1a", "s2b")]
        rows = fio(members, "write", "1M", 16, 1, 600,
                   extra=[f"--write_bw_log={tmp}/bw", "--log_avg_msec=1000"], pids={k: m[k][1] for k in m})
        f, w = writer("sustained", ["ssd", "path", "time_s", "mb_s"])
        for i, key in enumerate(("s1a", "s2b")):
            path = [p for p in os.listdir(tmp) if p.startswith("bw") and f".{i + 1}.log" in p]
            for second, line in enumerate(open(f"{tmp}/{path[0]}"), start=1):
                kib = line.split(",")[1]       # one averaged sample per second (log_avg_msec=1000)
                w.writerow([key[:2], key[2], second, f"{int(kib) * 1024 / 1e6:.1f}"])
        f.close()
    for k, r in rows.items():
        log("sustained", k, f"{r['mb_s']:.0f} MB/s avg, worker cpu {r['worker_cpu']:.0f} %")
    stop_all()


def phase_ext4():
    mnt = "/mnt/sw-test"
    f, w = writer("ext4", ["step", "bytes", "seconds", "mb_s", "result"])
    m = start("s2b")
    dev = m["s2b"][0]

    def step(name, nbytes, seconds, result):
        w.writerow([name, nbytes, f"{seconds:.1f}", f"{nbytes / seconds / 1e6:.0f}" if nbytes else "", result])
        f.flush()
        log("ext4", name, f"{seconds:.1f} s", result)

    t = time.time()
    run(["mkfs.ext4", "-q", "-F", "-b", "4096", "-E", "lazy_itable_init=0,lazy_journal_init=0", dev])
    step("mkfs.ext4 1.4 TiB, inode tables and journal written up front", 0, time.time() - t, "ok")
    os.makedirs(mnt, exist_ok=True)
    run(["mount", "-o", "noatime", dev, mnt])
    sums = "/root/sw-eval/usr.sha256"
    run(["bash", "-c", f"cd /usr && find . -xdev -type f -print0 | sort -z | xargs -0 -P4 -n 2000 sha256sum > {sums}"])
    files = sum(1 for _ in open(sums))
    run(["bash", "-c", "sync; echo 3 > /proc/sys/vm/drop_caches"])
    os.makedirs(f"{mnt}/usr", exist_ok=True)
    t = time.time()
    run(["bash", "-c", f"tar -C /usr --one-file-system -cf - . | tar -C {mnt}/usr -xf - && sync"])
    copied = int(run(["du", "-sb", "--apparent-size", f"{mnt}/usr"]).split()[0])
    step(f"copy /usr ({files} files) with tar, incl. sync", copied, time.time() - t, "ok")
    run(["umount", mnt])
    stop_all()
    m = start("s2b")
    dev = m["s2b"][0]
    run(["bash", "-c", "echo 3 > /proc/sys/vm/drop_caches"])
    run(["mount", "-o", "noatime", dev, mnt])
    parts = run(["bash", "-c", f"cd {mnt}/usr && split -n l/8 -d {sums} /root/sw-eval/part. && "
                 f"ls /root/sw-eval/part.*"]).split()
    run(["bash", "-c", "echo 3 > /proc/sys/vm/drop_caches"])
    t = time.time()
    procs = [subprocess.Popen(["sha256sum", "--quiet", "-c", p], cwd=f"{mnt}/usr", stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT, text=True) for p in parts]
    bad = [p.communicate()[0] for p in procs if p.wait() != 0]
    step(f"verify all {files} files (sha256, 8 workers) after unmount, worker restart, cache drop",
         copied, time.time() - t, "all OK" if not bad else f"MISMATCH {bad[:3]}")
    for p in parts:
        os.unlink(p)
    job = fio([("big", f"{mnt}/bigfile", 0, 32 * GIB)], "write", "1M", 16, 1, None,
              extra=["--verify=crc32c", "--do_verify=1"])["big"]["job"]
    wbytes = job["write"]["io_bytes"]
    step("32 GiB file: fio write 1M QD16 (O_DIRECT)", wbytes, job["write"]["runtime"] / 1000, f"errors={job.get('total_err', 0)}")
    step("32 GiB file: fio crc32c verify read", job["read"]["io_bytes"], max(job["read"]["runtime"], 1) / 1000,
         "verify OK" if job["error"] == 0 else f"error {job['error']}")
    run(["umount", mnt])
    stop_all()
    f.close()


def phase_integrity():
    """Corrupt sectors behind sectorwrap's back and check that reads through it fail."""
    f, w = writer("integrity", ["case", "how", "read_through_sectorwrap", "worker_log"])
    m = start("s1a")
    ublk, sg = m["s1a"][0], DEV["s1a"]
    logf = "/run/sectorwrap/worker-%s.log" % ublk.removeprefix("/dev/ublkb")
    run(["dd", "if=/dev/urandom", f"of={ublk}", "bs=512", "seek=1000", "count=2000", "oflag=direct", "status=none"])

    def read_sector(lba):
        p = subprocess.run(["dd", f"if={ublk}", "of=/dev/null", "bs=512", f"skip={lba}", "count=1",
                            "iflag=direct", "status=none"], capture_output=True, text=True)
        return "ok" if p.returncode == 0 else p.stderr.strip().split(":")[-1].strip()

    def raw(op, lba, path):
        args = ["sg_dd", f"bs=528", "count=1"]
        args += [f"if={sg}", f"skip={lba}", f"of={path}"] if op == "read" else [f"if={path}", f"of={sg}", f"seek={lba}"]
        run(args)

    def last_log():
        return open(logf).read().strip().splitlines()[-1]

    with tempfile.TemporaryDirectory() as tmp:
        cases = []
        cases.append(("intact sector", "written through sectorwrap", read_sector(1500), ""))
        # one flipped payload bit
        raw("read", 1100, f"{tmp}/s")
        b = bytearray(open(f"{tmp}/s", "rb").read()); b[100] ^= 0x01; open(f"{tmp}/s", "wb").write(b)
        raw("write", 1100, f"{tmp}/s")
        cases.append(("payload bit flip", "one bit of the payload flipped on the raw device", read_sector(1100), last_log()))
        # flipped bit in the trailer CRC
        raw("read", 1200, f"{tmp}/s")
        b = bytearray(open(f"{tmp}/s", "rb").read()); b[520] ^= 0x80; open(f"{tmp}/s", "wb").write(b)
        raw("write", 1200, f"{tmp}/s")
        cases.append(("CRC bit flip", "one bit of the stored CRC32C flipped", read_sector(1200), last_log()))
        # misdirected write: a valid sector stored at the wrong LBA
        raw("read", 1300, f"{tmp}/s")
        raw("write", 1301, f"{tmp}/s")
        cases.append(("misplaced sector", "valid sector of LBA 1300 copied to LBA 1301", read_sector(1301), last_log()))
        # foreign data
        open(f"{tmp}/s", "wb").write(os.urandom(528))
        raw("write", 1400, f"{tmp}/s")
        cases.append(("foreign data", "528 random bytes written to the raw device", read_sector(1400), last_log()))
        # unwritten
        open(f"{tmp}/s", "wb").write(bytes(528))
        raw("write", 1450, f"{tmp}/s")
        data = subprocess.run(["dd", f"if={ublk}", "bs=512", "skip=1450", "count=1", "iflag=direct", "status=none"],
                              capture_output=True).stdout
        zero = len(data) == 512 and not any(data)
        cases.append(("all-zero sector", "528 zero bytes (unwritten or formatted)",
                      "ok, 512 zero bytes" if zero else f"unexpected: {data[:8].hex()}", ""))
        # repair by rewriting through sectorwrap
        run(["dd", "if=/dev/urandom", f"of={ublk}", "bs=512", "seek=1100", "count=1", "oflag=direct", "status=none"])
        cases.append(("rewrite after corruption", "LBA 1100 rewritten through sectorwrap", read_sector(1100), ""))
        for c in cases:
            w.writerow(c)
            log("integrity", c[0], "->", c[2])
    stop_all()
    f.close()


def phase_format():
    """Record the format runs done before the campaign (logs in /root/sw-eval/fmt-*.log)."""
    f, w = writer("format", ["ssd", "path", "sectors", "seconds", "method"])
    for ssd, key in (("s1", "s1a"), ("s2", "s2b")):
        text = open(f"/root/sw-eval/fmt-{ssd.replace('s', 'ssd')}.log").read()
        sectors = re.search(r"(\d+) sectors x 528", text).group(1)
        method, secs = re.search(r"\((.+), (\d+) s;", text).groups()
        w.writerow([ssd, key[2], sectors, secs, method])
    f.close()


PHASES = {"format": phase_format, "prefill": phase_prefill, "paths_native": phase_paths_native,
          "paths_sectorwrap": phase_paths_sectorwrap, "sweep": phase_sweep, "lowqd": phase_lowqd,
          "fsync": phase_fsync, "fsync_wb": phase_fsync_wb, "sustained": phase_sustained,
          "ext4": phase_ext4, "integrity": phase_integrity}


def main():
    os.makedirs(OUT, exist_ok=True)
    open("/root/sw-eval/campaign.pid", "w").write(str(os.getpid()))
    check_topology()
    stop_all()
    wanted = sys.argv[1:] or list(PHASES)
    for name in wanted:
        marker = f"{OUT}/.done-{name}"
        if os.path.exists(marker) and not sys.argv[1:]:
            log("skip", name)
            continue
        log("==== phase", name)
        PHASES[name]()
        open(marker, "w").close()
    log("campaign complete")


if __name__ == "__main__":
    main()
