# sectorwrap – research notes: attaching a 528-byte SAS drive to Linux with low overhead

**Research question:** How can a drive whose sector size is not 512 bytes (here 528)
be attached to Linux, which only knows 512-byte and 4K block devices, through a
software interface (ublk, kernel patch, own kernel module, userspace daemon, …) with a
performance loss of at most 10–50 %?

**Core idea (unchanged):** Of every physical sector only the first 512 bytes (4096 bytes
for 4224-byte sectors) are used as payload. The rest stays unused or carries
LBA/checksum metadata.

**Target drive:** Seagate ST1600FM0013 / IBM FRU 02AM752

---

## Summary

- Without any software layer it is fastest. If that is not possible, an **own kernel
  module** with a bounce-buffer copy is the safe way to an estimated 5–20 % loss.
- A **reworked ublk worker** can also reach the 10–50 % target for sequential I/O.
- The measurements show that the losses of the first sectorwrap versions came almost
  entirely from the **architecture** (synchronous single commands, no concurrency) and
  from per-sector BCH validation, not from the principle "512 payload bytes per
  528-byte sector".
- The asynchronous worker (v2, see the lab journal in §9) reaches 69–77 % of the native
  sg baseline on an emulated 528-byte disk, i.e. a loss of 23–31 %. Numbers on the real
  SSD are still pending.

---

## 1. Reference: the drive

- ST1600FM0013 is the **SED model** of the 1600 GB Mainstream Endurance series of the
  Seagate 1200.2, i.e. an **eMLC SAS SSD** (not an HDD).
- Vendor figures: about **1900 MB/s / 200,000 IOPS read**, **850 MB/s / 80,000 IOPS
  write**.
- The 1.8–1.9 GB/s are only reachable over **both SAS ports**: Seagate states that the
  series delivers more than a single 12 Gb/s port can carry. On a single port the
  realistic limit is about **1.1 GB/s**. Behind a 6G SAS enclosure it is about
  **550–600 MB/s** per port.
- The drive has strong internal ECC and full internal and external data-path protection
  (T10 DIF).

---

## 2. Diagnosis of the first measurements

### `jbod-staged.csv` (protected path, older version)

- Throughput almost constant at **3.3–3.65 MB/s**, independent of block size (128K/1M),
  queue depth (1–16) and number of jobs (1/4).
- Latency grows linearly with block size (128K: 40 ms, 1M: 290 ms). With 4 jobs it
  quadruples while throughput stays the same: **everything runs strictly one after the
  other**.
- 3.5 MB/s ≈ 7,000 × 512 bytes/s ≈ **140 µs per sector**. That is almost exactly the
  latency of one synchronous SG_IO call (a recent benchmark measures about 139 µs on
  average for `sg + SG_IO (v3)` with INQUIRY).
- **Diagnosis:** one synchronous SCSI command per 512-byte sector + global lock + 8×
  read amplification (as described in the README). That is about **0.2 %** of native
  performance.

### `raw-corrected.csv` (batched, no validation)

- 147–200 MB/s with one job. **QD 4/16 brings nothing**; only 4 jobs bring **430 MB/s**.
- Concurrency therefore equals exactly the **number of ublk queues**, because every
  queue thread blocks on its SG_IO. The ublk queue depth never reaches the SSD.
- 128K at QD 1 takes 856 µs; the SSD would need roughly 100–150 µs. The rest is software
  cost per request.

### The protected path of the batched version

`normal-final.csv` and `optimized-smoke.csv` (batched, **with** validation) stay at
3.7–3.8 MB/s on the real SSD, while the same code with `--raw-payload` reaches
148–430 MB/s. The per-sector Reed-Solomon/BCH validation was therefore the first
bottleneck on that machine. The same code reaches 116 MB/s on the emulator, so the
cause (CPU speed, error-correction path on real media, …) is not established yet.

---

## 3. Where one can attach at all

A 528-byte block device cannot exist under Linux:

- `sd` rejects formats other than 512/1024/2048/4096 (dmesg, for example
  `Unsupported sector size 520.`) and sets the capacity to 0.
- The block layer requires a logical block size that is a power of two.

Therefore **device-mapper, dm-integrity and everything else that sits on top of
`/dev/sdX` is out.** What remains:

| Approach | Expected loss | Effort / risk |
|---|---|---|
| **A. Reformat the drive natively to 512** | 0 % | low, but often fails on IBM SED SSDs |
| **B. IBM SAS RAID adapter (ipr) in a Power system** | ≈ 0 % (hardware) | Power only, not x86 |
| **C. Own kernel module (own block device, SCSI passthrough inside)** | about 5–20 % | ~800–1500 lines of C, out-of-tree |
| **D. ublk with asynchronous passthrough** | seq. about 10–40 %, 4K random about 40–70 % | Rust stays, rework of the I/O path |
| E. Patch `sd.c` directly | like C | invasive, must be redone with every kernel update |

