# sectorwrap

`sectorwrap` is a Rust userspace block-device wrapper for media whose physical
sector size is larger than the logical sector size expected by Linux.

The implementation is layered so the sector format and protection rules can be
tested without SCSI hardware.

## Protection layout (trailer v2)

The logical payload is the largest 512-byte-aligned prefix of the physical
sector. The first 16 bytes of the remaining tail carry the trailer, the rest
of the tail is zero:

| Offset in tail | Bytes | Content |
|---:|---:|---|
| 0 | 8 | LBA, little endian |
| 8 | 4 | CRC32C over payload and the stored LBA, little endian |
| 12 | 4 | magic / format version `0x53570002`, little endian |

| Physical sector | Payload | Tail |
|---:|---:|---|
| 512 | 512 | none, passthrough |
| 528 | 512 | 16-byte trailer |
| 4224 | 4096 | 16-byte trailer + 112 zero bytes |

Other sector sizes (for example 520) are rejected.

A physical sector that consists only of zero bytes is valid and reads as a
zero payload ("unwritten"). A fresh `sg_format --size=528` therefore needs no
initialisation pass, and a later UNMAP/discard can be supported safely.
Anything else without a valid trailer is an I/O error: CRC mismatch, an LBA
that differs from the requested one (misdirected write), or a missing magic.
The SSD has its own ECC and end-to-end protection, so the trailer only
*detects*; it never corrects. No corrupted sector is replaced with zeroes.

## Architecture

```mermaid
flowchart LR
    U[Filesystem / fio] --> K[Linux block layer]
    K --> UB[Rust ublk adapter]
    UB --> M[SectorMapper]
    M --> G[Geometry and protection profile]
    G --> L[LBA + CRC32C trailer]
    M --> B[Backend trait]
    B --> S[SG_IO backend]
    B --> X[Mock backend]
    S --> D[Physical block device]
    X --> T[Test image]
```

## Use sectorwrap (CLI)

`sectorwrap` is a command-line tool. Typical users should run the binaries, not
the Rust library crates directly.

### Dependencies

- Rust toolchain (`cargo`, `rustc`) on stable
- C toolchain with `cc` available
- `pkg-config`
- Linux kernel support for `ublk` and `io_uring` plus `/dev/ublk-control`
  (required for `sectorwrap-ublk`)
- Shared `libclang` library available at runtime/build time when building the
  `ublk` feature (bindgen requirement)
- SCSI generic device nodes (`/dev/sg*`) for real-device operation

### Build and install

Clone this repository

```sh
cd sectorwrap
```

Build release binaries:

```sh
cargo build --release --bin sectorwrap
cargo build --release --features ublk --bin sectorwrap-ublk
```

Install both binaries together:

```sh
sudo install -Dm755 target/release/sectorwrap /usr/local/bin/sectorwrap
sudo install -Dm755 target/release/sectorwrap-ublk /usr/local/bin/sectorwrap-ublk
```

Verify:

```sh
sectorwrap --help
sectorwrap-ublk --help
```

## Device manager

The main `sectorwrap` binary manages SCSI generic devices and their ublk
workers:

```sh
sudo sectorwrap status
sudo sectorwrap format /dev/sg0 /dev/sg2
sudo sectorwrap start /dev/sg0 /dev/sg2 /dev/sg6
sudo sectorwrap stop /dev/ublkb0
```

`start` uses four independent ublk queues by default. Override this with
`--queues N` when comparing queue counts or when a device/HBA has a lower
concurrency limit. For a read-only performance comparison, use
`--raw-payload`; it skips LBA/CRC validation on reads while retaining the
protected write path:

```sh
sudo sectorwrap start --queues 4 --raw-payload /dev/sg1
```

`status` probes every `/dev/sg*` device with SCSI `READ CAPACITY(16)` and
reports physical sector size, capacity, and active mappings. Native 512-byte
devices are supported as passthrough mappings; they do not receive synthetic
LBA/CRC metadata.

`format` is destructive. It zeroes the drive, which sectorwrap reads as empty
(see the protection layout): with WRITE SAME(16) and the UNMAP bit where the
drive deallocates blocks and reads them back as zeros (LBPRZ), otherwise with
WRITE SAME(16) of a zero block, otherwise with ordinary zero WRITEs. It then
synchronizes the device cache and reads back 64 blocks spread over the range,
which must be zero. A 1.6 TB SSD takes about 1.5 to 2.5 minutes. It requires
an interactive `y` confirmation:

```text
! WARNING POTENTIAL DATA LOSS !
Formatting Devices
   - /dev/sg0
Every logical sector of every device will be zeroed.
Confirm? (y/N)
```

Use `--yes` only for explicitly controlled automation. Formatting is refused
for native 512-byte devices and devices currently managed by sectorwrap. The
current state file is `/run/sectorwrap/mappings`; it is updated atomically.

`start` and `format` identify a drive by its logical-unit designator (VPD page
0x83, falling back to the serial number in page 0x80), not only by its path. A
dual-ported SAS drive shows up as one `/dev/sgX` per port; a second path to a
drive that is already mapped is refused, because two workers on one drive
would overwrite each other's data.

`start` loads `ublk_drv` if `/dev/ublk-control` is missing and waits for the
corresponding `/dev/ublkbN` node before reporting success. The worker runs in
its own session and writes its diagnostics to
`/run/sectorwrap/worker-N.log`, so closing the terminal that started it does
not affect it; if it fails to start, `start` prints the end of that log.

