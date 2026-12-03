# sectorwrap Deployment Guide

This guide describes how to build and run `sectorwrap` on an x86-64 Linux
machine with SCSI media exposed through `/dev/sg*`.

The commands in this document can destroy data. Never use the underlying
`/dev/sdX` or `/dev/sgX` device concurrently with sectorwrap.

## Requirements

### Operating system

The current ublk implementation requires:

- x86-64 Linux
- Linux kernel with ublk support enabled
- `/dev/ublk-control`
- SCSI generic support (`CONFIG_SCSI_GENERIC`)
- `io_uring` support
- root privileges, or equivalent access to the required device nodes

Check the kernel interfaces:

```sh
uname -m
uname -r
test -e /dev/ublk-control && echo "ublk control: available"
test -e /dev/sg0 && echo "SCSI generic: available"
```

If `/dev/ublk-control` does not exist, load the kernel module if your
distribution provides one:

```sh
sudo modprobe ublk_drv
```

If the module is unavailable, install or boot a kernel package that includes
ublk support. The exact package name is distribution-specific.

### Build packages

On Debian or Ubuntu:

```sh
sudo apt update
sudo apt install \
  build-essential \
  clang \
  libclang-dev \
  pkg-config \
  sg3-utils \
  e2fsprogs
```

On Fedora:

```sh
sudo dnf install \
  gcc \
  gcc-c++ \
  make \
  clang \
  clang-libs \
  libstdc++-devel \
  pkgconf-pkg-config \
  sg3_utils \
  e2fsprogs
```

