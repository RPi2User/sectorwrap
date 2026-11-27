# sectorwrap – Forschungsnotiz: 528-Byte-SAS-Datenträger mit geringem Overhead an Linux anbinden

**Forschungsfrage:** Wie kann ein Datenträger mit einer Sektorgröße ungleich 512 Byte
(hier 528 Byte) über eine Softwareschnittstelle (ublk, Kernelpatch, eigenes
Kernelmodul, Userspace-Dämon …) an ein Linux angebunden werden, das nur 512-Byte-
bzw. 4K-Blockgeräte kennt – mit einem Leistungsverlust von höchstens 10–50 %?

**Kernidee (unverändert):** Pro physischem Sektor werden nur die ersten 512 Byte
(bzw. 4096 Byte bei 4224-Byte-Sektoren) als Nutzdaten verwendet. Der Rest bleibt
ungenutzt oder trägt LBA-/Prüfsummen-Metadaten.

**Zielgerät:** Seagate ST1600FM0013 / IBM FRU 02AM752

---

## Kurzfazit

- Ohne jede Software-Anpassung ist es am schnellsten. Wenn das nicht geht, ist ein
  **eigenes Kernelmodul** mit einer Bounce-Puffer-Kopie der sichere Weg zu
  geschätzt nur 5–20 % Verlust.
- Ein **überarbeitetes ublk** kann das 10–50-%-Ziel bei sequentiellem I/O ebenfalls
  erreichen.
- Die Messdaten zeigen: Die Verluste in sectorwrap kommen fast vollständig von der
  **Architektur** (synchrone Einzelbefehle, keine Nebenläufigkeit), nicht vom
  Prinzip „512 Byte Nutzdaten pro 528-Byte-Sektor“.

---

## 1. Referenz: das Laufwerk

- ST1600FM0013 ist das **SED-Modell** der 1600-GB-Mainstream-Endurance-Reihe der
  Seagate 1200.2, also eine **eMLC-SAS-SSD** (keine HDD).
- Händlerangaben: ca. **1900 MB/s / 200.000 IOPS lesend**, **850 MB/s / 80.000 IOPS
  schreibend**.
- Die 1,8–1,9 GB/s gibt es nur über **beide SAS-Ports**: Seagate gibt an, dass die
  Serie mehr liefert, als ein einzelner 12-Gb/s-Port hergibt. An einem einzelnen
  Port liegt die realistische Obergrenze bei etwa **1,1 GB/s**.
- Das Laufwerk hat starke interne ECC und vollständigen internen und externen
  Datenpfadschutz (T10 DIF).

---

## 2. Diagnose der bisherigen Messungen

### `jbod-staged.csv` (geschützter Pfad, ältere Version)

- Durchsatz fast konstant bei **3,3–3,65 MB/s**, unabhängig von Blockgröße
  (128K/1M), QD (1–16) und Jobanzahl (1/4).
- Die Latenz steigt linear mit der Blockgröße (128K: 40 ms, 1M: 290 ms). Mit 4 Jobs
  vervierfacht sie sich, der Durchsatz bleibt gleich: **alles läuft strikt
  nacheinander**.
- 3,5 MB/s ≈ 7.000 × 512 Byte/s ≈ **140 µs pro Sektor**. Das entspricht fast genau
  der Latenz eines synchronen SG_IO-Aufrufs (ein aktueller Benchmark misst für
  `sg + SG_IO (v3)` mit INQUIRY im Mittel ca. 139 µs).
- **Diagnose:** ein synchroner SCSI-Befehl pro 512-Byte-Sektor + globales Lock +
  8-fache Leseverstärkung (wie im README beschrieben). Das sind etwa **0,2 %** der
  nativen Leistung.

### `raw-corrected.csv` (gebündelt, ohne Validierung)

- 147–200 MB/s mit einem Job. **QD 4/16 bringt nichts**, erst 4 Jobs bringen
  **430 MB/s**.
- Die Nebenläufigkeit entspricht also genau der **Zahl der ublk-Queues**, weil jeder
  Queue-Thread blockierend auf sein SG_IO wartet. Die ublk-Queue-Tiefe kommt nie bei
  der SSD an.
- 128K bei QD 1 dauert 856 µs, die SSD bräuchte grob 100–150 µs. Der Rest sind
  Software-Kosten pro Request (vermutlich Kopieren, Allokationen und Verarbeitung
  pro Sektor).

**Einschränkung:** `jbod-staged.csv` stammt von einer älteren Skriptversion (ohne
`run`-Spalte). Wie viel davon auf die BCH-Prüfung entfällt und wie viel auf die
Befehle pro Sektor, lässt sich daraus nicht trennen → mit dem aktuellen,
gebündelten Code neu messen (geschützter Pfad *und* `--raw-payload`).

