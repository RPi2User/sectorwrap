# Results

Release builds on real hardware: the sections up to "The drives against their data sheet" were
measured with sectorwrap 0.1.0, which used one path per drive; "Paths" with 0.2.0, which uses
all paths of a drive.

| | |
|---|---|
| Host | Intel Core i5-6400 (4 cores), 24 GB RAM, Fedora 43, Linux 7.3.3, systemd 258, fio 3.40. Power profile `balanced` (deep C-states allowed) unless noted |
| HBA | LSI SAS2008 (mpt3sas), PCIe Gen2 x4, two 4-lane 6G ports |
| Enclosure | Xyratex HB-2435, two IOMs: HBA port 1 → IOM 1 (path A), HBA port 2 → IOM 2 (path B) |
| Drives | IBM-SSG SSVJ1P6 (Seagate 1200.2, 1.6 TB eMLC, firmware 6214), 528-byte logical / 4224-byte physical blocks, write cache off (WCE=0). SSD 1 via path A, SSD 2 via path B |

Native values are SCSI commands sent straight to `/dev/sgN` with the same asynchronous
mechanism, without ublk, copies and trailers. MB = 10⁶ bytes of payload.

## Throughput and latency

SSD 1, fio with `--ioengine=io_uring --direct=1`, 10 s per point, on data written
sequentially just before (an SSD answers reads of deallocated blocks without touching flash).

| Workload | Native | sectorwrap | p50 / p99 latency | Worker CPU |
|---|---:|---:|---|---:|
| Sequential read 512K, QD16 | 530 MB/s | 528 MB/s | 16.2 / 18.2 ms | 1.0 s per GB |
| Sequential write 512K, QD16 | 480–502 MB/s | 489 MB/s | 17.2 / 17.4 ms | 1.0 s per GB |
| Random read 4K, 2 × QD32 | 84,500 IOPS | 84,481 IOPS | 750 / 815 µs | 14.7 µs per I/O |
| Random write 4K, 2 × QD32 | 105,500–107,800 IOPS | 107,947 IOPS | 586 / 651 µs | 13.2 µs per I/O |
| Random write 4K, 1 × QD64 | | 107,437 IOPS | 594 / 692 µs | 9.1 µs per I/O |
| Random read 64K, QD4 | | 459 MB/s | 561 / 782 µs | 35.6 µs per I/O |
| Random read 4K, QD1 | | 7,034 IOPS | 140 / 175 µs | 14.8 µs per I/O |
| Random read 4K, QD1, C-states off | 124 µs p50 | 7,409 IOPS | 134 / 144 µs | 14.0 µs per I/O |
| Random write 4K, QD1, C-states off | | 16,499 IOPS | 57 / 60 µs | 14.1 µs per I/O |
| Random read 4K, QD4, C-states off | 30,590 IOPS | 28,195 IOPS | 138 / 169 µs | 14.3 µs per I/O |

- Wherever the drive is the limit, sectorwrap delivers its throughput, also from a single
  submitting thread.
- A 4K read at queue depth 1 costs about 10 µs more than natively.
- **CPU idle states.** At queue depth 1 a core sleeps between requests, and waking from C6 to
  C8 costs 85 to 200 µs. An I/O through sectorwrap wakes up to three threads (interrupt, worker,
  application). Limits down to C1E or C1 remove the outliers, but they make every I/O slower.
  Only holding `/dev/cpu_dma_latency` at 0 gives a stable latency ("C-states off" above). For
  example:

  ```bash
  python3 -c 'import os, struct, signal
  fd = os.open("/dev/cpu_dma_latency", os.O_WRONLY)
  os.write(fd, struct.pack("i", 0))
  signal.pause()' &
  ```

- **Two drives at once** (sequential write 1M, QD16, 60 s): 496 and 495 MB/s, together 991 MB/s.
  Splitting the drives over the two paths does not add bandwidth; it is for redundancy.
- **Format:** 1.6 TB in 73–80 s (WRITE SAME with UNMAP), verified.

## Paths

sectorwrap 0.2.0, SSD 1 with both ports: path A through HBA port 1, path B through HBA port 2.
For "1 path", path B was set offline (`/sys/class/scsi_device/…/device/state`), so the device
ran on path A alone. Same method as above (fio, io_uring, direct, 10 s per point, reads on data
written just before), Linux 7.3.6.

| Workload | 1 path | 2 paths | Change |
|---|---:|---:|---:|
| Sequential read 512K, QD16 | 515 MB/s | 701 MB/s | +36 % |
| Sequential read 512K, QD32 | 513 MB/s | 664 MB/s | +29 % |
| Sequential read 128K, QD32 | 527 MB/s | 782 MB/s | +48 % |
| Sequential write 512K, QD16 | 486 MB/s | 485 MB/s | ±0 |
| Random read 4K, 2 × QD32 | 84,448 IOPS | 120,798 IOPS | +43 % |
| Random write 4K, 2 × QD32 | 107,586 IOPS | 104,888 IOPS | −2.5 % |
| Random read 4K, QD1 | 6,834 IOPS, 140 / 189 µs | 6,832 IOPS, 140 / 196 µs | ±0 |

- Reads gain what the drive gives over its second port; writes are limited by the drive.
- At queue depth 1 the second path changes nothing.

**Failover.** fio wrote randomly (4K–512K, QD32) with CRC32C checksums and verified the data
continuously, while all four HBA phys of one port were switched off for 25 s and on again
(`/sys/class/sas_phy/phy-6:N/enable`):