> The percentages for C and D are estimates from the architecture, not measurements.
> D has since been implemented; see §9 for measured numbers.

### A – Reformatting

Worth a try, but it often fails: according to reports, IBM-branded SSDs, especially the
SED models, refuse reformatting (528 bytes works, 512 does not).

```sh
sudo sg_format --format --size=512 /dev/sgN     # attempt 1
# alternatively SeaChest_Format
# check/unlock the SED beforehand: sedutil-cli
```

Important for later: **FORMAT UNIT with 528 bytes works** – this is used as a fast
"format" replacement (see §6).

For the drive used here, reformatting to 512 is **not possible**; approach A is
therefore closed.

### B – IBM SAS RAID (ipr) on Power

528 bytes is the native IBM RAID format ("Advanced Function"): RAID block size 528
bytes for 512-byte disks, 4224 bytes for 4K disks; JBOD disks are formatted with
512/4096 and usable as `/dev/sdX`. In an L922 with an IBM PCIe3 SAS RAID adapter the
SSDs could run as a RAID-0 array with one disk each – Linux would see normal 512-byte
devices without software overhead. Not a solution for x86, but interesting as a
cross-check and usage path.

---

## 4. Option C: own kernel module ("sd528")

**Idea:** the same as sectorwrap, but in the kernel and asynchronous. Exactly one SCSI
command per block request, with the same queue depth as native.

### 4.1 Attaching without touching `sd`

- `sd` stays bound with capacity 0 – harmless.
- The module obtains the `scsi_device` explicitly, e.g. through a parameter
  `attach=H:C:T:L` with `scsi_host_lookup()` and `scsi_device_lookup()`. Safer than
  binding to everything automatically.
- Then check with **READ CAPACITY(16)** that the drive reports 528 bytes; otherwise
  abort.

### 4.2 Own blk-mq device

- `gendisk`, e.g. `/dev/sw528a`
- `logical_block_size = 512`, `physical_block_size = 4096`, `io_min = 4096`
  → filesystems align to 4K. With 8 logical sectors per physical block this avoids
  read-modify-write inside the drive.
- `max_hw_sectors` ≈ 1 MiB
- Queue depth from `sdev->queue_depth`

### 4.3 `queue_rq`

1. `scsi_alloc_request(sdev->request_queue, REQ_OP_DRV_IN/OUT, …)`
2. CDB: **READ(16) / WRITE(16)**, LBA 1:1 (user LBA n = device LBA n), transfer length =
   number of sectors
3. Per tag a pre-allocated buffer of N × 528 bytes, attached with `blk_rq_map_kern()`
4. `blk_execute_rq_nowait()` with an own `end_io`
5. The SCSI error handling of the midlayer applies as usual; set `scmd->allowed` for
   retries.

### 4.4 Completion

- **Read:** check the trailer per sector (LBA + CRC32C), copy 512 bytes into the bio
  pages (`rq_for_each_segment`), complete the request.
- **Write:** copy payload into the bounce buffer and generate the trailer before
  submitting.
- One copy per request costs far less than one CPU core at 1.9 GB/s.

### 4.5 Flush / FUA / Discard

- `REQ_OP_FLUSH` → SYNCHRONIZE CACHE
- `REQ_FUA` → FUA bit in WRITE(16)
- Do **not** offer discard at first (see §6).

### 4.6 Deliberately rejected: zero-copy via scatter-gather

Possible with an SG list of alternating 512-byte and 16-byte segments. That needs two
segments per sector and quickly runs into the HBA's `sg_tablesize` limit. Only worth it
if the copy is measurably limiting – not expected.

### 4.7 Language

C. Rust-for-Linux has blk-mq abstractions, but no SCSI abstractions are known.

---

## 5. Option D: stay in userspace (ublk)

### 5.1 Decouple concurrency from the queues

Synchronous SG_IO blocks the queue thread – that is the main problem. Alternatives:

- **Asynchronous `write()`/`read()` interface of `/dev/sgN` (sg v3).** Several
  outstanding commands per file descriptor (**16**, `SG_MAX_QUEUE`; a 17th `write()`
  fails with EDOM), more with several descriptors. Available today. **This is what the
  current worker uses.**
- **Thread pool** (e.g. 32 threads) with one synchronous SG_IO each. Simple, but more
  context switches.
- **Medium term ideal: io_uring passthrough over bsg** (`IORING_OP_URING_CMD`). A patch
  series (Yang Xiuwei, 2026) brings asynchronous SCSI passthrough commands over BSG with
  zero copy through fixed buffers; after review a v7 was announced in March 2026.
  **Merge status not verified.** ublk and SCSI would then share the same io_uring.