---

## 3. Wo man überhaupt ansetzen kann

Ein 528-Byte-Blockgerät kann es unter Linux nicht geben:

- `sd` lehnt Formate außer 512/1024/2048/4096 ab (dmesg z. B.
  `Unsupported sector size 520.`) und setzt die Kapazität auf 0.
- Der Block-Layer verlangt eine logische Blockgröße, die eine Zweierpotenz ist.

Deshalb fallen **device-mapper, dm-integrity und alles andere aus, was auf einem
`/dev/sdX` aufsetzt.** Übrig bleiben:

| Ansatz | Erwarteter Verlust | Aufwand / Risiko |
|---|---|---|
| **A. Platte nativ auf 512 umformatieren** | 0 % | gering, klappt bei IBM-SED-SSDs aber oft nicht |
| **B. IBM-SAS-RAID-Adapter (ipr) im Power-System** | ≈ 0 % (Hardware) | nur auf Power, nicht x86 |
| **C. Eigenes Kernelmodul (eigenes Blockgerät, SCSI-Passthrough intern)** | ca. 5–20 % | ~800–1500 Zeilen C, out-of-tree |
| **D. ublk v2 mit asynchronem Passthrough** | seq. ca. 10–40 %, 4K random ca. 40–70 % | Rust bleibt, Umbau des I/O-Pfads |
| E. Patch direkt in `sd.c` | wie C | invasiv, bei jedem Kernel-Update neu einpflegen |

> Die Prozentwerte für C und D sind Schätzungen aus der Architektur, keine Messungen.

### A – Umformatieren

Einen Versuch wert, scheitert aber oft: Berichten zufolge verweigern IBM-gebrandete
SSDs, besonders die SED-Modelle, die Umformatierung (528 Byte funktioniert, 512 Byte
nicht).

```sh
sudo sg_format --format --size=512 /dev/sgN     # Versuch 1
# alternativ SeaChest_Format
# SED vorher prüfen/entsperren: sedutil-cli
```

Wichtig für später: **FORMAT UNIT mit 528 Byte funktioniert** – das wird in
Abschnitt 6 als schneller „Format“-Ersatz genutzt.

### B – IBM SAS RAID (ipr) auf Power

528 Byte ist das native IBM-RAID-Format („Advanced Function“): RAID-Blockgröße 528
Byte für 512er-Platten, 4224 Byte für 4K-Platten; JBOD-Platten sind mit 512/4096
formatiert und als `/dev/sdX` nutzbar. In einer L922 mit IBM-PCIe3-SAS-RAID-Adapter
könnten die SSDs als RAID-0-Array mit je einer Platte laufen – Linux sähe normale
512-Byte-Geräte, ohne Software-Overhead. Für x86 keine Lösung, aber als Gegenprobe
und Nutzungsweg interessant.

---

## 4. Empfehlung C: eigenes Kernelmodul („sd528“)

**Idee:** dasselbe wie sectorwrap, aber im Kernel und asynchron. Pro Block-Request
genau ein SCSI-Befehl, mit derselben Queue-Tiefe wie nativ.

### 4.1 Anbinden, ohne `sd` zu ändern

- `sd` bleibt mit Kapazität 0 gebunden – schadet nicht.
- Das Modul holt sich das `scsi_device` gezielt, z. B. über einen Parameter
  `attach=H:C:T:L` mit `scsi_host_lookup()` und `scsi_device_lookup()`. Sicherer als
  automatisch an alles zu binden.
- Danach per **READ CAPACITY(16)** prüfen, ob die Platte 528 Byte meldet; sonst
  abbrechen.

### 4.2 Eigenes blk-mq-Gerät

- `gendisk`, z. B. `/dev/sw528a`
- `logical_block_size = 512`, `physical_block_size = 4096`, `io_min = 4096`
  → Dateisysteme richten an 4K aus. Bei 8 logischen Sektoren pro physischem Block
  vermeidet das Read-Modify-Write in der Platte.
- `max_hw_sectors` ≈ 1 MiB
- Queue-Tiefe aus `sdev->queue_depth`

### 4.3 `queue_rq`

1. `scsi_alloc_request(sdev->request_queue, REQ_OP_DRV_IN/OUT, …)`
2. CDB: **READ(16) / WRITE(16)**, LBA 1:1 (Nutzer-LBA n = Geräte-LBA n),
   Transfer Length = Anzahl Sektoren
