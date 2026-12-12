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

# M1: banner and clean power-off; M3: initramfs, ELF loading, argv
t boot-hello 0 "init=/bin/hello -- one two" <<EOF
[mos] minimal_os
 on $arch
[mos] initramfs: 5 entries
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

# specs 01 to 03: device tree records, virtio-mmio, virtio-blk and the
# block layer; the self-test reads sector 0 and writes sector 1. QEMU
# offers the legacy transport unless told otherwise, and only the modern one
# is supported (spec 02).
if [[ $arch == aarch64 ]]; then
    img=$out/blk.img
    rm -f "$img"
    printf 'minimal_os block test' >"$img"
    truncate -s 1M "$img"
    t virtio-blk 0 "init=/bin/hello mos.blktest=1" \
        -global virtio-mmio.force-legacy=false -drive "file=$img,if=none,format=raw,id=d0" -device virtio-blk-device,drive=d0 <<'EOF'
[mos] virtio-blk: blk0: 2048 sectors, block size 512
[mos] blk0: read ok
[mos] blk0: write, flush and read back ok
[mos] blk1: write, flush and read back ok
[mos] devices: all unbound, 0 DMA frames not returned
hello from user mode
[mos] power off: exit status 0
EOF
    if [[ $(head -c 1024 "$img" | tail -c 512 | tr -d '\245' | wc -c) != 0 ]]; then
        echo "FAIL virtio-blk: sector 1 of the disk image does not hold the test pattern"
        fail=1
    fi
fi

[[ $fail == 0 ]] && echo "qemu-test $arch: ok"
exit "$fail"
