#!/usr/bin/env bash
# Boot the kernel under QEMU and run the in-tree test programs from the
# initramfs, checking the serial output and the exit status the kernel
# reports through QEMU. Needs `scripts/build.sh ARCH` first.
#
#   scripts/qemu-test.sh ARCH
set -uo pipefail

arch=$1
cd "$(dirname "$0")/.." || exit 2
out=target/mos/$arch
fail=0

# t NAME STATUS "CMDLINE" [extra qemu args...]; expected substrings on stdin
t() {
    local name=$1 want=$2 cmdline=$3 status line ok=1
    shift 3
    timeout "${MOS_TIMEOUT:-120}" scripts/qemu.sh "$arch" "$out/kernel" "$out/test.cpio" "$cmdline" "$@" </dev/null >"$out/$name.log" 2>&1
    status=$?
    [[ $status == "$want" ]] || { echo "FAIL $name: exit status $status, expected $want" && ok=0; }
    while IFS= read -r line; do
        grep -qF -- "$line" "$out/$name.log" || { echo "FAIL $name: missing: $line" && ok=0; }
    done
    if [[ $ok == 1 ]]; then
        echo "PASS $name"
    else
        fail=1
        cat "$out/$name.log"
    fi
}

# where the machine layer found its devices: on aarch64 in the device tree
# QEMU generates (node names and addresses are the tree's), on x86_64 they
# are the PC's fixed ones
if [[ $arch == aarch64 ]]; then
    platform='[mos] platform: gic /intc@8000000: distributor 0x8000000, cpu interface 0x8010000
[mos] platform: console /pl011@9000000 at 0x9000000'
else
    platform='[mos] platform: fixed PC devices (8259, 8254, 16550 at 0x3f8); no firmware tables are read'
fi

# M1: banner and clean power-off; M3: initramfs, ELF loading, argv
t boot-hello 0 "init=/bin/hello -- one two" <<EOF
[mos] minimal_os
 on $arch
$platform
[mos] initramfs: 7 entries
hello from user mode
arg 1: one
arg 2: two
[mos] init exited: code=0
[mos] power off: exit status 0
EOF

# M2 to M4: memory, time, files, pipes, threads, futexes, fork, exec, signals,
# preemption by the timer interrupt
t selftest 0 "init=/bin/mos-run -- /bin/selftest" <<'EOF'
ok   thread pointer
ok   clock_nanosleep
ok   getdents64
ok   /proc/self/maps
ok   bad user pointer is EFAULT
ok   thread ran and was joined
ok   futex wait times out
ok   fork copies memory
ok   execve
ok   handler ran and returned
ok   SIGSEGV handler gets si_addr
ok   a spinning process is preempted
unimplemented syscall 9999 (?)
selftest: 52 passed, 0 failed
[run] exit code=0
EOF

# the exit status of init reaches the host
t exit-status 127 "init=/bin/mos-run -- /bin/missing" <<'EOF'
[run] exec failed: errno 2
[mos] power off: exit status 127
EOF

# no init: the kernel reports it and stops with the panic status
t no-init 125 "init=/bin/missing" <<'EOF'
[mos] panic: cannot start init: errno 2
EOF

# Block devices from user mode: /bin/blktest runs as init on /dev/blkN and
# its exit status is the verdict.
#
#   ramdisk (both architectures): the block layer and its file interface
#   (read, write, pread64, pwrite64, lseek, fsync, the size ioctls and the
#   error contract) on a RAM disk, which needs no device and no interrupt.
#
#   virtio-blk (aarch64): the same on a virtio-mmio disk, whose requests are
#   completed by the device's interrupt. The guest reads sector 0, writes
#   sectors 1 to 11, flushes and reads them back, and checks that the
#   virtio0 count in /proc/interrupts rose by at least one per request; this
#   script then looks at the disk image for what the guest wrote, and for
#   the kernel's report, after the I/O, that every DMA frame came back. The
#   RAM disk is exercised in the same boot, as a second device. QEMU offers
#   the legacy transport unless told otherwise, and only the modern one is
#   supported (spec 02).
#
#   virtio-blk-masked (aarch64): the negative control. With mos.irq_off the
#   disk's interrupt line stays masked at the controller, and a child's read
#   of sector 0 must still be blocked 2 s later, the virtio0 count unmoved,
#   although at least 1000 timer interrupts passed, the scheduler ran after
#   each, and the parent made the kernel retry every blocked system call 20
#   times (a byte through a pipe is such an event). If anything polled the
#   device (the scheduler, the tick, a retried syscall) the request would
#   complete: the child's read would
#   return, it would print "blktest: FAIL the read completed with the
#   interrupt line masked" and exit, and the parent would find it gone and
#   exit with status 1. A request completes because the interrupt was
#   delivered, or not at all.
t ramdisk 0 "init=/bin/blktest mos.ramdisk=32 -- io /dev/blk0" <<'EOF'
blktest: /dev/blk0: 32768 bytes, block size 512
blktest: /dev/blk0: wrote, flushed and read back 11 sectors
blktest: io ok
[mos] power off: exit status 0
EOF