### 5.2 No per-sector cost

- Exactly one SCSI command per ublk request (implemented).
- Page-aligned buffers so that SG_IO can DMA directly instead of going through the sg
  reserve buffer.
- `UBLK_F_USER_COPY` or ublk zero copy.
- No allocations in the hot path, pre-allocate buffers per tag.

### 5.3 Limits

Even when implemented well, every I/O still costs two kernel ↔ userspace transitions.
Noticeable for 4K random at 200k IOPS, well reachable for sequential load.

---

## 6. Protection format: CRC instead of BCH

Probably the second-largest lever after concurrency.

### 6.1 Why correction brings little here

The SSD has its own strong ECC and T10 DIF data-path protection. Uncorrectable errors
are reported as **MEDIUM ERROR** instead of returning wrong data. The trailer usefully
protects against **misdirected or lost writes** and errors on the transfer path – for
that, **detection** is enough.

### 6.2 Trailer layout (528-byte sector, implemented as v2)

| Offset | Length | Content |
|---:|---:|---|
| 0 | 512 | Payload |
| 512 | 8 | LBA (little endian, 64 bit) |
| 520 | 4 | CRC32C over payload + LBA |
| 524 | 4 | Magic / format version |

- CRC32C runs on x86 with the SSE4.2 instruction at several GB/s per core; in the kernel
  `crc32c()` is hardware-accelerated automatically.
- Reed-Solomon/BCH only optionally, exclusively on the error path.

### 6.3 Convention "all zero = unwritten"

A sector whose 528 bytes are all zero counts as validly unwritten and returns 512 zero
bytes.

- **No hours-long format run** over 1.6 TB any more: `sg_format --size=528` or an SED
  crypto erase is enough.
- Later this also allows clean discard/UNMAP support. Important: `mkfs` sends discards by
  default; without this rule, discarded sectors would come back as CRC errors.

---

## 7. Measurement plan: determine the real upper limit first

The earlier "1–5 %" need a clean baseline. fio's `sg` engine talks to `/dev/sgN`
directly and (for sg character devices) asynchronously. Block size as a multiple of 528:

```sh
# sequential read, 1024 sectors per command
sudo fio --name=native-seq --filename=/dev/sg5 --ioengine=sg --rw=read \
    --bs=540672 --iodepth=16 --runtime=30 --time_based

# random read, 8 sectors (one 4224-byte group) per command
sudo fio --name=native-rand --filename=/dev/sg5 --ioengine=sg --rw=randread \
    --bs=4224 --iodepth=16 --runtime=30 --time_based
```

> **Correction (2026-11-27):** `--readonly` must not be set with `--ioengine=sg`: fio
> then opens `/dev/sgN` O_RDONLY and the `write()` of the sg driver (submitting the
> command) fails with EBADF. Without the option fio 3.39 aborted with EDOM at
> `iodepth=32`: sg v3 allows only 16 outstanding commands per file descriptor. The
> baseline now comes from the project's own tool `sectorwrap-bench` (see §9), which
> opens one descriptor per 16 commands.

- Result = yardstick for approaches C/D and at the same time proof that asynchronous sg
  achieves full performance on the HBA.
- Check whether **both SAS ports** are cabled; otherwise the maximum is about 1.1 GB/s
  instead of 1.9 GB/s (about 550–600 MB/s behind a 6G enclosure).
- Then run the same stages with `scripts/measure-blockdevice.sh` against the new device
  and evaluate as a percentage of the baseline. `measurements/analysis.ipynb` does this
  for all recorded series.

---

## 8. Order / next steps

1. [x] **A:** dropped – reformatting to 512 is not possible
2. [ ] **Baseline measurement in the lab** (`scripts/bench-native.sh`, already tested on
       the emulator); check the port cabling
3. [ ] **C:** kernel module skeleton: attach via `attach=H:C:T:L`, blk-mq setup,
       `queue_rq`, completion with CRC32C check (only if D misses the target)
4. [x] Define trailer format v2 (CRC32C, zero convention); mock backend/tests switched
5. [x] **D:** asynchronous ublk worker, verified on the emulator
6. [ ] Measure D on the real SSD against the baseline

---

## 9. Lab journal

### 2026-11-27 – Restart

**Constraints:** The SSD cannot be reformatted to 512 (approach A is dropped). The 6G
JBOD hardware is in a different lab, so development runs against an emulator and
measurements on the real drive follow later over SSH.

**Emulator:** Stock `scsi_debug` only knows 512/1024/2048/4096. A copy of
`drivers/scsi/scsi_debug.c` (kernel 6.12.113) with an additional `case 528` in the
`sector_size` switch, built as an out-of-tree module, provides a RAM-backed SCSI device
with 528-byte sectors. `sd` behaves as with the real SSD (`Unsupported sector size 528`,
capacity 0) and `/dev/sgN` works. Build instructions: `scripts/sd528-debug/README.md`.

