#!/usr/bin/env bash
# One drive against the Seagate 1200.2 data sheet, for measurements/analysis.ipynb (datasheet.csv):
# 128 KiB sequential and 4K random (QD32) over one port and over both ports at once, 4K QD1 latency,
# writes with the write cache as delivered (WCE=0) and enabled (current value only, restored on exit).
#   scripts/eval-datasheet.sh /dev/sgA /dev/sgB [--read-only] > datasheet.csv
# sgA and sgB are the two ports of the same drive. Without --read-only the script DESTROYS DATA in device
# blocks 0..32,000,000 (it writes them before it reads them). --read-only sends READ commands only and
# reads blocks 100,000,000..116,000,000 and 200,000,000..216,000,000, which must hold written data.
# /dev/cpu_dma_latency is held at 0 for the whole run.
# Output: CSV on stdout: drive,mode,wce,workload,ports,qd_per_port,payload_mb_s,raw_mb_s,iops,p50_us
set -euo pipefail
A=$1; B=$2; MODE=${3:-}
BENCH=/usr/local/bin/sectorwrap-bench
serial() { sg_vpd -p sn "$1" | sed -n 's/.*serial number: *//p' | tr -d ' '; }
SN=$(serial "$A")
[ "$SN" = "$(serial "$B")" ] || { echo "$A and $B are not the same drive" >&2; exit 1; }
for d in "$A" "$B"; do ! fuser -s "$d" || { echo "$d is in use (mapped?)" >&2; exit 1; }; done
if [ "$MODE" = --read-only ]; then LABEL=read-only RA="100000000 16000000" RB="200000000 16000000"
else LABEL=full RA="0 16000000" RB="16000000 16000000"; fi
TMP=$(mktemp -d)
python3 -c 'import os,struct,time; f=os.open("/dev/cpu_dma_latency",os.O_WRONLY); os.write(f,struct.pack("i",0)); time.sleep(10**6)' &
HOLDER=$!

wce() { # 0|1: set WCE in the caching mode page of the drive (current values, SP=0), rest of the page unchanged
    local cur
    cur=$(sg_modes -p 8 -c 0 -r "$A" | od -An -tx1 -v | tr -s ' \n' ' ')
    python3 - "$1" $cur > "$TMP/wce.bin" <<'PY'
import sys
raw = bytes(int(x, 16) for x in sys.argv[2:])
bd = int.from_bytes(raw[6:8], "big")              # MODE SENSE(10) header, block descriptor length
page = bytearray(raw[8 + bd:])
page = page[:page[1] + 2]
page[0] &= 0x3f                                   # PS is reserved in MODE SELECT
page[2] = (page[2] | 0x04) if sys.argv[1] == "1" else (page[2] & ~0x04 & 0xff)
sys.stdout.buffer.write(bytes(8) + bytes(page))   # MODE SELECT(10) header without block descriptor
PY
    local len; len=$(stat -c %s "$TMP/wce.bin")
    sg_raw -s "$len" -i "$TMP/wce.bin" "$A" 55 10 00 00 00 00 00 00 "$(printf %02x "$len")" 00 > /dev/null 2>&1
    # the other port reports "mode parameters changed" once; consume that unit attention
    sg_readcap -l "$B" > /dev/null 2>&1 || true
    [ "$(sginfo -c "$A" | awk '/Write Cache Enabled/ {print $NF}')" = "$1" ]
}
cleanup() {
    [ "$MODE" = --read-only ] || wce 0 || echo "WARNING: could not restore WCE=0 on $A" >&2
    kill "$HOLDER" 2>/dev/null || true
    rm -rf "$TMP"
}
trap cleanup EXIT
sleep 0.5

bench() { # csv dev runtime pattern blocks qd start range [--write]
    local csv=$1 dev=$2 rt=$3 pat=$4 blk=$5 qd=$6 start=$7 range=$8; shift 8
    local w=(); [ "${1:-}" = --write ] && w=(--write --yes-destroy-data)
    "$BENCH" "$dev" --pattern "$pat" --blocks "$blk" --qd "$qd" --threads 1 --runtime "$rt" \
        --start "$start" --range "$range" --csv "$csv" --label x "${w[@]}" > /dev/null 2>&1
}
row() { # wce workload ports qd csv...
    python3 - "$@" <<'PY'
import csv, sys
wce, workload, ports, qd, *files = sys.argv[1:]
rows = [list(csv.DictReader(open(f)))[-1] for f in files]
s = lambda k: sum(float(r[k]) for r in rows)
p50 = max(float(r["lat_p50_us"]) for r in rows)
print("%s,%s,%s,%s,%.1f,%.1f,%.0f,%.0f" % (wce, workload, ports, qd,
      s("payload_mb_s"), s("raw_mb_s"), s("iops"), p50))
PY
}
emit() { echo "${SN:0:8},$LABEL,$(row "$@")"; }
one() { # wce workload pattern blocks qd [--write]
    rm -f "$TMP"/a.csv; bench "$TMP"/a.csv "$A" 10 "$3" "$4" "$5" $RA ${6:-}
    emit "$1" "$2" A "$5" "$TMP"/a.csv; }
two() { # wce workload pattern blocks qd_per_port [--write]
    rm -f "$TMP"/a.csv "$TMP"/b.csv
    bench "$TMP"/a.csv "$A" 10 "$3" "$4" "$5" $RA ${6:-} & local p1=$!
    bench "$TMP"/b.csv "$B" 10 "$3" "$4" "$5" $RB ${6:-} & local p2=$!
    wait $p1; wait $p2
    emit "$1" "$2" A+B "$5" "$TMP"/a.csv "$TMP"/b.csv; }

echo "drive,mode,wce,workload,ports,qd_per_port,payload_mb_s,raw_mb_s,iops,p50_us"
W=-
if [ "$MODE" != --read-only ]; then
    W=0
    # write both ranges completely (2 x 8.45 GB) so that no read hits a deallocated block
    bench "$TMP"/a.csv "$A" 40 seq 1024 16 $RA --write & p1=$!
    bench "$TMP"/b.csv "$B" 40 seq 1024 16 $RB --write & p2=$!
    wait $p1; wait $p2
fi
one $W "seq read 128K" seq 256 32
two $W "seq read 128K" seq 256 16
one $W "seq read 512K" seq 1024 16
two $W "seq read 512K" seq 1024 16
one $W "rand read 4K" rand 8 32
two $W "rand read 4K" rand 8 16
two $W "rand read 4K" rand 8 32
one $W "rand read 4K" rand 8 1
[ "$MODE" = --read-only ] && exit 0
for w in 0 1; do
    wce $w
    one $w "seq write 128K" seq 256 32 --write
    two $w "seq write 128K" seq 256 16 --write
    one $w "rand write 4K" rand 8 32 --write
    two $w "rand write 4K" rand 8 16 --write
    one $w "rand write 4K" rand 8 1 --write
done
