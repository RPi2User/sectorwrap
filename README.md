# sectorwrap

sectorwrap makes SCSI disks with 528-byte blocks (and similar sizes such as 4160 or 4224)
usable as ordinary Linux block devices. Linux only handles block sizes that are powers of
two, so such disks (for example SSDs from IBM storage systems) are unusable out of the box.
sectorwrap maps one such drive to `/dev/ublkbN` with 512-byte sectors and uses the 16 spare
bytes of every block for the sector's LBA and a CRC32C. Every read is checked: a changed,
misplaced or foreign block is an I/O error, never wrong data.

- One small program, no kernel module: a userspace block device (ublk) that sends one SCSI
  command per request straight to the drive. It runs at the drive's native throughput.
- Each drive runs as its own systemd service (`sectorwrap@WWID.service`), with logs in the
  journal.
- A dual-ported drive is served over all its paths at once: the load is spread over them, and
  when a path fails its I/O moves to the others without an error.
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
DRIVE                   BLOCK      SIZE  PATHS
naa.5000c500bb3502bc      528   1.55 TB  sg3 6:0, sg8 6:1

# sectorwrap format /dev/sg3          # once per drive: zeroes it (asks for confirmation)
# sectorwrap start /dev/sg3
/dev/ublkb0 ← naa.5000c500bb3502bc (sg3 6:0 up, sg8 6:1 up)
# sectorwrap status
DEVICE       DRIVE                       SIZE  CACHE          STATE  PATHS
/dev/ublkb0  naa.5000c500bb3502bc     1.55 TB  write-through  live   sg3 6:0 up, sg8 6:1 up
# sectorwrap stop /dev/ublkb0
```

| Command | What it does |
|---|---|
| `status` | Mapped devices with drive, size, cache mode, state and paths; drives that could be mapped |
| `start DRIVE...` | Map now: starts `sectorwrap@WWID.service` and prints the block device |
| `stop [--force] DEV...` | Unmap. Refuses a device that is mounted, part of md/LVM or open; `--force` removes it anyway |
| `enable DRIVE...` | Map now and at every boot |
| `disable DRIVE...` | No longer map at boot (does not stop) |
| `format [--yes] DRIVE` | Zero the whole drive and verify it; destroys all data. Refuses a mapped drive |
| `run DRIVE` | Serve in the foreground; this is what the service runs |

`DRIVE` is any path to a drive: a `/dev/sgN`, a `/dev/sdX`, a `/dev/disk/by-*` link, a drive
port address (`0x5000c500bb3502be`), or the drive's WWID (`naa.5000c500bb3502bc`). Whichever
path is named, sectorwrap serves the drive over all its paths. `DEV` can also be `/dev/ublkbN`.

**Names.** `sgN` numbers change between boots, so a mapping is named by the drive's WWID: the
service is `sectorwrap@naa.5000c500bb3502bc.service`. A path is named by the SAS address of
the drive port it ends at (elsewhere by its SCSI address), so a path that comes back as
another `sgN` is recognised.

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
- **Paths.** Each request goes to the path with the fewest commands in flight. A command that
  fails because of its path (no connection, timeout, transport error, the device going away)
  takes the path down and is sent again on another path; an error the drive itself reports
  (a medium error, for example) is returned as before. Every 5 s the worker checks for paths
  that are new or have come back (identity, TEST UNIT READY, capacity) and uses them again.
  With no path left, I/O waits up to 30 s for one to return, then fails; the device stays and
  works again as soon as a path is back. Path changes are logged and shown by `status` and
  `systemctl status`.
- **Mirroring.** Paths protect against a failing cable, HBA port or enclosure module, not
  against a failing drive. For that, use md RAID1 with an internal bitmap over two drives. Schedule `md check`
  (Fedora: `raid-check.timer`). A block that fails sectorwrap's check reads as an I/O error,
  so md repairs it from the other leg.
- **Latency.** At low queue depth the CPUs' deep idle states add up to 300 µs per I/O. If that
  matters, hold `/dev/cpu_dma_latency` at 0 while the workload runs (see
  [docs/results.md](docs/results.md)).
- **Mounts at boot.** Add `nofail` (and if needed `x-systemd.device-timeout=`) to file systems
  on sectorwrap devices, so that a missing drive does not stop the boot.
- **Upgrading from 0.1.** Version 0.1 served one path per drive and named its services after
  the path (`sectorwrap@0x5000….service`). Stop the mapped drives before installing 0.2 (a
  running 0.1 device is not taken over), then `sectorwrap disable` and `enable` each drive that
  should be mapped at boot: this replaces the old service by `sectorwrap@WWID.service`. An old
  service that is still enabled keeps working and serves the drive over all its paths too.

## Limits

- A command that hangs on a path moves to another path only after the SCSI layer has ended it
  (command timeout 60 s, then error recovery): only then can it no longer reach the drive late.
  Meanwhile the other commands keep flowing over the other paths.
- Up to four paths per drive.
- No discard/TRIM.
- The payload is a power of two from 512 to 4096 bytes. Blocks with fewer than 16 spare bytes
  (520-byte disks) are not supported.

## License

GPL-3.0-or-later.
