# Results: sectorwrap on IBM 528-byte SAS SSDs

sectorwrap was measured on IBM-SSG SSVJ1P6 drives (Seagate 1200.2, 1.6 TB eMLC, firmware 6214,
528-byte blocks) in a 6G SAS JBOD (Xyratex HB-2435, two IOMs) behind an LSI SAS2008, on a Core
i5-6400 with Fedora 43. Every figure below comes from
[`analysis.ipynb`](analysis.ipynb), which also shows the method, the plots and the raw CSVs; the
scripts are [`eval-campaign.py`](../scripts/eval-campaign.py),
[`eval-cstate-probe.sh`](../scripts/eval-cstate-probe.sh) and
[`eval-datasheet.sh`](../scripts/eval-datasheet.sh). MB = 10⁶ bytes of payload unless noted.

## Verdict

sectorwrap turns each drive into an ordinary block device of 1.55 TB (1,445 GiB) that runs at
the drive's own limits, never returns wrong data and costs nothing on `fdatasync`. The drives can
go into production with the setup and the limits listed below.

| | Native SCSI | Through sectorwrap |
|---|---|---|
| Sequential read 512K, one drive | 490–530 MB/s | 505–530 MB/s |
| Sequential write 512K, one drive | 480–500 MB/s | 497 MB/s |
| Random 4K read, two submitting threads | 84,500 IOPS | 84,500 IOPS |
| Random 4K write, two submitting threads | 105,500–107,800 IOPS | 107,500–107,900 IOPS |
| Two drives, sequential write for 600 s | | 993 MB/s, never below 980 MB/s |
| Added latency per 4K I/O, `/dev/cpu_dma_latency` = 0 | | 7–17 µs |
| Added latency per 4K I/O, default power profile | | 7–300 µs, erratic |
| CPU per 4K I/O | | 8–16 µs (0.7–1.5 cores at the drive's 4K limit) |
| CPU for sequential I/O | | 0.7–1.3 s per GB (a third to two thirds of a core at 500 MB/s) |
| Format of 1.6 TB | | 91–154 s |

## Findings

- **Throughput.** Wherever the drive is the limit, sectorwrap delivers the native throughput:
  98–102 % for 64K and 512K transfers from queue depth 4 on, 98 % for random 4K reads at queue
  depth 64. A single submitting thread reaches 95,000 random 4K writes per second, two threads the
  native 108,000.
- **Paths.** Splitting two drives over the two paths does not raise the bandwidth: two drives
  give about 1 GB/s and 169,000 read / 196,000 write IOPS in every path combination. Split paths
  are for redundancy.
- **Latency.** At low queue depth the CPUs' deep idle states (C6–C8, 85–200 µs exit latency)
  dominate: an I/O through sectorwrap wakes up to three threads. With `/dev/cpu_dma_latency` held
  at 0 the added latency is a stable 7–17 µs per 4K and 30–50 µs per 64K I/O; limits down to C1E
  or C1 remove the outliers but make every I/O slower.
- **`fdatasync`.** The drives have no volatile write cache (WCE=0), so sectorwrap exports them as
  write-through and the kernel completes `fdatasync` without a device command. A write-back device
  would cost 11–48 % of the operations per second (1–32 threads, 70 % reads, sync after every
  write).
- **Integrity.** Every change made behind sectorwrap's back (payload or CRC bit flip, block at the
  wrong place, foreign data) is returned as EIO with the cause in the worker log; no read returns
  wrong data. ext4 with 152,331 files and a 32 GiB file verified bit for bit after a worker restart.
- **Sustained writes.** 600 s on both drives at once, about 300 GB each: 497 MB/s per drive without
  a drop, 55 % of a core per worker.

## The drives against the data sheet

Measured natively on three drives; MB/s here count the 528-byte blocks on the link.

| | Data sheet (12 Gb/s) | Measured (6 Gb/s) | Share |
|---|---|---|---|
| Sequential read 128K, one port | 1,100 MB/s | 544 MB/s | 49 % |
| Sequential read 128K, both ports | 1,900 MB/s | 663–690 MB/s | 36 % |
| Sequential write 128K, both ports | 850 MB/s | 489 MB/s | 57 % |
| Random 4K read, QD32, both ports | 200,000 IOPS | 119,000 IOPS | 59 % |
| Random 4K write, QD32, both ports | 80,000 IOPS (steady state) | 111,000 IOPS (8.45 GB range) | not comparable |
| 4K read at QD1 | 115 µs | 124–129 µs | +8–12 % |

