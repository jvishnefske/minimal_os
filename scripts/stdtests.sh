#!/usr/bin/env bash
# Run std's own integration tests (rust-std's apps/stdtests: the
# library/std/tests of its patched tree, as libtest executables) on the
# kernel under QEMU, one test executable per boot.
#
#   scripts/stdtests.sh ARCH TESTS_DIR [SKIP...]
#
# TESTS_DIR holds the executables (`nix build .#stdtests-abort-ARCH` or
# `.#stdtests-unwind-ARCH`, bin/). Each SKIP is passed to every executable
# as `--skip SKIP`; MOS_ONLY="NAME..." runs only those executables. Prints
# one line per executable with libtest's counts and a summary; exits 1 if an
# executable failed, crashed or timed out. An executable without libtest's
# harness (`harness = false`) passes by exiting with status 0.
set -uo pipefail

arch=$1 tests=$2
shift 2
cd "$(dirname "$0")/.." || exit 2
tests=$(realpath "$tests")
out=target/mos/$arch
log=$PWD/$out/stdtests
mkdir -p "$log"
[[ $arch == x86_64 ]] && triple=x86_64-unknown-none || triple=aarch64-unknown-none-softfloat

skips=""
for s in "$@"; do skips+=" --skip $s"; done

pass=0 fail=0 failed=() total_ok=0 total_failed=0
for exe in "$tests"/*; do
    name=$(basename "$exe")
    if [[ -n ${MOS_ONLY:-} && " $MOS_ONLY " != *" $name "* ]]; then continue; fi
    # one binary per initramfs: unoptimized test executables with debug
    # info are tens of MiB each
    cargo run --quiet --release -p xtask -- initramfs "$out/stdtests.cpio" \
        "/bin/mos-run=target/$triple/release/mos-run" "/bin/$name=$exe" \
        '/etc/passwd:=root:x:0:0:root:/root:/bin/sh\n' '/etc/group:=root:x:0:\n' \
        '/etc/hosts:=127.0.0.1 localhost\n::1 localhost\n' /tmp/ /root/ || exit 2
    timeout "${MOS_TIMEOUT:-900}" scripts/qemu.sh "$arch" "$out/kernel" "$out/stdtests.cpio" \
        "PATH=/bin HOME=/root init=/bin/mos-run -- /bin/$name$skips" </dev/null >"$log/$name.log" 2>&1
    status=$?
    # libtest's summary: "test result: ok. 8 passed; 0 failed; ..."
    counts=$(tr -d '\r' <"$log/$name.log" | sed -n 's/^test result: \(ok\|FAILED\)\. \([0-9]*\) passed; \([0-9]*\) failed;.*/\2 \3/p' | tail -n 1)
    if [[ -z $counts ]]; then counts="0 0"; fi
    read -r ok bad <<<"$counts"
    total_ok=$((total_ok + ok)) total_failed=$((total_failed + bad))
    if [[ $status == 0 && $bad == 0 ]] && ! grep -qF 'test result: FAILED' "$log/$name.log"; then
        pass=$((pass + 1))
        printf 'PASS %s: %s passed\n' "$name" "$ok"
    else
        fail=$((fail + 1))
        failed+=("$name")
        printf 'FAIL %s: exit status %s, %s passed, %s failed\n' "$name" "$status" "$ok" "$bad"
        tr -d '\r' <"$log/$name.log" | grep -E '^test .* FAILED$|panicked at|^\[mos\] (fault|killed|unimplemented)' | head -n 10 | sed 's/^/    /'
    fi
done
printf 'stdtests %s: %d executables passed, %d failed%s; %d tests passed, %d failed\n' \
    "$arch" "$pass" "$fail" "${failed:+ (${failed[*]})}" "$total_ok" "$total_failed"
[[ $fail == 0 ]]
