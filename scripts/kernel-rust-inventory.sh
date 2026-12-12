#!/usr/bin/env bash
# Inventory the Rust code in a Linux kernel release.
#
#   scripts/kernel-rust-inventory.sh [--all] [TAG | TREE] [OUTDIR]
#
# With a tag (default v7.3), fetches only the kernel's .rs files, rust/,
# MAINTAINERS and LICENSES/ at that tag from the mainline repository (a
# shallow, blobless, sparse clone of a few MB) into target/linux-TAG, then
# runs `xtask kernel-rust` on it. With a path to an existing kernel tree, uses
# that tree as it is. Writes OUTDIR/inventory.md and OUTDIR/inventory.tsv
# (default docs/kernel-rust/TAG). Only files whose SPDX header offers a
# permissive licence (MIT, Apache-2.0, BSD, ... alone or as an alternative to
# the GPL) are listed; --all lists every file.
#
# LINUX_GIT overrides the repository URL.
set -euo pipefail

all=()
if [[ ${1:-} == --all ]]; then
    all=(--all)
    shift
fi
src=${1:-v7.3}
cd "$(dirname "$0")/.."

if [[ -d $src ]]; then
    tree=$src
    label=$(git -C "$tree" describe --tags --always 2>/dev/null || basename "$tree")
else
    tree=target/linux-$src
    label=$src
    if [[ ! -d $tree/.git ]]; then
        rm -rf "$tree"
        git clone --quiet --depth 1 --branch "$src" --filter=blob:none --no-checkout \
            "${LINUX_GIT:-https://github.com/torvalds/linux}" "$tree"
        git -C "$tree" sparse-checkout set --no-cone '*.rs' '/MAINTAINERS' '/rust/' '/COPYING' '/LICENSES/'
        git -C "$tree" checkout --quiet "$src"
    fi
fi

out=${2:-docs/kernel-rust/$label}
commit=$(git -C "$tree" rev-parse HEAD 2>/dev/null || echo unknown)
cargo run --quiet -p xtask -- kernel-rust "${all[@]}" "$tree" "$out" "$label ($commit)"