| Test | Errors | Data written and verified | Longest I/O | Path back after switching on |
|---|---:|---:|---:|---:|
| SSD 1, path B off | 0 | 16 GB | 1.98 s | 36 s |
| SSD 1, path A off | 0 | 17 GB | 1.97 s | 6 s |
| md RAID1 over SSD 1 + 2, path B off | 0 | 17 GB | 3.92 s | 35 s |

- The command that was on the link when it went down ended with host status
  TRANSPORT_DISRUPTED after about 2 s; it and everything after it went over the other path. A
  drive whose path had no I/O at that moment noticed when its `sgN` vanished.
- md kept both legs: `[UU]`, 0 failed devices, no resync.
- When the port came back, the HBA announced the drives again one after another over up to
  35 s, each under a new `sgN` (once even `sg0`). sectorwrap used each path in the 5-second
  check after the drive appeared.

**Emulated faults.** A two-host `scsi_debug` with 528-byte blocks (one logical unit, two
paths) under the same fio load:

| Fault | Result |
|---|---|
| one path offline, back after 10 s | 0 errors; all I/O on the other path; path back 1 s after it was |
| one path removed, host rescanned (new `sgN`) | 0 errors; path found again under its new `sgN` |
| both paths offline for 10 s | 0 errors; requests waited up to 10.9 s |
| both paths offline for 40 s | EIO after 30.0 s; device stayed; I/O worked again when a path returned |
| medium error | EIO for the block, no path change |
| command timeout on both paths | 0 errors; the hung write took 64.7 s (60 s timeout, error recovery, reissue) |
| worker killed with SIGKILL | taken over within the same second with both paths; 0 errors |

## Integrity

Blocks were changed through the drive's second port, behind sectorwrap's back, then read
through sectorwrap with O_DIRECT:

| Change | Read through sectorwrap | Log |
|---|---|---|
| one payload bit flipped | EIO | `read of block 1000: CRC32C mismatch` |
| block 2000 copied over block 2008 | EIO | `read of block 2008: block was written for LBA 2000` |
| random data | EIO | `read of block 3000: not written by sectorwrap (no trailer)` |
| block zeroed | zeros | – |

Writing the sector again through sectorwrap repairs it.

## Crash and takeover

- **SIGKILL under load.** The worker was killed while fio wrote 4 GiB randomly with CRC32C
  checksums. A new worker took the device over, and fio finished with 0 errors; the full 4 GiB
  verified. The longest write took 262 ms.
- **In an md RAID1** (bitmap, SSD 1 on path A, SSD 2 on path B), the worker of one leg was killed
  during random writes. md kept both legs ([UU], no kernel messages at all), fio finished with
  0 errors, and the longest write took 344 ms.
- **A worker that keeps dying.** The first three takeovers came after 174, 280 and 470 ms
  (growing restart delay). At the fourth death within a minute the worker removed the device,
  as designed: its users now get errors instead of an endless retry.
- **Stop.** `sectorwrap stop` refuses an md member ("in use"). Stopping a worker with
  SIGTERM takes about 40 ms, even when md still holds the device.

## Reboot with a mirror

md RAID1 over both drives, both services enabled, data written just before `systemctl reboot`:

- The services were not stopped during shutdown. Both md superblocks read `clean`, with the
  shutdown time as update time.
- After boot, both drives were mapped 9 s after the HBA appeared. md assembled with
  "2 out of 2 mirrors", without recovery or resync. The data written before the reboot
  verified without error.
- The `ublkbN` numbers of the two drives were swapped after the reboot. md does not care
  about that; mounts should use UUIDs.

## The drives against their data sheet

Measured natively on three drives of this type, over one 6G port and over both ports at once.
MB/s here count the 528-byte blocks on the link.

| | Data sheet (12 Gb/s, both ports) | Measured (6 Gb/s) | Share |
|---|---:|---:|---:|
| Sequential read 128K, one port | 1,100 MB/s | 544 MB/s | 49 % |
| Sequential read 128K, both ports | 1,900 MB/s | 663–690 MB/s | 36 % |
| Sequential write 128K | 850 MB/s | 489 MB/s | 57 % |
| Random read 4K, QD32 | 200,000 IOPS | 119,000 IOPS | 59 % |
| Random write 4K, QD32 | 80,000 IOPS (steady state, full drive) | 111,000 IOPS (8.45 GB range) | – |
| 4K read, QD1 | 115 µs | 124–129 µs | |

- Over one port, sequential reads fill the 6 Gb/s link. Over both ports the drive itself is
  the limit, at about a third of the data sheet's read figure and 60 % of its write and random
  read figures.
- Ruled out as causes:
  - path;
  - write cache (WCE=1 changes nothing; writes are acknowledged after 48 µs from the
    power-loss-protected buffer either way);
  - power level (the drives run at their highest, 14 W);
  - temperature (26–41 °C);
  - wear (3 % of the endurance used);
  - data layout.
- What remains is IBM firmware 6214 with its 528/4224 format. It refuses every other format, so
  firmware and format cannot be told apart.
- Over both ports a drive reads about 25 % more sequentially and 40 % more randomly (119,000
  instead of 84,500 IOPS). sectorwrap 0.2 uses both ports (see Paths).

The full study (notebook, raw data, scripts) is kept in the Git tag `research-final`.
