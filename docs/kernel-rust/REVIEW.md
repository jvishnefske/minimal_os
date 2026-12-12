# Which Linux kernel Rust code is worth porting to minimal_os

A review of every Rust file in Linux **v7.3** (commit `c03c1a14507d`, the
newest mainline release on 2026-12-12; v7.4 is at rc6), against the
`rust-kernel` branch of minimal_os. The data is in
[`v7.3/inventory.md`](v7.3/inventory.md) (per group) and
[`v7.3/inventory.tsv`](v7.3/inventory.tsv) (per file). Regenerate it, or run
it on another tag, with:

```sh
just kernel-rust v7.4      # or: scripts/kernel-rust-inventory.sh v7.4
just kernel-rust ~/linux   # an existing checkout, as it is
```

The recommendations below are mine; the choice is yours.

## The short version

1. **Almost nothing in the kernel's Rust can be ported as code.** The
   `kernel` crate (28k code lines in 84 modules) is a layer of safe wrappers
   over the C kernel: 2,022 `bindings::` calls into C, 2,652 `unsafe`
   keywords, and 67 C helper files under `rust/helpers/`. Taking a module
   means writing the C it wraps. What carries over is the *API design*.
2. **Licensing decides the rest.** minimal_os is MIT (workspace
   `Cargo.toml`). 277 of the 496 files are GPL-2.0 only. Copying any of them
   into minimal_os would make the combined kernel GPL-2.0. That is your call,
   and nothing in this branch copies kernel code. The files that offer a
   permissive licence are listed below.
3. **What I suggest porting, in order:** `zerocopy` (as a crates.io
   dependency), the MIT QR encoder from `drm_panic_qr.rs`, then a few
   pure-Rust ideas reimplemented from scratch (ioctl numbers, bit fields,
   a `register!`-style MMIO macro) when the first real device driver comes.
   The driver model, block layer and binder come later, if at all. GPU,
   power management and Linux infrastructure modules are not worth it.

## What "fit" means for minimal_os