3. Pro Tag vorab allozierter Puffer mit N × 528 Byte, angehängt mit
   `blk_rq_map_kern()`
4. `blk_execute_rq_nowait()` mit eigenem `end_io`
5. SCSI-Fehlerbehandlung des Midlayers greift normal; `scmd->allowed` für Retries
   setzen.

### 4.4 Completion

- **Lesen:** pro Sektor Trailer prüfen (LBA + CRC32C), 512 Byte in die Bio-Seiten
  kopieren (`rq_for_each_segment`), Request abschließen.
- **Schreiben:** vor dem Absenden Nutzdaten in den Bounce-Puffer kopieren und den
  Trailer erzeugen.
- Eine Kopie pro Request kostet bei 1,9 GB/s weit weniger als einen CPU-Kern.

### 4.5 Flush / FUA / Discard

- `REQ_OP_FLUSH` → SYNCHRONIZE CACHE
- `REQ_FUA` → FUA-Bit im WRITE(16)
- Discard zunächst **nicht** anbieten (siehe Abschnitt 6).

### 4.6 Bewusst verworfen: Zero-Copy über Scatter-Gather

Möglich über eine SG-Liste mit abwechselnd 512-Byte- und 16-Byte-Segmenten. Das
braucht aber zwei Segmente pro Sektor und läuft schnell in das `sg_tablesize`-Limit
des HBA. Lohnt sich nur, wenn die Kopie messbar limitiert – nicht zu erwarten.

### 4.7 Sprache

C. Rust-for-Linux hat zwar blk-mq-Abstraktionen, SCSI-Abstraktionen sind nicht
bekannt.

---

## 5. Empfehlung D: im Userspace bleiben (ublk v2)

### 5.1 Nebenläufigkeit von den Queues entkoppeln

Synchrones SG_IO blockiert den Queue-Thread – das ist das Hauptproblem. Alternativen:

- **Asynchrone `write()`/`read()`-Schnittstelle von `/dev/sgN` (sg v3).** Mehrere
  ausstehende Befehle pro File-Deskriptor (vermutlich 16), mit mehreren Deskriptoren
  entsprechend mehr. Heute verfügbar.
- **Thread-Pool** (z. B. 32 Threads) mit je einem synchronen SG_IO. Einfach, aber
  mehr Kontextwechsel.
- **Mittelfristig ideal: io_uring-Passthrough über bsg** (`IORING_OP_URING_CMD`).
  Eine Patchserie (Yang Xiuwei, 2026) bringt asynchrone SCSI-Passthrough-Befehle über
  BSG mit Zero-Copy über feste Puffer; nach Review war im März 2026 eine v7
  angekündigt. **Merge-Status nicht verifiziert.** Damit liefen ublk und SCSI über
  denselben io_uring.

### 5.2 Keine Kosten pro Sektor

- Pro ublk-Request genau ein SCSI-Befehl (bereits umgesetzt).
- Seitenausgerichtete Puffer, damit SG_IO direkt per DMA schreibt statt über den
  sg-Reservepuffer.
- `UBLK_F_USER_COPY` oder ublk-Zero-Copy.
- Keine Allokationen im Hot Path, Puffer pro Tag vorab allozieren.

### 5.3 Grenzen

Auch gut umgesetzt bleiben pro I/O zwei Wechsel Kernel ↔ Userspace. Für 4K-Random
mit 200k IOPS spürbar, für sequentielle Last gut erreichbar.

---

## 6. Schutzformat: CRC statt BCH

Vermutlich der zweitgrößte Hebel nach der Nebenläufigkeit.

### 6.1 Warum Korrektur hier kaum etwas bringt

Die SSD hat eigene starke ECC und T10-DIF-Datenpfadschutz. Nicht korrigierbare Fehler
meldet sie als **MEDIUM ERROR**, statt falsche Daten zu liefern. Der Trailer schützt
sinnvoll gegen **fehlgeleitete oder verlorene Writes** und Fehler auf dem
Übertragungsweg – dafür reicht **Erkennung**.

### 6.2 Vorgeschlagenes Trailer-Layout (528-Byte-Sektor)

| Offset | Länge | Inhalt |
|---:|---:|---|
| 0 | 512 | Nutzdaten |
| 512 | 8 | LBA (little endian, 64 bit) |
| 520 | 4 | CRC32C über Nutzdaten + LBA |
| 524 | 4 | Magic / Formatversion |

- CRC32C läuft auf x86 per SSE4.2-Befehl mit mehreren GB/s pro Kern; im Kernel ist
  `crc32c()` automatisch hardwarebeschleunigt.
