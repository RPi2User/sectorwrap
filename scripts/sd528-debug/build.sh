#!/bin/bash
# Build a scsi_debug copy that accepts sector_size=528 (kernel source from kernel.org).
set -euo pipefail
dir=${1:-/root/sd528}
tag=${KERNEL_TAG:-v$(uname -r | sed -E 's/^([0-9]+\.[0-9]+\.[0-9]+).*/\1/')}
base=https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/plain/drivers/scsi
mkdir -p "$dir"
cd "$dir"
for f in scsi_debug.c scsi_logging.h sd.h; do
    curl -sSfL -o "$f" "$base/$f?h=$tag"
done
python3 - <<'PY'
p = "scsi_debug.c"
s = open(p).read()
old = "\tcase  512:\n\tcase 1024:\n"
assert old in s, "sector_size switch not found"
open(p, "w").write(s.replace(old, "\tcase  512:\n\tcase  528:\n\tcase 1024:\n", 1))
PY
cat > Makefile <<MK
obj-m += sd528_debug.o
sd528_debug-y := scsi_debug.o
ccflags-y += -I\$(src)
all:
	\$(MAKE) -C /lib/modules/\$(shell uname -r)/build M=\$(PWD) modules
MK
make
echo "built $dir/sd528_debug.ko (kernel source tag $tag)"
