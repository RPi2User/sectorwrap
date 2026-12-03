# sectorwrap – design notes: attaching a 528-byte SAS drive to Linux

**Question:** How can a drive whose logical block is not 512 bytes (here 528) be used
under Linux, which only knows block sizes that are powers of two, with little or no
performance loss?

**Answer:** sectorwrap exports every 528-byte block as one 512-byte sector through a
userspace ublk worker. The remaining 16 bytes carry the sector's LBA and a CRC32C. On
the IBM-SSG SSVJ1P6 (Seagate 1200.2 family) behind a 6G SAS enclosure, sectorwrap
reaches the drive's native throughput and IOPS at every queue depth that saturates the
drive; the cost shows only in latency at low queue depth and in CPU time. Measurements:
[`measurements/analysis.ipynb`](measurements/analysis.ipynb).

---

## 1. The drive

- IBM-SSG SSVJ1P6 = Seagate ST1600FM0013 / IBM FRU 02AM752, the SED model of the
  1600 GB Mainstream Endurance series of the Seagate 1200.2: an eMLC SAS SSD.
- Formatted by IBM with 528-byte logical blocks and 4224-byte physical blocks (eight
  logical blocks per physical block), the "Advanced Function" format of IBM's SAS RAID
  adapters. IBM firmware 6214 accepts no other block size: FORMAT UNIT to 512 or 4096
  bytes is refused (MODE SELECT rejects the block length).
- Data sheet (12 Gb/s, both ports, beginning of life): 1,900 MB/s sequential read with
  128 KB (1,100 MB/s over one port), 850 MB/s sequential write, 200,000 random 4K read
  and 80,000 random 4K write IOPS at queue depth 32, 115 µs average latency.
