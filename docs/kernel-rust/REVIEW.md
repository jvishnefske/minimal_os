# Permissively licensed Rust in the Linux kernel, and what minimal_os could take

A review of the Rust files in Linux **v7.3** (commit `c03c1a14507d`, the
newest mainline release on 2026-12-12; v7.4 is at rc6) whose SPDX header
offers a licence minimal_os (MIT) can take. GPL-only files are left out of
the list, the data and the recommendations. The data is in
[`v7.3/inventory.md`](v7.3/inventory.md) (per group, then every file) and
[`v7.3/inventory.tsv`](v7.3/inventory.tsv) (per file). Regenerate it, or run
it on another tag, with:

```sh
just kernel-rust v7.4                              # or: scripts/kernel-rust-inventory.sh v7.4
just kernel-rust ~/linux                           # an existing checkout, as it is
scripts/kernel-rust-inventory.sh --all v7.3 /tmp/x # every file, GPL included
```

The recommendations below are mine; the choice is yours.

## The short version

- Of 496 Rust files, **146** offer a permissive licence: **123** are
  permissive only and **23** are dual-licensed (the GPL or a permissive
  licence). The other 350 are GPL-2.0 only (277) or have no SPDX header
  (73, all of them benchmark files of the vendored zerocopy crate).
- 118 of the 123 permissive files are **third-party crates the kernel
  vendors** (`zerocopy`, `pin-init`, `syn`, `quote`, `proc-macro2`). All are
  on crates.io under the same licences, so take them from there.
- The kernel's own permissive code is small: a **QR code encoder** (MIT), the
  **Tyr** Arm Mali GPU driver and the **DRM** abstractions it uses (dual),
  and four tiny files copied from or modelled on the Rust standard library.
- **What I suggest taking:** `zerocopy` as a dependency, then the QR encoder.
  Nothing else in the permissive set fits minimal_os today.
- The subsystems minimal_os needs next (a driver model, virtio, a block
  layer) exist in the kernel only as GPL code, so they are being specified in
  plain English for a clean-room implementation, in a separate pull request.

## What "fit" means for minimal_os