Rust can be installed from the distribution or from
[rustup](https://rustup.rs/). The project requires a current stable Rust
toolchain:

```sh
rustc --version
cargo --version
```

## Build

Clone or copy the repository to the deployment machine:

```sh
git clone <repository-url> sectorwrap
cd sectorwrap
```

Build and test the safe core and manager:

```sh
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

Build the Linux ublk worker:

```sh
cargo build --release --features ublk --bin sectorwrap-ublk
```

Build the manager:

```sh
cargo build --release --bin sectorwrap
```

The manager starts `sectorwrap-ublk` from the same directory as its own
executable. Install both binaries together:

```sh
sudo install -Dm755 target/release/sectorwrap \
  /usr/local/bin/sectorwrap
sudo install -Dm755 target/release/sectorwrap-ublk \
  /usr/local/bin/sectorwrap-ublk
```

Verify the installation:

```sh
sectorwrap --help
sectorwrap-ublk --help
```

## Device permissions

The simplest and safest first deployment is to run the manager as root:

```sh
sudo sectorwrap status
```

The process needs access to:

- `/dev/sg*`
- `/dev/ublk-control`
- `/run/sectorwrap`

Do not grant broad write access to `/dev/sg*` to untrusted users. If a
non-root service account is required, create a dedicated group and use
udev rules with an explicit allowlist of devices. Do not make all SCSI generic
devices world-writable.

## Discover devices

Before any write operation, inspect the devices:

```sh
sudo sg_inq /dev/sg5
sudo sg_readcap -l /dev/sg5
sudo sectorwrap status
```

For a 528-byte disk, `sg_readcap` must report:

```text
Logical block length=528 bytes
```

Also identify the corresponding block device, if one exists:

```sh
ls -l /sys/class/scsi_generic/sg5/device/block
lsblk -o NAME,PATH,SIZE,LOG-SEC,PHY-SEC,TYPE,FSTYPE,MOUNTPOINTS
```

Unmount filesystems and disable anything that may access the underlying
device before continuing:

```sh
sudo umount /dev/sdX1 2>/dev/null || true
sudo fuser -vm /dev/sdX /dev/sg5
```

The `fuser` output must not show an active filesystem, RAID device, LVM
volume, multipath device, or other consumer.

## Format a protected device

`sectorwrap format` zeroes the complete media unless `--sectors` is supplied;
sectorwrap reads an all-zero sector as unwritten. It uses WRITE SAME(16) with
UNMAP where the drive reads deallocated blocks back as zeros (LBPRZ=1), plain
WRITE SAME(16) otherwise, and ordinary zero WRITEs as the last resort, then
reads back a sample of blocks that must be zero. The operation is destructive.
On the IBM-SSG SSVJ1P6 (1.6 TB) it takes 1.5 to 2.5 minutes:

```text
Format completed: /dev/sg7 (WRITE SAME(16) with UNMAP, 91 s; sample read back as zero)
```

Interactive formatting:

```sh
sudo sectorwrap format /dev/sg5
```

Expected confirmation:

```text
! WARNING POTENTIAL DATA LOSS !
Formatting Devices
   - /dev/sg5
Every logical sector of every device will be zeroed.
Confirm? (y/N)
```

For an automated deployment, use `--yes` only after independently validating
the device path:

```sh
sudo sectorwrap format --yes /dev/sg5
```

For a bounded bring-up test, limit both formatting and the exported mapping.
The following selects at most the first 16 GiB of 528-byte logical sectors
(including their protection tails):

```sh
SECTORS=$((16*1024*1024*1024/528/8*8))
sudo sectorwrap format --yes --sectors "$SECTORS" /dev/sg5
sudo sectorwrap start --sectors "$SECTORS" --queues 4 /dev/sg5
```

`--sectors` counts the device's 528-byte logical sectors; rounding down to a
multiple of eight keeps the 4224-byte physical transfers aligned.

Do not omit the limit on `start`: otherwise the ublk device exposes the
complete capacity even if only a prefix was formatted.

The format layout is selected from the reported physical sector size:

| Physical sector | User payload | Hidden protection |
|---:|---:|---|
| 528 bytes | 512 bytes | 16-byte trailer: LBA (u64), CRC32C, magic |
| 4224 bytes | 4096 bytes | 16-byte trailer + 112 zero bytes |

An all-zero sector counts as unwritten, so a drive fresh from
`sg_format --size=528` needs no `sectorwrap format`.

Native 512-byte devices are passthrough devices and are intentionally refused
by `format`.

## Start a ublk mapping

Start one or more devices:

```sh
sudo sectorwrap start --queues 4 /dev/sg5
```

For a read-only throughput comparison that skips protection validation:

```sh
sudo sectorwrap start --queues 4 --raw-payload /dev/sg5
```

Use `--sectors` to expose only a bounded prefix during hardware testing:

```sh
sudo sectorwrap start --sectors "$SECTORS" /dev/sg5
```

Multiple devices can be started in one command:

```sh
sudo sectorwrap start /dev/sg0 /dev/sg2 /dev/sg6
```

Expected output:

```text
/dev/sg0 -> /dev/ublkb0 (log /run/sectorwrap/worker-0.log)
/dev/sg2 -> /dev/ublkb1 (log /run/sectorwrap/worker-1.log)
/dev/sg6 -> /dev/ublkb2 (log /run/sectorwrap/worker-2.log)
```

The manager loads `ublk_drv` if necessary and waits until the ublk device node
exists before reporting success. An ID that the kernel still holds is skipped,
so the numbers can have gaps. Each worker runs in its own session and logs to
`/run/sectorwrap/worker-N.log`. Mappings are recorded in:

```text
/run/sectorwrap/mappings
```

Check the result:

```sh
sudo sectorwrap status
lsblk -o NAME,PATH,SIZE,LOG-SEC,PHY-SEC,TYPE,FSTYPE,MOUNTPOINTS
```

Do not access `/dev/sg5` directly while its `/dev/ublkbN` mapping is active.

A dual-ported drive appears once per port (for example `/dev/sg3` and
`/dev/sg8`). Start only one of them. The manager compares the drives' identity
(VPD page 0x83, or the serial number) and refuses a second path to a drive
that is already mapped.

### Write cache

The worker reads the drive's caching mode page and logs the result:

```text
drive write cache off (WCE=0): device is write-through, no FLUSH needed; ...
```

With WCE=0 the ublk device reports `write through` in
`/sys/block/ublkbN/queue/write_cache` and the kernel sends no flushes, which
matters for workloads that call `fdatasync` after every write. With WCE=1 the
device is write-back and every flush is passed to the drive as SYNCHRONIZE
CACHE. If the caching page cannot be read, the worker assumes a volatile cache
(write-back). After changing WCE on the drive, restart the mapping.

### Latency and CPU idle states

Every I/O through sectorwrap wakes up to three threads (interrupt, worker,
application, worker). With the default power settings, cores sleep in deep
C-states between requests, and at low queue depth this adds erratic outliers
of 150 to 300 µs per I/O. Limiting the C-states to C1E or C1 does not help: it
removes the outliers but makes queue depth 1 slower than without a limit. Only
holding `/dev/cpu_dma_latency` at 0 (idle cores poll instead of sleeping) gives
a stable latency of 7 to 17 µs above the native path per 4K I/O. For
latency-sensitive workloads with few requests in flight, keep the file open
with the value 0 for as long as the workload runs, for example:

```bash
python3 -c 'import os, struct, signal
fd = os.open("/dev/cpu_dma_latency", os.O_WRONLY)
os.write(fd, struct.pack("i", 0))
signal.pause()' &
```

The limit holds until the process exits. Idle cores then draw more power.
Throughput workloads with deep queues do not need it.

## Create and mount ext4

Replace `/dev/ublkb0` with the device reported by `sectorwrap start`:

```sh
sudo mkfs.ext4 -F -b 4096 /dev/ublkb0
sudo mkdir -p /mnt/sectorwrap-test
sudo mount /dev/ublkb0 /mnt/sectorwrap-test
```

Basic read/write test:

```sh
echo "sectorwrap test" | sudo tee /mnt/sectorwrap-test/test.txt
sync
sudo cat /mnt/sectorwrap-test/test.txt
sudo dmesg --color=never | tail -50
```

When testing is complete:

```sh
sudo umount /mnt/sectorwrap-test
sudo sectorwrap stop /dev/ublkb0
sudo sectorwrap status
```

`stop` sends SIGTERM to the worker, which stops and deletes its ublk device
before it exits. The manager waits for the worker to exit and for the kernel to
release the device ID, then removes the mapping entry. If the worker had
crashed or was killed, `stop` deletes the dead ublk device it left behind;
a device that is still live is never touched.

## Running from a checkout

For development or hardware bring-up, run the release binaries directly:

```sh
sudo ./target/release/sectorwrap status
sudo ./target/release/sectorwrap start /dev/sg5
```

Keep `sectorwrap` and `sectorwrap-ublk` in the same directory. The manager
locates the worker by replacing its own executable name with
`sectorwrap-ublk`.

## Troubleshooting

### `READ CAPACITY(16)` fails

Check the device and SCSI generic permissions:

```sh
sudo sg_inq /dev/sg5
sudo sg_readcap -l /dev/sg5
ls -l /dev/sg5
```

Some devices do not support `READ CAPACITY(16)` correctly. The current
implementation requires the 16-byte command and does not silently guess the
geometry.

### ublk device is not created

Check:

```sh
test -e /dev/ublk-control
sudo modprobe ublk_drv
sudo dmesg --color=never | tail -100
```

`start` prints the last lines of the worker log if the worker exits early.
The full log is `/run/sectorwrap/worker-N.log`.

Run the worker manually to see its diagnostic output:

```sh
sudo /usr/local/bin/sectorwrap-ublk \
  --device /dev/sg5 \
  --sector-size 528
```

### A device is reported as already mapped

Inspect the state and worker:

```sh
sudo sectorwrap status
sudo cat /run/sectorwrap/mappings
ps -ef | grep '[s]ectorwrap-ublk'
```

Use `sectorwrap stop /dev/ublkbN` for a live mapping. Do not delete the state
file while a worker is still running.

The message `... is another path to /dev/sgX (naa....)` means that the device
is a second port of a drive that is already mapped. Use the existing mapping.

### ext4 reports I/O errors

Stop using the filesystem immediately and inspect the worker log and kernel
messages:

```sh
sudo dmesg --color=never | tail -100
sudo sectorwrap status
sudo tail -50 /run/sectorwrap/worker-N.log
```

An LBA mismatch or uncorrectable protection error is intentionally returned as
an I/O error. Do not bypass sectorwrap and mount the underlying device to
"repair" it; that would bypass the protection format.

## Operational safety checklist

Before `format`:

- Confirm the exact `/dev/sgX` path.
- Confirm the reported physical sector size.
- Confirm no `/dev/sdX`, partition, RAID, LVM, or multipath consumer is active.
- Confirm no sectorwrap mapping is using the device.
- Have a verified backup.

Before `mkfs`:

- Confirm that the target is `/dev/ublkbN`, not `/dev/sgX` or `/dev/sdX`.
- Confirm the expected logical capacity with `lsblk`.
- Confirm that the underlying device is not accessed separately.
