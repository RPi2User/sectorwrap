# sd528-debug – emulated 528-byte SCSI disk

Stock `scsi_debug` rejects `sector_size=528`. This builds a patched copy as an
out-of-tree module, so the whole sectorwrap stack can be tested without the
real SSD. **Run it only in a throw-away VM**, never on a machine you care about.

```sh
sudo ./build.sh                  # needs linux-headers, curl, make, gcc
sudo insmod /root/sd528/sd528_debug.ko sector_size=528 dev_size_mb=1024 \
     max_queue=128 delay=0 ndelay=0
sg_scan -i                       # the emulated disk shows up as "scsi_debug"
sg_readcap -l /dev/sgN           # Logical block length=528 bytes
```

`sd` binds with `Unsupported sector size 528` and capacity 0, exactly like the
real drive. The medium is RAM; `delay=0 ndelay=0` removes the default
one-jiffy completion delay. Remove with `rmmod sd528_debug`.
