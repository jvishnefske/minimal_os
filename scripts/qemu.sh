#!/usr/bin/env bash
# Run the kernel under QEMU with the serial console on stdio.
#
#   scripts/qemu.sh ARCH KERNEL INITRD "CMDLINE" [extra qemu args...]
#
# The exit status is the guest's: init's exit code (or 128 + signal), or 125
# for a kernel panic. x86_64 reports it through the isa-debug-exit device
# (QEMU exits with 2 * code + 1, decoded here), aarch64 through semihosting.
set -euo pipefail

arch=$1 kernel=$2 initrd=$3 cmdline=$4
shift 4
mem=${MOS_MEM:-512M}

case "$arch" in
x86_64)
    set +e
    qemu-system-x86_64 -M pc -cpu qemu64 -m "$mem" -display none -serial stdio -no-reboot \
        -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
        -kernel "$kernel" -initrd "$initrd" -append "$cmdline" "$@"
    status=$?
    set -e
    # isa-debug-exit: status = 2 * code + 1; anything even is QEMU's own
    if ((status % 2 == 1)); then exit $((status / 2)); fi
    exit 124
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