if [[ $arch == aarch64 ]]; then
    img=$out/blk.img
    magic='minimal_os block test'
    disk=(-global virtio-mmio.force-legacy=false -drive "file=$img,if=none,format=raw,id=d0" -device "virtio-blk-device,drive=d0")
    rm -f "$img"
    printf '%s' "$magic" >"$img"
    truncate -s 1M "$img"
    t virtio-blk 0 "init=/bin/blktest mos.ramdisk=32 -- io /dev/blk0:virtio0 /dev/blk1" "${disk[@]}" <<'EOF'
[mos] virtio-blk: blk0: 2048 sectors, block size 512, write cache, irq 79 (edge)
[mos] devices: /virtio_mmio@a003e00/virtio: virtio-blk
 79:          0  edge   virtio0
blktest: /dev/blk0: 1048576 bytes, block size 512
blktest: /dev/blk0: sector 0 holds the test magic
blktest: /dev/blk0: wrote, flushed and read back 11 sectors
blktest: /dev/blk0: irq virtio0
blktest: /dev/blk1: wrote, flushed and read back 11 sectors
blktest: io ok
[mos] devices: all unbound, 0 DMA frames not returned
[mos] power off: exit status 0
EOF
    # what the guest wrote reached the image: sector k is 512 times the k-th
    # letter, and sector 0 is as it was
    letters=ABCDEFGHIJK
    for k in {1..11}; do
        letter=${letters:k-1:1}
        if [[ $(dd if="$img" bs=512 skip="$k" count=1 2>/dev/null | tr -cd "$letter" | wc -c) != 512 ]]; then
            echo "FAIL virtio-blk: sector $k of the disk image does not hold 512 times the letter $letter"
            fail=1
        fi
    done
    if [[ $(head -c "${#magic}" "$img" | tr -d '\0') != "$magic" ]]; then
        echo "FAIL virtio-blk: sector 0 of the disk image no longer starts with the test magic"
        fail=1
    fi
    # the heredoc above finds a line anywhere in the log: the device model
    # must give its DMA frames back after the I/O, at power-off
    if ! sed -n '/blktest: io /,$p' "$out/virtio-blk.log" | grep -qF '[mos] devices: all unbound, 0 DMA frames not returned'; then
        echo "FAIL virtio-blk: no \"devices: all unbound, 0 DMA frames not returned\" after the test's I/O"
        fail=1
    fi
    irqs=$(tr -d '\r' <"$out/virtio-blk.log" | sed -n 's/^blktest: \/dev\/blk0: irq virtio0 \([0-9]* -> [0-9]* for [0-9]* requests\)$/\1/p' | tail -n 1)
    if [[ -n $irqs ]]; then
        echo "virtio-blk: virtio0 irqs $irqs"
    else
        echo "FAIL virtio-blk: no line with the virtio0 interrupt counts and the number of requests"
        fail=1
    fi

    t virtio-blk-masked 0 "mos.irq_off=virtio0 init=/bin/blktest -- masked /dev/blk0:virtio0" "${disk[@]}" <<'EOF'
[mos] irq: virtio0 left masked (mos.irq_off)
blktest: masked: the read was still blocked after
[mos] power off: exit status 0
EOF
    if grep -qF 'blktest: FAIL' "$out/virtio-blk-masked.log"; then
        echo "FAIL virtio-blk-masked: $(tr -d '\r' <"$out/virtio-blk-masked.log" | grep -F 'blktest: FAIL' | head -n 1)"
        fail=1
    else
        echo "virtio-blk-masked: $(tr -d '\r' <"$out/virtio-blk-masked.log" | grep -F 'blktest: masked:' | tail -n 1)"
    fi
fi

[[ $fail == 0 ]] && echo "qemu-test $arch: ok"
exit "$fail"
