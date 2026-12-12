#!/usr/bin/env bash
# Build the kernel and the in-tree test userland for one architecture and
# pack the test initramfs.
#
#   scripts/build.sh ARCH        (x86_64 | aarch64)
#
# Outputs, under target/mos/ARCH/: `kernel` (what QEMU's -kernel takes: the
# ELF on x86_64, a flat Image on aarch64) and `test.cpio`.
set -euo pipefail

arch=$1
case "$arch" in
x86_64) triple=x86_64-unknown-none ;;
aarch64) triple=aarch64-unknown-none-softfloat ;;
*)
    echo "unknown architecture: $arch" >&2
    exit 2
    ;;
esac

cd "$(dirname "$0")/.."
cargo build --release -p mos-kernel -p mos-user --target "$triple"
bin=target/$triple/release
out=target/mos/$arch
mkdir -p "$out"
if [[ $arch == aarch64 ]]; then
    objcopy=$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/llvm-objcopy
    "$objcopy" -O binary "$bin/mos-kernel" "$out/kernel"
else
    cp "$bin/mos-kernel" "$out/kernel"
fi
cargo run --quiet --release -p xtask -- initramfs "$out/test.cpio" \
    "/bin/hello=$bin/hello" "/bin/selftest=$bin/selftest" "/bin/mos-run=$bin/mos-run" \
    "/bin/irqtest=$bin/irqtest" "/bin/blktest=$bin/blktest" /tmp/
