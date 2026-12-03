#!/usr/bin/env bash
# Latency at low queue depth under different PM QoS limits (/dev/cpu_dma_latency), native sg against
# sectorwrap, for measurements/analysis.ipynb (cstate.csv).
#   SG=/dev/sgN scripts/eval-cstate-probe.sh > cstate.csv
#   LIMITS="none 100 69 20 2 0" selects the limits in µs ("none" = no limit).
# Writes payload 16..64 GiB of the drive (DESTROYS DATA there) before it measures random reads in it.
# Output: CSV on stdout: limit_us,tool,rw,bs,qd,iops,p50_us,p99_us
set -euo pipefail
SG=${SG:-/dev/sg7}
SW=/usr/local/bin/sectorwrap
BENCH=/usr/local/bin/sectorwrap-bench
fiorun() { # limit rw bs qd
    fio --name=p --direct=1 --runtime=8 --time_based --randrepeat=0 --norandommap --output-format=json \
        --offset=16g --size=48g --filename="$DEV" --ioengine=io_uring --rw="$2" --bs="$3" --iodepth="$4" |
    python3 -c 'import json,sys; j=json.load(sys.stdin)["jobs"][0]; r=j["read" if "read" in sys.argv[3] else "write"]; p=r["clat_ns"]["percentile"]
print(",".join(sys.argv[1:]) + ",%.0f,%.0f,%.0f" % (r["iops"], p["50.000000"]/1000, p["99.000000"]/1000))' "$1" sectorwrap "$2" "$3" "$4"
}
nat() { # limit qd
    local tmp; tmp=$(mktemp -u --suffix=.csv)
    "$BENCH" "$SG" --pattern rand --blocks 8 --qd "$2" --threads 1 --runtime 8 --start 33554432 --range 100663296 --csv "$tmp" --label x >/dev/null
    python3 -c 'import csv,sys; r=list(csv.DictReader(open(sys.argv[1])))[-1]
print(",".join(sys.argv[2:]) + ",%.0f,%.0f,%.0f" % (float(r["iops"]), float(r["lat_p50_us"]), float(r["lat_p99_us"])))' "$tmp" "$1" native randread 4k "$2"
    rm -f "$tmp"
}
[ -n "${NOHEADER:-}" ] || echo "limit_us,tool,rw,bs,qd,iops,p50_us,p99_us"
out=$("$SW" start "$SG"); DEV=$(grep -o '/dev/ublkb[0-9]*' <<<"$out" | head -1)
# write the measured range (payload 16..64 GiB = device blocks 33554432..134217728) before reading
fio --name=fill --filename="$DEV" --direct=1 --ioengine=io_uring --rw=write --bs=1m --iodepth=16 \
    --offset=16g --size=48g --output-format=terse >/dev/null
for limit in ${LIMITS:-none 100 69 20 2 0}; do
    holder=
    if [ "$limit" != none ]; then
        python3 -c 'import os,struct,sys,time; f=os.open("/dev/cpu_dma_latency",os.O_WRONLY); os.write(f,struct.pack("i",int(sys.argv[1]))); time.sleep(10**6)' "$limit" &
        holder=$!
        sleep 0.5
    fi
    for qd in 1 2 4 8 16; do nat "$limit" "$qd"; fiorun "$limit" randread 4k "$qd"; done
    fiorun "$limit" randwrite 4k 1
    fiorun "$limit" randwrite 4k 4
    [ -n "$holder" ] && kill "$holder" && wait "$holder" 2>/dev/null || true
done
"$SW" stop "$DEV" >/dev/null