From the `rust-kernel` branch (PR #4):

- **`mos-core` is `#![forbid(unsafe_code)]`** and runs under `cargo test` on
  the host. All of the kernel's `unsafe` (about 50 uses) lives in the `kernel` crate, behind the
  `Hal`/`PhysMem` traits. Code that needs `unsafe` throughout, as the Linux
  wrappers do, works against this design.
- **It is a uniprocessor kernel** with a Linux syscall ABI facing user space.
  It has no in-kernel driver API, no loadable modules, no SMP locking.
- **Devices today:** the UART console, the timer and the RTC, on QEMU x86_64
  (PVH) and aarch64 `virt`. No PCI, virtio, block or network device yet.
  tmpfs, pipes, a tty and loopback sockets are done in core.
- **It parses binary formats by hand:** 155 `from_le_bytes`/`to_le_bytes`
  calls across the ELF, cpio, FDT, PVH and ABI code.

## Licences in the tree

| SPDX | files | MIT-compatible option |
|---|---:|---|
| GPL-2.0, GPL-2.0-only | 277 | no |
| Apache-2.0 OR MIT | 94 | yes (vendored crates, a few tiny std copies) |
| (BSD-2-Clause OR Apache-2.0) OR MIT | 28 | yes (zerocopy) |
| GPL-2.0 OR MIT | 22 | yes (`rust/kernel/drm`, the `tyr` driver) |
| MIT | 1 | yes (`drm_panic_qr.rs`) |
| (GPL-2.0 WITH Linux-syscall-note) OR BSD-3-Clause | 1 | yes (binder netlink uapi) |
| none | 73 | all are zerocopy benchmark files without a header; the crate itself is BSD-2-Clause OR Apache-2.0 OR MIT |

The vendored crates (`syn`, `quote`, `proc-macro2`, `pin-init`, `zerocopy`)
are published on crates.io under the same permissive licences, so take them
from there rather than from the kernel tree.

## Group by group

*Port* = take the code (licence permitting). *Borrow* = reimplement the idea
in minimal_os style; do not copy. *Later* = needs something minimal_os does
not have yet. *Skip* = not worth it.

| group | code lines | C calls | verdict | why |
|---|---:|---:|---|---|
| `rust/zerocopy` (vendored) | 14,263 | 0 | **Port** (crate) | Safe casts between bytes and `#[repr(C)]` structs. Replaces the hand-written byte parsing in core while core stays `forbid(unsafe_code)`; the `unsafe` stays inside a widely reviewed crate. |
| `drivers/gpu/drm/drm_panic_qr.rs` | 787 | 0 | **Port** (MIT) | Self-contained QR encoder that never allocates, written for panic handlers. Only its two `extern "C"` entry points are `unsafe`; drop them and it fits in core, host-tested. Print the panic log as a QR code on the serial console (Unicode half blocks) or a framebuffer later. |
| `rust/kernel/ioctl` | 46 | 0 | Borrow | `_IOC`/`_IOR`/`_IOW` number encoding. Core matches ioctl numbers as raw constants; a small typed encoder helps as more ioctls arrive. GPL, so rewrite (it is 40 lines of arithmetic). |
| `rust/kernel/bits`, `bitfield`, `num`, `impl_flags` | 1,452 | 0 | Borrow | Pure Rust: `genmask`, bounded integers, bit-field structs, flag sets. Useful for page-table and register code. GPL; rewrite, or use a permissive crate (e.g. `bitflags`). |
| `rust/kernel/io` (`register!`, `poll`) | 1,562 | 22 | Borrow, when the first MMIO driver comes | The `register!` macro (pure Rust) gives typed register fields with checked access. The `Io` backends wrap C `readl`/`writel`. `tock-registers` (Apache-2.0 OR MIT) covers the same ground under a licence minimal_os can take. |
| `rust/kernel/device`, `driver`, `device_id`, `devres`, `revocable`, `platform`, `of` | 1,526 | 86 | Borrow, Later | The typestate device contexts, `Revocable` and `Devres` (resources that become unreachable when the device goes away) are the best design ideas in the tree. Use them as the model when minimal_os grows a bus (virtio-mmio on QEMU `virt` is the natural first). The code is wrappers over the C driver core. |
| `rust/kernel/error` | 299 | 8 | Skip | Maps C error codes; core already has `errno.rs`. |
| `rust/kernel/str`, `fmt`, `print` | 986 | 15 | Skip | `CStr`/`BStr` and `pr_*` macros over `printk`. `core::ffi::CStr` and core's console cover it. |
| `rust/kernel/types`, `ptr`, `transmute`, `build_assert`, `prelude` | 697 | 0 | Skip | `Opaque`, `ARef`, `ForeignOwnable` exist to hold C objects safely; core owns its data in plain Rust. `transmute` is what zerocopy does better. |
| `rust/pin-init` (vendored) | 2,479 | 0 | Later (crate) | In-place initialisation of pinned objects. Needed only for self-referential kernel objects (intrusive lists, in-place locks). Core uses owned `alloc` collections today. |
| `rust/kernel/sync` | 2,426 | 83 | Later | `Arc`, locks, `CondVar`, atomics over C spinlocks and mutexes. Revisit for SMP; `Arc`/`ArcBorrow` is the part worth studying. |
| `rust/kernel/list`, `rbtree`, `xarray`, `maple_tree`, `id_pool`, `bitmap` | 2,270 | 85 | Skip | Intrusive or C-backed containers. `alloc`'s `BTreeMap`/`Vec` serve core; `list` (0 C calls, 126 `unsafe`) is only worth it with pin-init. |
| `rust/kernel/alloc`, `page`, `mm`, `uaccess`, `iov`, `scatterlist`, `dma` | 3,229 | 140 | Skip | Wrap Linux's allocators, `struct page`, VMAs and `copy_from_user`. Core has its own frame allocator, slab, address spaces and user-copy paths. `dma` becomes relevant with virtio. |
| `rust/kernel/task`, `cred`, `pid_namespace`, `fs`, `seq_file`, `security` | 506 | 88 | Skip | Views of C `task_struct`, `file`, LSM hooks. Core implements these itself. |
| `rust/kernel/time`, `workqueue`, `irq`, `interrupt`, `cpu`, `cpumask`, `processor` | 1,796 | 176 | Skip | hrtimers, workqueues and IRQ registration over C. The `time` types (`Instant`, `Delta`) are a nice API to imitate. |
| `rust/kernel/block` + `drivers/block/rnull` | 711 | 55 | Later | blk-mq bindings plus a null block driver. When core gets a block layer, `rnull` is a good shape for an in-kernel test device; then virtio-blk. |
| `rust/kernel/net` + `drivers/net/phy` (ax88796b, qt2025) | 969 | 84 | Skip | PHY drivers need MDIO and a real NIC. For networking, virtio-net plus a permissive stack (`smoltcp`, 0BSD) fits better than Linux's `sk_buff` wrappers. |
| `rust/kernel/pci`, `usb`, `i2c`, `serdev`, `auxiliary`, `faux`, `soc`, `acpi`, `iommu` | 2,544 | 581 | Later / Skip | Bus wrappers. PCI matters for x86_64 virtio-pci one day; the rest are SoC or desktop buses. |
| `rust/kernel/clk`, `regulator`, `opp`, `cpufreq`, `pwm` + `drivers/cpufreq`, `drivers/pwm` | 2,360 | 188 | Skip | SoC power and clock management for real boards. |
| `rust/kernel/drm`, `gpu` + `drivers/gpu/drm/{nova,tyr}`, `drivers/gpu/nova-core` | 15,284 | 339 | Skip | GPU drivers (NVIDIA GSP firmware, Arm Mali). `tyr` and `rust/kernel/drm` are GPL-2.0 OR MIT, so the licence is not the obstacle; the missing DRM, firmware, IOMMU and PCI stacks are. |
| `drivers/android/binder` | 7,479 | 70 | Later, if Android user space is a goal | The largest real Rust driver. Tied to Linux `task`, `file`, `mm` and LSM internals. A minimal_os binder would be a new implementation of the same uapi. |
| `rust/kernel/firmware`, `configfs`, `debugfs`, `kunit`, `tracepoint`, `jump_label`, `module`, `module_param`, `miscdevice`, `fwctl`, `bug`, `init`, `interop`, `lib`, `safety`, `sizes`, `std_vendor` | 3,284 | 214 | Skip | Linux infrastructure: modules, debug filesystems, tracing, KUnit. minimal_os has no modules, and its tests run on the host. |
| `rust/macros`, `syn`, `quote`, `proc-macro2` | 48,234 | 9 | Skip | Build-host proc-macro machinery for `module!` and friends. Take `syn`/`quote` from crates.io if minimal_os ever writes proc macros. |
| `samples/rust`, `scripts`, `tools`, `lib`, `mm/kasan` | 2,030 | 1 | Skip | Examples, build tools, benchmarks. The samples are good reading for the driver model. |

## Suggested order

1. **zerocopy in `mos-core`.** It removes the bulk of the 155 manual byte
   conversions in `elf.rs`, `cpio.rs`, `fdt.rs`, `pvh.rs` and `abi.rs`, and
   makes struct layouts checkable at compile time. Two things to decide:
   core has no dependencies today, and zerocopy brings its own `unsafe`
   (inside the crate, not in core). Take it from crates.io, not the kernel's
   vendored copy.
2. **The panic QR encoder.** 787 lines, MIT, no allocation, no `unsafe` once
   the C entry points are gone. A small, testable win that makes panics on a
   headless board readable from a phone. Keep the MIT notice and the credits
   in its header.
3. **Small pure-Rust helpers, rewritten:** ioctl number encoding, `genmask`
   and bit-field types. Write them in core with tests; do not copy GPL code.
4. **A first bus and driver model**, modelled on the kernel's typestate
   device contexts, `Revocable` and `Devres`, with `tock-registers` or a
   `register!`-style macro for MMIO. virtio-mmio on aarch64 `virt` is the
   simplest start, and it unlocks block and network.
5. **Block layer and a null/virtio block device**, using `rnull` as the
   shape. Networking over virtio-net with a permissive TCP/IP stack.
6. **Revisit** `pin-init`, `sync` and `list` if minimal_os goes SMP or needs
   intrusive, in-place objects; binder only if Android user space is a goal.

## How the inventory works, and its limits

`scripts/kernel-rust-inventory.sh TAG` does a shallow, blobless, sparse clone
of the tag (only `*.rs`, `rust/`, `MAINTAINERS`, `LICENSES/`; about 6 seconds
here) and runs `cargo run -p xtask -- kernel-rust`, which:

- groups `rust/kernel/X.rs` and `rust/kernel/X/` as one module, each vendored
  crate as one group, and other files by directory, folding a directory into
  its parent when it is a Rust submodule (`dir.rs` beside it, or `mod.rs`
  inside);
- blanks comments and string literals before counting, so doc-test examples
  do not count as code or as dependencies;
- counts `unsafe`, `bindings::` paths and the `kernel::` (and, inside
  `rust/kernel`, `crate::`) items each file imports, one level into `use`
  trees. Root-level macros such as `pr_err` show up next to modules;
- picks the most specific `MAINTAINERS` entry by `get_maintainer.pl` pattern
  rules (`N:` regexes are ignored);
- screens SPDX expressions for a permissive alternative. This is a screen,
  not legal advice.

It is a text scan, not a parser: a macro that generates `unsafe` or a path
built by a macro is not seen. The unit tests (`cargo test -p xtask`) cover
the scanner, grouping, MAINTAINERS matching, the licence screen and a small
tree on disk.
