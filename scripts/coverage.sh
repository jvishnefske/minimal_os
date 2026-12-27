#!/usr/bin/env bash
# Line coverage of the host-testable crates (mos-core, xtask), measured with
# the llvm-tools that ship with the pinned toolchain.
#
#   scripts/coverage.sh [FLOOR]
#
# Prints the per-file report and writes it as lcov to target/coverage/lcov.info
# (SonarCloud reads that); with FLOOR (a percentage) exits 1 when total line
# coverage is below it. Test code itself (tests.rs, tests/, testutil.rs) is not
# counted.
set -euo pipefail

floor=${1:-}
cd "$(dirname "$0")/.."
tools=$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin
dir=target/coverage
rm -rf "$dir/profraw"
mkdir -p "$dir/profraw"

export CARGO_TARGET_DIR=$dir CARGO_INCREMENTAL=0
export RUSTFLAGS="-C instrument-coverage"
export LLVM_PROFILE_FILE="$PWD/$dir/profraw/%p-%m.profraw"

cargo test -p mos-core -p xtask --quiet
objects=()
while IFS= read -r exe; do objects+=(--object "$exe"); done < <(
    cargo test -p mos-core -p xtask --no-run --message-format=json 2>/dev/null |
        sed -n 's/.*"executable":"\([^"]*\)".*/\1/p'
)
"$tools/llvm-profdata" merge -sparse "$dir"/profraw/*.profraw -o "$dir/merged.profdata"
ignore='(/\.cargo/|/rustc/|/tests\.rs$|/tests/|/testutil\.rs$)'
"$tools/llvm-cov" report --instr-profile="$dir/merged.profdata" "${objects[@]}" \
    --ignore-filename-regex="$ignore" | tee "$dir/report.txt"
"$tools/llvm-cov" export --format=lcov --instr-profile="$dir/merged.profdata" "${objects[@]}" \
    --ignore-filename-regex="$ignore" > "$dir/lcov.info"

total=$(awk '$1 == "TOTAL" { gsub("%", "", $10); print $10 }' "$dir/report.txt")
echo "line coverage: $total%"
if [[ -n $floor ]]; then
    awk -v t="$total" -v f="$floor" 'BEGIN { exit !(t + 0 >= f + 0) }' || {
        echo "line coverage $total% is below the floor of $floor%" >&2
        exit 1
    }
fi