- Measured behind a 6G SAS enclosure (Xyratex HB-2435), counting the 528-byte blocks on
  the link: over one port, sequential reads fill the 6 Gb/s link (545 MB/s). Over both
  ports at once the drive reaches 660–690 MB/s read with 128 KB requests, 490 MB/s write
  and 119,000 random 4K reads per second, while two 6G links could carry 1,100 MB/s:
  35–36 % of the data sheet's read figure and 57–60 % of its write and random-read
  figures. Random 4K write reaches 108,000–111,000 IOPS on an 8 GB range (the data
  sheet's 80,000 are steady state over the whole drive); a 4K read at queue depth 1 takes
  124 µs (data sheet: 115 µs on average). One port takes at most about 84,500 random
  reads per second.
- The limits are the same on three drives and do not depend on the path, the write cache
  (WCE=1 changes nothing), the power level (the drives run at their highest, 14 W),
  temperature or wear (3 % of the endurance used). What remains is the IBM firmware with
  the 528/4224 format; since it refuses every other format, the two cannot be separated
  on these drives.
- Strong internal ECC and T10 DIF data-path protection. An uncorrectable error is
  reported as MEDIUM ERROR, not returned as wrong data.
- Dual-ported: each drive appears once per SAS port (`/dev/sgX` per path).
- Write cache disabled (WCE=0); logical block provisioning with LBPRZ=1 (deallocated
  blocks read as zeros), UNMAP and WRITE SAME with UNMAP supported.

## 2. Why Linux cannot use the drive directly

- `sd` rejects logical block sizes other than 512/1024/2048/4096
  (`Unsupported sector size 528`) and sets the capacity to 0.
- The block layer requires a power-of-two logical block size.

Everything that sits on top of `/dev/sdX` (device-mapper, dm-integrity, md, …) is
therefore out. The drive is reachable only through SCSI passthrough (`/dev/sgX`, bsg)
or below `sd` in the kernel.

## 3. Options

| Approach | Loss | Status |
|---|---|---|
| A. Reformat the drive to 512 bytes | 0 % | not possible: the IBM firmware refuses 512 and 4096 (528 works) |
| B. IBM SAS RAID adapter (ipr) on Power | ≈ 0 % | Power only; each drive as a one-disk RAID 0 gives a normal 512-byte device |
| C. Own kernel module: blk-mq device, SCSI passthrough inside | small | not needed (see D) |
| **D. ublk with asynchronous SCSI passthrough** | **none at saturation** | **implemented: sectorwrap** |
| E. Patch `sd.c` | like C | rejected: invasive, must be redone for every kernel |

**C in short.** A module would take the `scsi_device` by `H:C:T:L`, check READ
CAPACITY(16) for 528 bytes, register a blk-mq disk with 512-byte logical and 4096-byte
physical blocks and send one READ(16)/WRITE(16) per request through
`scsi_alloc_request`/`blk_execute_rq_nowait`, with a bounce buffer per tag for the
trailers. It saves the two kernel/user transitions per I/O of D. Since D already
reaches the drive's limits, the remaining benefit is latency at queue depth 1 and CPU
time, not throughput.

## 4. The ublk worker

```text
filesystem / application
   │  512-byte sectors
Linux block layer ── /dev/ublkbN
   │  ublk (io_uring commands)
sectorwrap-ublk: 4 queues × depth 64
   │  per request: encode/decode trailers, CRC32C
   │  one READ(16)/WRITE(16), non-blocking sg v3 write(), completion via POLL_ADD
   │  on the sg descriptor in the same io_uring as ublk
/dev/sgX ── SAS HBA ── drive (528-byte blocks)
```

- **One SCSI command per ublk request**; user sector n is device block n. There is no
  read-modify-write: every 512-byte sector owns a complete 528-byte block.
- **No thread blocks on the drive.** A queue submits commands with the non-blocking
  `write()` of the sg v3 interface and learns about completions through
  `IORING_OP_POLL_ADD` on the sg descriptors, inside the io_uring that also carries
  the ublk commands. sg v3 accepts 16 outstanding commands per descriptor (a 17th
  `write()` fails with EDOM), so a queue of depth 64 opens four descriptors; tag `t`
  uses descriptor `t / 16`. The full queue depth reaches the drive.
- **Requests up to 512 KiB of payload** (1,024 blocks), capped by the device's
  `max_sectors_kb`. Larger requests are split by the block layer.
- **Per-tag, page-aligned buffers**, allocated once; no allocation in the I/O path.
- **Errors:** a failed command is retried for transient conditions; an unrecoverable
  error or a failed verification completes the request with EIO and is logged.
- **Cost:** every I/O crosses the kernel/user boundary twice and is copied between the
  ublk buffer and the sg buffer (and, inside the sg driver, once more into its kernel
  buffer). The worker process, including the kernel work done in its context, needs
  8–16 µs of CPU per 4K I/O on a Core i5-6400, i.e. 0.7 to 1.5 cores at the drive's 4K
  limit, and half to three quarters of a core at 500 MB/s sequential.

The manager `sectorwrap` formats drives, starts one worker per drive (own session, log
in `/run/sectorwrap/worker-N.log`), records the mappings in `/run/sectorwrap/mappings`
and stops workers with SIGTERM. The worker then deletes its ublk device, so the ID is
free again at once. A drive is identified by its logical-unit designator (VPD 0x83,
serial number as fallback), so a second path to a mapped drive is refused.

## 5. Protection format

The drive's own ECC and T10 DIF already protect the media and the transfer path.
sectorwrap adds what they cannot see: a sector at the wrong place (misdirected or lost
write) and data that was not written through sectorwrap. Detection is enough; there is
no correction code.

| Offset | Length | Content |
|---:|---:|---|
| 0 | 512 | payload |
| 512 | 8 | LBA, little endian |
| 520 | 4 | CRC32C over payload and LBA, little endian |
| 524 | 4 | magic / format version `0x53570002`, little endian |

For 4224-byte blocks the payload is 4096 bytes, followed by the same 16-byte trailer and
112 zero bytes.

- CRC32C runs in hardware (SSE4.2) at several GB/s per core.
- **All zero = unwritten.** A block of 528 zero bytes is valid and reads as 512 zero
  bytes. A drive fresh from `sg_format --size=528`, a deallocated block (LBPRZ=1) and a
  block written with zeros all read as empty. This makes `format` a zeroing operation:
  WRITE SAME(16) with UNMAP deallocates the whole 1.6 TB drive in 1.5 to 2.5 minutes.
- Every other block without a valid trailer (wrong CRC, wrong LBA, missing magic) is an
  I/O error. Nothing is ever replaced with zeros.

## 6. Write cache and flush

ublk passes FLUSH requests to the worker only if the device reports a volatile write
cache. The worker reads the WCE bit of the drive's caching mode page at start:

- **WCE=0** (the IBM drives): an acknowledged WRITE is on stable media. The ublk device
  is exported as write-through, the kernel completes `fsync`/`fdatasync` without a
  device command.
- **WCE=1:** the device is exported as write-back, and every FLUSH becomes a
  SYNCHRONIZE CACHE(10).

Changing WCE on a mapped drive requires restarting the mapping.

## 7. Measuring

- **Native baseline:** `sectorwrap-bench` sends READ(16)/WRITE(16) straight to
  `/dev/sgX` with the same asynchronous sg v3 mechanism as the worker, one descriptor
  per 16 outstanding commands (`scripts/bench-native.sh` runs a sweep). fio's `sg`
  engine is not suitable here: with `--readonly` it opens the device read-only and the
  sg `write()` that submits a command fails with EBADF; above `iodepth=16` it fails
  with EDOM.
- **Through sectorwrap:** fio on `/dev/ublkbN` with `--ioengine=io_uring --direct=1`
  (`scripts/measure-blockdevice.sh`). `psync` would keep one request in flight
  regardless of `--iodepth`.
- **Prefill before reading.** With LBPRZ=1 the SSD answers reads of deallocated blocks
  without touching the flash; read tests must run on written data.
- **CPU idle states** decide the latency at low queue depth. An I/O through the worker
  wakes up to three threads, and a core that wakes from C6 to C8 needs 85 to 200 µs.
  With the default profile this gives erratic outliers of 150 to 300 µs; limits down to
  C1E or C1 remove them but slow every I/O down. Only `/dev/cpu_dma_latency` held at 0
  gives a stable 7 to 17 µs above native per 4K I/O. Latency comparisons must state the
  setting.

---

## Sources

- Seagate 1200.2 SAS SSD data sheet DS1947.1 (model numbers, performance, T10 DIF):
  https://www.seagate.com/www-content/datasheets/pdfs/nytro-1200-2-sas-ssdDS1947-1-1709DE-de_DE.pdf
- FreeBSD forum, reformatting IBM 528 → 512:
  https://forums.freebsd.org/threads/help-to-reformat-ibm-hard-disk-528-to-512.95108/
- linux-scsi, "Unsupported sector size 520":
  https://lore.kernel.org/all/6970D64051BC6047987810C1EE37A0351B698AB0@SSIEXCH-MB3.ssi.samsung.com/
- IBM: Formatting to advanced function (528/4224):
  https://www.ibm.com/docs/TI0002C/p8ebk/format_advanced.htm
- IBM: Disk array overview (JBOD vs. Advanced Function):
  https://www.ibm.com/docs/P9ESS/p9ebk/diskarrayoverview.htm
- bsg io_uring SCSI passthrough (a possible future replacement for sg v3 in the worker):
  https://lwn.net/Articles/1055510/
- ublk documentation:
  https://docs.kernel.org/block/ublk.html