- Over one port the 6 Gb/s link limits sequential reads (91 % of the lane). Over both ports the
  drive itself is the limit, well below the 1,100 MB/s two 6G links carry.
- Ruled out as causes: path, write cache (WCE=1 changes nothing; writes are acknowledged after
  48 µs from the power-loss-protected buffer either way), power level (the drives run at their
  highest, 14 W), temperature (26–41 °C), wear (3 % of the endurance used), data layout.
- What remains is IBM firmware 6214 with the 528/4224 format. It refuses every other block size
  (512 and 4096 were tried), so firmware and format cannot be separated.
- A 12 Gb/s HBA and enclosure would only lift a single port to the 660–690 MB/s the drive
  delivers over two 6G ports today.

## In an md RAID1 mirror

Two drives through sectorwrap, one per path, as md RAID1 with an internal bitmap and LVM on top,
were tested in a separate evaluation on the same host (fio, one synchronous thread per volume,
64 KiB, 70 % reads, `fdatasync` after every write):

- **Self-healing.** A block corrupted on one leg reads as EIO, so md knows which leg is wrong: it
  reads the other leg and rewrites the block. The block was restored bit for bit by `md check`;
  normal reads repair the same way. Without the trailer, md would only see two different contents.
- **Leg failure under load.** Killing one worker removes its device; md drops the leg and continues
  on the other. The application saw no error, the longest I/O took 88 ms (healthy: 11 ms).
- **Re-adding.** `sectorwrap stop`, `sectorwrap start`, `mdadm --re-add`: the bitmap limits the
  resync to the regions written meanwhile; 20 GiB took 106 s at md's default
  `dev.raid.speed_limit_max` of 200 MB/s.
- **Throughput.** md spreads reads over both legs once several requests are in flight (10,150
  reads of 64 KiB per second with 32 volumes, more than one drive's 8,000). LVM's own raid1 builds
  one md array per logical volume, reads only from the first leg at queue depth 1 and was 33 %
  slower with 32 volumes; use md RAID1 with LVM on top instead.

## Production setup

1. **Format each drive once** with `sectorwrap format` (zeroes the drive with WRITE SAME + UNMAP,
   1.5–2.5 minutes). See [Deployment.md](../Deployment.md).
2. **Start one mapping per drive on one path.** sectorwrap refuses a second path to a mapped drive.
   For a mirror put the two drives on different paths (different IOMs, cables and HBA ports).
3. **Mirror with md RAID1 and an internal bitmap**, LVM on top if volumes are needed. Run the
   periodic `md check` (Fedora: `raid-check.timer`) so that rarely read blocks are verified too.
4. **Keep the write cache off** (WCE=0, as delivered). The devices are then write-through and
   `fdatasync` is free. Do not use `--force-write-back` in production.
5. **For latency-sensitive workloads** with few requests in flight, hold `/dev/cpu_dma_latency` at
   0 while they run ([Deployment.md](../Deployment.md#latency-and-cpu-idle-states)). Backups and
   other deep-queue workloads do not need it.
6. **Watch** the worker logs (`/run/sectorwrap/worker-N.log`: every EIO is logged with its cause),
   `/proc/mdstat`, and the drives' wear and temperature (`sg_logs -p 0x11` and `-p 0x0d`).

## Limits

- **No automatic restart.** A crashed or killed worker removes its device (sectorwrap does not use
  ublk user recovery). In a mirror the leg fails and md continues; bringing it back is manual
  (step "Re-adding" above). A systemd unit for the workers does not exist yet.
- **One path per drive.** If the path fails (cable, IOM, expander) the device returns errors.
  Driving both ports of a drive would also add 25–30 % sequential read and 40 % random read
  (119,000 instead of 84,500 IOPS).
- **Host start-up on the test host.** With its current kernel command line
  (`pci=realloc,assign-busses,…`) the SAS2008 is not enumerated at boot and needs a PCI rescan
  before the drives can be mapped.
- **Not measured:** random writes in steady state over a full drive, the extra power draw with
  `/dev/cpu_dma_latency` at 0, resync with a raised `speed_limit_max`. Most points are single runs;
  differences of a few percent are run-to-run variation.