`stop` sends SIGTERM. The worker then stops and deletes its ublk device before
it exits, and `stop` waits until the kernel has released the device ID, so the
same device can be started again at once. If the worker crashed or was killed,
`stop` deletes the dead ublk device it left behind. `status` lists any other
ublk devices the kernel still holds.

The worker reads the drive's caching mode page at start. With the volatile
write cache disabled (WCE=0), every completed WRITE is already durable, so the
ublk device is exported as write-through and the kernel sends no flushes. With
WCE=1 it is exported as write-back, and each flush becomes a SYNCHRONIZE
CACHE. Restart the mapping after changing WCE on the drive.

### Real 528-byte SCSI device

The ublk adapter can use a SCSI generic device directly. This is destructive:
do not use the underlying `/dev/sdX` or `/dev/sg5` concurrently, and verify the
path before allowing writes.

```sh
sudo sg_inq /dev/sg5
sudo sg_readcap -l /dev/sg5
```

The capacity output must report a 528-byte logical block. Build the ublk
feature, then run it in the foreground:

```sh
sudo -E env \
  LIBCLANG_PATH=/usr/lib/llvm-*/lib \
  cargo run -p sectorwrap --features ublk --bin sectorwrap-ublk -- \
  --device /dev/sg5 \
  --sector-size 528 \
  --queues 4 \
  --depth 64
```

`READ CAPACITY(16)` determines the exposed size automatically. The process
creates a ublk device only after the reported physical sector size matches
`--sector-size`. In another terminal, identify the resulting device:

```sh
lsblk -o NAME,PATH,SIZE,LOG-SEC,PHY-SEC,TYPE,FSTYPE,MOUNTPOINTS
```

Before formatting, verify the target path carefully. Then create and mount an
ext4 filesystem on the ublk device (replace `/dev/ublkb0` with the actual
device shown by `lsblk`):

```sh
sudo mkfs.ext4 -F -b 4096 /dev/ublkb0
sudo mkdir -p /mnt/sectorwrap-test
sudo mount /dev/ublkb0 /mnt/sectorwrap-test
echo "sectorwrap hardware test" | sudo tee /mnt/sectorwrap-test/test.txt
sync
sudo cat /mnt/sectorwrap-test/test.txt
sudo umount /mnt/sectorwrap-test
```

Stop the foreground process with `Ctrl-C` after unmounting. Do not format the
underlying SCSI device directly: that would bypass sectorwrap's LBA and CRC
protection tail.

## Measure a block device

The repository includes a CSV benchmark script for any Linux block device.
It runs staged sequential and random read tests by default. The stages
increase block size, queue depth, and parallelism; the device is not modified
unless `--write-tests` is explicitly supplied:

```sh
sudo ./scripts/measure-blockdevice.sh \
  --output /tmp/sectorwrap.csv \
  --size 1G \
  --runtime 30 \
  /dev/ublkb0
```

The CSV contains one row per test with throughput, IOPS, runtime, and
latency (mean, p50, p95, and p99), plus the stage parameters. Write tests are
destructive and should only be run against an unmounted test device:

```sh
sudo ./scripts/measure-blockdevice.sh \
  --write-tests --output /tmp/sectorwrap-with-writes.csv /dev/ublkb0
```

The script requires `fio` and `python3`. It uses fio's `io_uring` engine by
default; `--ioengine` selects another one (`libaio`, or `psync`, which ignores
the queue depth and always runs at depth 1). The CSV records the engine in its
last column. The script appends to an existing CSV, so use a new output file
for a separate measurement series; a CSV with a different header is refused.
To run selected
stages only, pass a comma-separated list such as
`--stages baseline,large-block,queue4`.
Use `--runs 3` for repeated samples per stage; the CSV records the run
number and computes aggregate throughput from the actual fio runtime.

The ublk worker maps every ublk request to exactly one READ(16)/WRITE(16)
(user LBA n is device LBA n; there is no read-modify-write with 528-byte
sectors). Commands go out through the non-blocking sg v3 interface and finish
via `poll` on the sg descriptors inside the queue's own io_uring, so the full
ublk queue depth reaches the disk. sg v3 allows 16 outstanding commands per
descriptor, so each queue opens `depth / 16` descriptors. The request limit is
512 KiB of payload (`--max-io-kib`), capped by the device's `max_sectors_kb`.
`--raw-payload` skips validation on reads and is only meant for benchmarking.
`--force-write-back` makes the worker report a volatile write cache although the
drive has none, so every flush reaches the drive as SYNCHRONIZE CACHE; it is
only meant for comparisons.

`sectorwrap-bench` and `scripts/bench-native.sh` measure the same READ(16)
path without any translation as the baseline for these numbers.

To develop without the real disk, `scripts/sd528-debug/` builds a
`scsi_debug` variant that emulates a 528-byte SCSI disk.

## Research notes and measurements

- [measurements/README.md](measurements/README.md) – summary of the results on IBM 528-byte
  SAS SSDs, the drives against their data sheet, mirror behaviour, production setup and limits.
- [research-528-byte-sectors.md](research-528-byte-sectors.md) – why 528-byte drives need a
  translation layer, the options, and the design of the ublk worker.
- [measurements/analysis.ipynb](measurements/analysis.ipynb) – sectorwrap on two real
  528-byte SAS SSDs: throughput and paths, the drive against its data sheet, cost against
  the native SCSI path, latency and CPU idle states, `fdatasync`, sustained writes, and
  integrity. The data come from `scripts/eval-campaign.py`, `scripts/eval-cstate-probe.sh`
  and `scripts/eval-datasheet.sh`.

## License

The project is released under GPL-3.0-or-later. Source files carry the SPDX
identifier `GPL-3.0-or-later`.
