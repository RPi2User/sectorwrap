#!/bin/bash
# Native baseline sweep for a 528-byte SCSI generic device (no sectorwrap in the path).
# Usage: scripts/bench-native.sh /dev/sgN out.csv [runtime_s] [label]
# Reads only. Needs the sectorwrap-bench binary next to this repo's target dir.
set -euo pipefail
dev=${1:?usage: $0 /dev/sgN out.csv [runtime_s] [label]}
out=${2:?usage: $0 /dev/sgN out.csv [runtime_s] [label]}
runtime=${3:-5}
label=${4:-native}
bench=${BENCH:-$(dirname "$0")/../target/release/sectorwrap-bench}
for pattern in seq rand; do
    for blocks in 8 256 1024 2048; do   # 4 KiB, 128 KiB, 512 KiB, 1 MiB payload
        for qd in 1 2 4 8 16 32 64; do
            "$bench" "$dev" --pattern "$pattern" --blocks "$blocks" --qd "$qd" \
                --runtime "$runtime" --csv "$out" --label "$label" 2>&1 | tail -1
        done
    done
done