From the `rust-kernel` branch (PR #4):

- **`mos-core` is `#![forbid(unsafe_code)]`** and runs under `cargo test` on
  the host. All of the kernel's `unsafe` (about 50 uses) lives in the
  `kernel` crate, behind the `Hal`/`PhysMem` traits.
- **It is a uniprocessor kernel** with a Linux syscall ABI facing user space.
  It has no in-kernel driver API, no loadable modules, no SMP locking.
- **Devices today:** the UART console, the timer and the RTC, on QEMU x86_64
  (PVH) and aarch64 `virt`. No PCI, virtio, block, network or display device.
- **It parses binary formats by hand:** 155 `from_le_bytes`/`to_le_bytes`
  calls across the ELF, cpio, FDT, PVH and ABI code.

## Permissive only (123 files)

| group | files | code lines | unsafe | licence | verdict |
|---|---:|---:|---:|---|---|
| `rust/zerocopy` + `rust/zerocopy-derive` | 28 | 16,123 | 497 | BSD-2-Clause OR Apache-2.0 OR MIT | **Take, from crates.io.** Safe conversion between bytes and `#[repr(C)]` structs. It would replace most of core's hand-written byte parsing while core stays `forbid(unsafe_code)`; the `unsafe` stays inside the crate. Core has no dependencies today, so adding one is a policy choice. |
| `drivers/gpu/drm/drm_panic_qr.rs` | 1 | 787 | 5 | MIT | **Take.** A QR code encoder built for panic handlers: it never allocates and works in caller-supplied buffers. All 5 `unsafe` are in its two C entry points, which minimal_os would drop, so the rest can live in core, host-tested. Use it to print the panic log as a QR code on the serial console (Unicode half blocks), or on a framebuffer later. Keep its MIT notice and credits. |
| `rust/pin-init` | 15 | 2,479 | 166 | Apache-2.0 OR MIT | Later, from crates.io (`pin-init`). In-place initialisation of pinned objects. Needed only for self-referential kernel objects (intrusive lists, locks initialised in place); core uses owned `alloc` collections today. |
| `rust/syn`, `rust/quote`, `rust/proc-macro2` | 75 | 47,016 | 73 | Apache-2.0 OR MIT | Only if minimal_os writes its own proc macros; then take them from crates.io. They run on the build host, not in the kernel. |
| `rust/kernel/std_vendor.rs`, `rust/kernel/sync/arc/std_vendor.rs` | 2 | 37 | 1 | Apache-2.0 OR MIT | Skip. A `dbg!` macro that prints through the kernel log, and a small piece of `Arc` support, both adapted from the Rust standard library. minimal_os can write its own `dbg!` over its console in a few lines. |
| `rust/kernel/types/for_lt.rs`, `rust/macros/for_lt.rs` | 2 | 207 | 3 | Apache-2.0 OR MIT | Skip for now. A trait and macro for naming types that are generic over a lifetime. Useful only if minimal_os builds APIs that hand out borrowed views with higher-ranked lifetimes. |

## Dual-licensed: the GPL or a permissive licence (23 files)

minimal_os would take these under the permissive choice.

| group | files | code lines | unsafe | licence | verdict |
|---|---:|---:|---:|---|---|
| `drivers/gpu/drm/tyr` | 12 | 3,558 | 6 | GPL-2.0 or MIT | Skip until minimal_os supports an Arm Mali GPU (for example on an RK3588 board). Little `unsafe`, but it is written against the kernel's GPL driver, DRM, IOMMU, clock and register APIs, so taking it means rewriting it against minimal_os's own. Its register map (`regs.rs`, 1,094 lines) and firmware image parser (`fw/parser.rs`, 418 lines, which needs little beyond bit and size helpers) are the parts most worth keeping in mind. |
| `rust/kernel/drm` (device, driver, file, GEM, GPU VM, ioctl) | 10 | 1,548 | 193 | GPL-2.0 OR MIT | Skip. Safe wrappers over the C DRM core (150 `bindings::` calls); they carry nothing over without that C code. |
| `drivers/android/binder/netlink.rs` | 1 | 79 | 0 | (GPL-2.0 WITH Linux-syscall-note) OR BSD-3-Clause | Skip. Binder's generated netlink interface definitions; only relevant if minimal_os implements binder. |

## Suggested order

1. **zerocopy in `mos-core`**, from crates.io. It removes most of the 155
   manual byte conversions in `elf.rs`, `cpio.rs`, `fdt.rs`, `pvh.rs` and
   `abi.rs`, and makes struct layouts checkable at compile time.
2. **The panic QR encoder.** 787 lines, MIT, no allocation, no `unsafe` once
   the C entry points are gone. A small, testable change that makes panics on
   a headless board readable from a phone.
3. **pin-init**, only when minimal_os needs pinned, in-place kernel objects
   (likely with SMP or intrusive data structures).
4. Everything else in the permissive set waits on hardware support minimal_os
   doesn't have (Mali, DRM, binder).

## How the inventory works, and its limits

`scripts/kernel-rust-inventory.sh TAG` does a shallow, blobless, sparse clone
of the tag (only `*.rs`, `rust/`, `MAINTAINERS`, `LICENSES/`; about 6 seconds
here) and runs `cargo run -p xtask -- kernel-rust`, which:

- reads each file's SPDX header and splits it into its `OR` alternatives. A
  file is *permissive* when every alternative is a permissive licence (MIT,
  Apache-2.0, BSD-2-Clause, BSD-3-Clause, ISC, Zlib, 0BSD), *dual* when some
  are, and is left out of the default list otherwise. An alternative with
  `AND` or `WITH` never counts as permissive. Files with no SPDX header are
  left out. This is a screen, not legal advice: check the licence of anything
  before you copy it;
- groups `rust/kernel/X.rs` and `rust/kernel/X/` as one module, each vendored
  crate as one group, and other files by directory, folding a directory into
  its parent when it is a Rust submodule (`dir.rs` beside it, or `mod.rs`
  inside);
- blanks comments and string literals before counting, so doc-test examples
  do not count as code or as dependencies;
- counts `unsafe`, `bindings::` paths and the `kernel::` (and, inside
  `rust/kernel`, `crate::`) items each file imports, one level into `use`
  trees;
- picks the most specific `MAINTAINERS` entry by `get_maintainer.pl` pattern
  rules (`N:` regexes are ignored).

It is a text scan, not a parser: a macro that generates `unsafe` or a path
built by a macro is not seen. The unit tests (`cargo test -p xtask`) cover
the scanner, the licence classes, grouping, MAINTAINERS matching and a small
tree on disk, in both the permissive and `--all` modes.
