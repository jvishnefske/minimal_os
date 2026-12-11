#!/usr/bin/env bash
# Run the kernel under QEMU with the serial console on stdio.
#
#   scripts/qemu.sh ARCH KERNEL INITRD "CMDLINE" [extra qemu args...]
#
# The exit status is the guest's: init's exit code (or 128 + signal), or 125
# for a kernel panic, 124 if QEMU ended any other way. aarch64 reports it
# through semihosting; for x86_64 see below.
set -euo pipefail

arch=$1 kernel=$2 initrd=$3 cmdline=$4
shift 4
mem=${MOS_MEM:-512M}

case "$arch" in
x86_64)
    # isa-debug-exit ends the run with status 2 * value + 1, which has no
    # room for an 8-bit exit code: an odd status only says "the kernel
    # powered off", and the code is read from its last console line.
    log=$(mktemp)
    trap 'rm -f "$log"' EXIT
    set +e
    qemu-system-x86_64 -M pc -cpu qemu64 -m "$mem" -display none -serial stdio -no-reboot \
        -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
        -kernel "$kernel" -initrd "$initrd" -append "$cmdline" "$@" | tee "$log"
    status=${PIPESTATUS[0]}
    set -e
    if ((status % 2 == 0)); then exit 124; fi
    code=$(sed -n 's/^\[mos\] power off: exit status \([0-9]*\).*/\1/p' "$log" | tail -n 1)
    exit "${code:-125}"
    ;;
aarch64)
    exec qemu-system-aarch64 -M virt,gic-version=2 -cpu cortex-a72 -m "$mem" -display none -serial stdio -no-reboot \
        -semihosting-config enable=on,target=native \
        -kernel "$kernel" -initrd "$initrd" -append "mos.exit=semihosting $cmdline" "$@"
    ;;
*)
    echo "unknown architecture: $arch" >&2
    exit 2
    ;;
esac
