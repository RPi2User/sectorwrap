# sectorwrap

sectorwrap makes SCSI disks with 528-byte blocks (and similar sizes such as 4160 or 4224)
usable as ordinary Linux block devices. Linux only handles block sizes that are powers of
two, so such disks (for example SSDs from IBM storage systems) are unusable out of the box.
sectorwrap maps one such drive to `/dev/ublkbN` with 512-byte sectors and uses the 16 spare
bytes of every block for the sector's LBA and a CRC32C. Every read is checked: a changed,
misplaced or foreign block is an I/O error, never wrong data.

- One small program, no kernel module: a userspace block device (ublk) that sends one SCSI
  command per request straight to the drive. It runs at the drive's native throughput.
- Each drive runs as its own systemd service (`sectorwrap@KEY.service`), with logs in the journal.
- A crashed worker is replaced within a fraction of a second. The block device stays in
  place, so mounts and md arrays only see a short pause.

How it works: [docs/design.md](docs/design.md). Measurements: [docs/results.md](docs/results.md).

## Requirements

- Linux with the `ublk_drv` module (user recovery support) and the `sg` driver. Developed and
  tested on Linux 7.3 (Fedora 43).
- systemd 254 or newer.
- Rust 1.80 or newer to build. The only dependencies are the crates `io-uring` and `libc`.
- root.

## Build and install

```bash
cargo build --release
install -m 755 target/release/sectorwrap /usr/local/bin/
install -m 644 sectorwrap@.service /etc/systemd/system/
systemctl daemon-reload
```

## Use

```console
# sectorwrap status
no drives mapped

unmapped drives:
PATH      HBA PORT   KEY                  DRIVE                   BLOCK      SIZE
sg6       6:3        0x5000c500bb3502bd   naa.5000c500bb3502bc      528   1.55 TB
sg7       6:2        0x5000c500bb3502be   naa.5000c500bb3502bc      528   1.55 TB

# sectorwrap format /dev/sg7          # once per drive: zeroes it (asks for confirmation)
# sectorwrap start /dev/sg7
/dev/ublkb0 ← /dev/sg7 (naa.5000c500bb3502bc, key 0x5000c500bb3502be)
# sectorwrap stop /dev/ublkb0
```

| Command | What it does |
|---|---|
| `status` | Mapped devices with path, drive, size, cache mode and state; drives that could be mapped |
| `start DRIVE...` | Map now: starts `sectorwrap@KEY.service` and prints the block device |
| `stop [--force] DEV...` | Unmap. Refuses a device that is mounted, part of md/LVM or open; `--force` removes it anyway |
| `enable DRIVE...` | Map now and at every boot |
| `disable DRIVE...` | No longer map at boot (does not stop) |
| `format [--yes] DRIVE` | Zero the whole drive and verify it; destroys all data. Refuses a mapped drive |
| `run DRIVE` | Serve in the foreground; this is what the service runs |

`DRIVE` is a `/dev/sgN`, a `/dev/sdX`, a `/dev/disk/by-*` link, a drive port address or a
WWID. `DEV` can also be `/dev/ublkbN` or a key.

**Keys.** `sgN` numbers change between boots, so a mapping is named by a stable key. On SAS
the key is the address of the drive port the path ends at (`0x5000c500bb3502be`). It pins
that path: a dual-ported drive has one key per port. Elsewhere the key is the drive's WWID.
A drive is only ever mapped through one path at a time.

**Device names.** `ublkbN` numbers are handed out in start order and can differ after a
reboot. Refer to what lies on top by its UUID (file system, md, LVM), not by `ublkbN`.

**Formatting.** sectorwrap reads an all-zero block as unwritten. A drive therefore needs
`format` once, unless it is already zeroed or deallocated. `format` uses WRITE SAME with
UNMAP where the drive reads deallocated blocks as zeros: 1.6 TB take about 80 s.

## Operation

- **Write cache.** A drive without a volatile write cache (WCE=0) is exported as
  write-through, so `fsync` costs no device command. With WCE=1 every flush becomes a
  SYNCHRONIZE CACHE.
- **Errors.** Every I/O error is logged with its cause, for example
  `read of block 2008: block was written for LBA 2000`. See them with
  `journalctl -u 'sectorwrap@*'`.
- **Crash.** If a worker dies, the kernel keeps the block device and holds its I/O. systemd
  starts a new worker at once, which takes the device over and reissues what was in flight.
  If the drive is not reachable within 30 s, or the worker dies more than three times within a
  minute, the device is removed so that its users get errors instead of waiting.
- **Drive missing.** A worker waits 30 s for its drive, then the service retries with growing
  delays (up to 30 s) until the drive appears.
- **Shutdown.** The services are not stopped during shutdown. They keep serving until file
  systems and md arrays are closed, so a mirror stays clean across reboots.
- **Mirroring.** For redundancy, use md RAID1 with an internal bitmap over two drives on
  different paths (different HBA ports, cables, enclosure modules). Schedule `md check`
  (Fedora: `raid-check.timer`). A block that fails sectorwrap's check reads as an I/O error,
  so md repairs it from the other leg.
- **Latency.** At low queue depth the CPUs' deep idle states add up to 300 µs per I/O. If that
  matters, hold `/dev/cpu_dma_latency` at 0 while the workload runs (see
  [docs/results.md](docs/results.md)).
- **Mounts at boot.** Add `nofail` (and if needed `x-systemd.device-timeout=`) to file systems
  on sectorwrap devices, so that a missing drive does not stop the boot.

## Limits

- One path per drive: if that path fails, the device returns errors (a mirror on another drive
  keeps running).
- No discard/TRIM.
- The payload is a power of two from 512 to 4096 bytes. Blocks with fewer than 16 spare bytes
  (520-byte disks) are not supported.

## License

GPL-3.0-or-later.