- Reed-Solomon/BCH nur noch optional, ausschließlich auf dem Fehlerpfad.

### 6.3 Konvention „alles null = ungeschrieben“

Ein Sektor, dessen 528 Byte vollständig null sind, gilt als gültig ungeschrieben und
liefert 512 Nullbytes.

- **Kein stundenlanger Format-Lauf** über 1,6 TB mehr nötig:
  `sg_format --size=528` oder ein SED-Crypto-Erase genügt.
- Später lässt sich so auch Discard/UNMAP sauber unterstützen. Wichtig: `mkfs`
  schickt standardmäßig Discards; ohne diese Regel würden gelöschte Sektoren als
  CRC-Fehler zurückkommen.

---

## 7. Messplan: zuerst die echte Obergrenze bestimmen

Die bisherigen „1–5 %“ brauchen eine saubere Basis. fios `sg`-Engine spricht
`/dev/sgN` direkt und (für sg-Zeichengeräte) asynchron an. Blockgröße als Vielfaches
von 528:

```sh
# sequentiell lesen, 1024 Sektoren pro Befehl
sudo fio --name=native-seq --filename=/dev/sg5 --ioengine=sg --rw=read \
    --bs=540672 --iodepth=32 --runtime=30 --time_based

# random lesen, 8 Sektoren (eine 4224-Byte-Gruppe) pro Befehl
sudo fio --name=native-rand --filename=/dev/sg5 --ioengine=sg --rw=randread \
    --bs=4224 --iodepth=64 --runtime=30 --time_based
```

> **Korrektur (2026-11-27):** `--readonly` darf bei `--ioengine=sg` nicht gesetzt werden:
> fio öffnet `/dev/sgN` dann O_RDONLY, und das `write()` des sg-Treibers (Befehl
> absenden) scheitert mit EBADF. Ohne die Option brach fio 3.39 auf dem
> emulierten 528-Gerät mit EDOM ab (`engines/sg.c`, Ursache offen). Die Baseline
> kommt deshalb aus dem eigenen Werkzeug `sectorwrap-bench` (siehe §9).

- Ergebnis = Messlatte für Ansatz C/D und gleichzeitig Nachweis, dass asynchrones sg
  auf dem HBA die volle Leistung schafft.
- Prüfen, ob **beide SAS-Ports** verkabelt sind; sonst liegt das Maximum bei etwa
  1,1 GB/s statt 1,9 GB/s.
- Danach dieselben Stufen mit `scripts/measure-blockdevice.sh` gegen das neue Gerät
  fahren und als Prozent der Basis auswerten.

---

## 8. Reihenfolge / nächste Schritte

1. [x] **A:** entfällt – Umformatieren auf 512 ist nicht möglich
2. [ ] **Basismessung im Lab** (`scripts/bench-native.sh`, im Emulator bereits getestet) mit fio `--ioengine=sg` (Abschnitt 7), Portverkabelung prüfen
3. [ ] **C:** Kernelmodul-Gerüst: Anbindung über `attach=H:C:T:L`, blk-mq-Setup,
       `queue_rq`, Completion mit CRC32C-Prüfung
4. [ ] Trailer-Format v2 (CRC32C, Null-Konvention) festlegen; Mock-Backend/Tests in
       sectorwrap darauf umstellen
5. [ ] Messung C gegen Basis; optional D (ublk v2) als Userspace-Vergleich

---

---

## 9. Laborjournal

### 2026-11-27 – Neustart

**Randbedingungen:** Die SSD lässt sich nicht auf 512 umformatieren (Ansatz A
entfällt). Die 6G-JBOD-Hardware steht in einem anderen Labor, die Entwicklung
läuft daher gegen einen Emulator, die Messung im Labor später per SSH.

**Emulator:** Stock-`scsi_debug` kennt nur 512/1024/2048/4096. Eine Kopie von
`drivers/scsi/scsi_debug.c` (Kernel 6.12.113) mit zusätzlichem `case 528` im
`sector_size`-Switch, als Out-of-tree-Modul gebaut, liefert ein RAM-gestütztes
SCSI-Gerät mit 528-Byte-Sektoren. `sd` verhält sich wie bei der echten SSD
(`Unsupported sector size 528`, Kapazität 0), `/dev/sgN` funktioniert.
Bauanleitung: `scripts/sd528-debug/README.md`.

**Entscheidungen**

- Trailer v2 (§6.2) ist umgesetzt: LBA (u64) + CRC32C + Magic in den ersten
  16 Tail-Bytes, alles-null = ungeschrieben. Reed-Solomon/BCH entfällt. 520 wird
  nicht mehr unterstützt (Tail zu klein für Trailer).