**Decisions**

- Trailer v2 (§6.2) is implemented: LBA (u64) + CRC32C + magic in the first 16 tail
  bytes, all-zero = unwritten. Reed-Solomon/BCH is gone. 520 is no longer supported
  (tail too small for the trailer).
- Approach D (ublk, asynchronous) first, because an error in userspace does not endanger
  the machine. Approach C (kernel module) only if D misses the target.

### 2026-11-27 – Asynchronous ublk worker (approach D, first version)

**Implementation:** one ublk request = one SCSI command; submitted with a non-blocking
sg v3 `write()`, completed through `IORING_OP_POLL_ADD` on the sg descriptor in the same
io_uring as ublk. No thread blocks on the drive. At most 16 outstanding commands per
descriptor (`SG_MAX_QUEUE`; a 17th `write()` returns EDOM – which is also the fio
error), hence `depth/16` descriptors per queue. One buffer per tag holds the encoded or
to-be-decoded sectors (CRC32C included).

**Measurement on the emulator** (VM, 4 vCPUs, RAM medium with 150 µs artificial command
latency via `ndelay=150000`; CPU-bound, only a hint for the *software* overhead, not for
the SSD). "native" = `sectorwrap-bench` directly on `/dev/sg1`; v1/v2 =
`scripts/measure-blockdevice.sh` (fio, direct) on `/dev/ublkbN`. Because the worker caps a
request at 512 KiB, a 1M fio request becomes two 512K commands, so the native baseline for
the 1M stages uses 512K commands at twice the queue depth. Payload MB/s, sequential read:

| fio stage | native | v1 (batched, blocking) | v2 (async) | v1 / native | v2 / native |
|---|---:|---:|---:|---:|---:|
| 128K, QD1 | 773 | 116 | 573 | 15 % | 74 % |
| 1M, QD1 | 996 | 117 | 689 | 12 % | 69 % |
| 1M, QD4 | 972 | 117 | 694 | 12 % | 71 % |
| 1M, QD16 | 913 | 117 | 702 | 13 % | 77 % |

v1 is flat at about 117 MB/s regardless of the queue depth – the same shape the real SSD
showed – while v2 scales with it. With four jobs v2 reaches 2.4 GB/s against 0.37 GB/s
for v1. v2 lies inside the target corridor (loss 23–31 %) although emulator, fio and
the ublk queues share four vCPUs. The old synchronous version reached 0.2–5 % on real
hardware. All series, including the real-SSD ones, are plotted in
`measurements/analysis.ipynb`.

**Pending:** repeat on the real SSD in the lab; there 6G SAS (≈ 550–600 MB/s per port)
limits the throughput, so the relative overhead should come out smaller. Data integrity:
fio `--verify=crc32c` (512 MiB random write, read back completely) and ext4
mkfs/mount/cp/cmp ran without errors.

---

## Sources

- Seagate 1200.2 SAS SSD data sheet (model numbers, T10 DIF):
  https://www.seagate.com/www-content/datasheets/pdfs/nytro-1200-2-sas-ssdDS1947-1-1709DE-de_DE.pdf
- ST1600FM0013 performance figures (vendor claim):
  https://directmacro.com/seagate-st1600fm0013.html
- ST1600FM0013 – dual port exceeds one 12G port:
  https://www.exxactcorp.com/Seagate-ST1600FM0013-E135518
- FreeBSD forum, reformatting IBM 528 → 512:
  https://forums.freebsd.org/threads/help-to-reformat-ibm-hard-disk-528-to-512.95108/
- linux-scsi, "Unsupported sector size 520":
  https://lore.kernel.org/all/6970D64051BC6047987810C1EE37A0351B698AB0@SSIEXCH-MB3.ssi.samsung.com/
- IBM: Formatting to advanced function (528/4224):
  https://www.ibm.com/docs/TI0002C/p8ebk/format_advanced.htm
- IBM: Disk array overview (JBOD vs. Advanced Function):
  https://www.ibm.com/docs/P9ESS/p9ebk/diskarrayoverview.htm
- bsg io_uring SCSI passthrough, RFC v4:
  https://lwn.net/Articles/1055510/
- bsg io_uring SCSI passthrough, v6 including SG_IO latency measurement:
  https://patchew.org/linux/20260305012857.2136525-1-yangxiuwei@kylinos.cn
- v7 announcement:
  https://lkml.iu.edu/hypermail/linux/kernel/2603.0/10267.html
- ublk documentation:
  https://docs.kernel.org/block/ublk.html
