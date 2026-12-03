# Design

## The problem

The `sd` driver accepts only logical block sizes of 512, 1024, 2048 and 4096 bytes. A disk with
528-byte blocks gets the capacity 0 (`Unsupported sector size 528`), and everything that builds
on `/dev/sdX` (file systems, md, LVM, device mapper) is out of reach. The drive itself is only
reachable through SCSI passthrough (`/dev/sgN`).

Such disks come, for example, from IBM storage systems, which format SAS drives with 528-byte
blocks. The IBM-SSG SSVJ1P6 (a Seagate 1200.2 SSD) with firmware 6214 refuses to be formatted
to 512 or 4096 bytes. So the drive has to be used as it is.

sectorwrap is a userspace block device (ublk) that speaks SCSI to the drive. A kernel module
in the SCSI stack could do the same, but it would have to be maintained for every kernel. It
would only save the two kernel/user crossings per request, while ublk already reaches the
drive's throughput ([results](results.md)).

## On-disk format

Device block n holds user sector n. With 528-byte blocks the payload is 512 bytes; in general
it is the largest power of two from 512 to 4096 that leaves 16 bytes for the trailer.

| Offset | Bytes | Content |
|---:|---:|---|
| 0 | P | payload |
| P | 8 | LBA of the block, little endian |
| P + 8 | 4 | CRC32C over the payload and the 8 LBA bytes, little endian |
| P + 12 | 4 | magic `0x53570002`, little endian |
| P + 16 | rest | zero |

On every read:

| Block | Result |
|---|---|
| valid trailer, CRC matches, LBA matches | payload |
| all bytes zero | zero payload ("unwritten") |
| CRC does not match | EIO: payload or trailer changed |
| valid, but written for another LBA | EIO: misdirected or lost write |
| no magic and not all zero | EIO: foreign data |

The drive's own ECC and T10 protection cover the medium and the transfer. The trailer adds
what they cannot see: a block at the wrong place, and data that sectorwrap did not write.
Because an all-zero block is valid, a zeroed drive is ready for use. Zeroing is fast where
the drive deallocates blocks and reads them back as zeros (LBPRZ).

The exported device has 512-byte logical sectors. Its physical sector covers one physical
block of the drive: 4096 bytes for the IBM format with eight 528-byte blocks per 4224-byte
physical block, so file systems align their writes to the drive's physical blocks.

## Data path

```text
application / file system / md
   │  512-byte sectors
/dev/ublkbN ── ublk_drv ── io_uring commands
   │
sectorwrap worker: one thread per queue (up to 4), queue depth 64
   │  per request: build the device blocks (copy + CRC32C) or check them
   │  one READ(16) / WRITE(16) per request, sent with a non-blocking write() on /dev/sgN
   │  (sg v3); completions arrive as poll events in the same io_uring
/dev/sgN ── SAS HBA ── drive (528-byte blocks)
```

- No thread ever waits for the drive. The full queue depth reaches it.
- The sg driver queues at most 16 commands per open file, so each queue opens `/dev/sgN` four
  times; tag t uses file t/16.
- Requests carry up to 512 KiB of payload. Buffers are allocated once per tag.
- Failed commands are retried up to five times when the condition is transient (BUSY, TASK
  SET FULL, UNIT ATTENTION, ABORTED COMMAND, host "try again" codes). Otherwise the request
  ends with EIO and the cause is logged.
- FLUSH: the drive's write cache bit (WCE) is read at start. Without a volatile cache the device
  is write-through and the kernel sends no flushes; with one, a flush becomes SYNCHRONIZE CACHE.
- Not supported: discard and write-zeroes.

## Lifecycle

Each drive path is a systemd service `sectorwrap@KEY.service` running `sectorwrap run KEY`.
`sectorwrap start` and `stop` drive these services. A worker:

1. Waits up to 30 s for the drive, then reads its capacity, block size, write cache bit and
   transfer limit.
2. Creates the ublk device with user recovery (`UBLK_F_USER_RECOVERY_REISSUE`), or takes over
   the device a dead worker left behind (see below). It records the mapping in
   `/run/sectorwrap/KEY.state`.
3. Starts the queue threads, starts the device and reports `READY=1` to systemd.
4. Runs until SIGTERM, or until the device is stopped from outside. Then it stops the device,
   deletes it without waiting for its last user, and removes the state file.

**Takeover.** When a worker dies, the kernel keeps `/dev/ublkbN` and holds its I/O. systemd
restarts the service (first after 100 ms, then with growing delays up to 30 s). The new worker
finds the state file and the device in the "quiesced" state, takes the device over, and the
kernel reissues the requests that were in flight. The takeover is refused in three cases: the
drive's geometry changed, the worker died more than three times within a minute, or the drive
does not come back within 30 s. Then the device is removed, so that its users see errors
instead of waiting forever. A panic anywhere in the worker ends the process (`panic = "abort"`)
and leads to the same takeover.

**Stop.** `sectorwrap stop` asks the kernel to stop the device only if nobody has it open
(`UBLK_U_CMD_TRY_STOP_DEV`); `--force` stops it regardless. `systemctl stop` always stops.

**Shutdown.** The unit has no default dependencies, runs in `system.slice` and is not stopped
during shutdown. The worker runs with `argv[0]` = `@sectorwrap`, so the final killing spree of
`systemd-shutdown` spares it. File systems and md arrays on top are closed while the worker
still serves them.

**One path per drive.** Before mapping, sectorwrap compares the drive's WWID with every active
mapping. It refuses a second path to the same drive, and it refuses to format a mapped drive.

## Files

| File | Content |
|---|---|
| `src/main.rs` | command line: status, start, stop, enable, disable, format |
| `src/worker.rs` | `sectorwrap run`: probe, create or take over, signals, cleanup |
| `src/queue.rs` | the I/O loop of one queue |
| `src/trailer.rs` | on-disk format and CRC32C |
| `src/scsi.rs` | sg v3 header, CDBs, synchronous commands |
| `src/ublk.rs` | the ublk control and I/O interface |
| `src/device.rs` | drives and paths from sysfs, keys |
| `src/state.rs` | `/run/sectorwrap/KEY.state` |
| `sectorwrap@.service` | the systemd unit |