- Zuerst Ansatz D (ublk, asynchron), weil ein Fehler im Userspace die Maschine
  nicht gefährdet. Ansatz C (Kernelmodul) nur, wenn D das Ziel verfehlt.

### 2026-11-27 – Asynchroner ublk-Worker (Ansatz D, erster Stand)

**Umsetzung:** ein ublk-Request = ein SCSI-Befehl; Absenden per
nicht-blockierendem sg-v3-`write()`, Completion per `IORING_OP_POLL_ADD` auf dem
sg-Deskriptor in derselben io_uring wie ublk. Kein Thread blockiert auf der
Platte. Pro Deskriptor höchstens 16 offene Befehle (`SG_MAX_QUEUE`, ein 17. `write()`
liefert EDOM – das ist auch der fio-Fehler), daher `depth/16` Deskriptoren pro
Queue. Kopie pro Request: Encode/Decode samt CRC32C in Puffer pro Tag.

**Messung im Emulator** (VM, 4 vCPU, RAM-Medium mit 150 µs künstlicher
Befehlslatenz, `ndelay=150000`; CPU-gebunden, nur als Anhaltspunkt für den
*Software*-Overhead, nicht für die SSD). „nativ“ = `sectorwrap-bench` direkt auf
`/dev/sg1`, „ublk“ = fio (io_uring, direct) auf `/dev/ublkbN`, Nutzdaten-MB/s:

| Last | nativ | ublk | ublk/nativ |
|---|---:|---:|---:|
| 4K randread, QD1 | 26,4 | 24,6 | 92 % |
| 4K randread, QD32 | 458,8 | 343 | 75 % |
| 4K randread, QD32, 4 Jobs | 1360,9 | 1067 | 78 % |
| 128K read, QD16 | 2023,6 | 1336 | 66 % |
| 128K read, QD16, 4 Jobs | 5447 | 3248 | 60 % |
| 512K read, QD16 | 933,7 | 750 | 80 % |
| 4K randwrite, QD32 | 482,8 | 361 | 75 % |
| 128K write, QD16 | 2053,3 | 1346 | 66 % |

Das liegt bereits im Zielkorridor (Verlust 8–40 %), obwohl Emulator, fio und
ublk-Queues sich vier vCPUs teilen. Die alte synchrone Version erreichte auf
echter Hardware 0,2–5 %. **Ausstehend:** Wiederholung auf der echten SSD im Lab;
dort begrenzt das 6G-SAS (≈ 550–600 MB/s je Port) den Durchsatz, der relative
Overhead dürfte deshalb kleiner ausfallen. Datenintegrität: fio `--verify=crc32c`
(512 MiB Random-Write, vollständig zurückgelesen) und ext4 mkfs/mount/cp/cmp
fehlerfrei.

## Quellen

- Seagate 1200.2 SAS SSD Datenblatt (Modellnummern, T10 DIF):
  https://www.seagate.com/www-content/datasheets/pdfs/nytro-1200-2-sas-ssdDS1947-1-1709DE-de_DE.pdf
- ST1600FM0013 Leistungsdaten (Händlerangabe):
  https://directmacro.com/seagate-st1600fm0013.html
- ST1600FM0013 – Dual-Port übersteigt einen 12G-Port:
  https://www.exxactcorp.com/Seagate-ST1600FM0013-E135518
- FreeBSD-Forum, IBM 528 → 512 umformatieren:
  https://forums.freebsd.org/threads/help-to-reformat-ibm-hard-disk-528-to-512.95108/
- linux-scsi, „Unsupported sector size 520“:
  https://lore.kernel.org/all/6970D64051BC6047987810C1EE37A0351B698AB0@SSIEXCH-MB3.ssi.samsung.com/
- IBM: Formatting to advanced function (528/4224):
  https://www.ibm.com/docs/TI0002C/p8ebk/format_advanced.htm
- IBM: Disk array overview (JBOD vs. Advanced Function):
  https://www.ibm.com/docs/P9ESS/p9ebk/diskarrayoverview.htm
- bsg io_uring SCSI-Passthrough, RFC v4:
  https://lwn.net/Articles/1055510/
- bsg io_uring SCSI-Passthrough, v6 inkl. SG_IO-Latenzmessung:
  https://patchew.org/linux/20260305012857.2136525-1-yangxiuwei@kylinos.cn
- v7-Ankündigung:
  https://lkml.iu.edu/hypermail/linux/kernel/2603.0/10267.html
- ublk-Dokumentation:
  https://docs.kernel.org/block/ublk.html
