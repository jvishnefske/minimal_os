# minimal_os

A small kernel in Rust for x86_64 and aarch64 that runs static Linux
executables (the Linux syscall ABI) under QEMU. Everything that does not need
a privileged instruction lives in a portable crate that is tested on the host.

## Quick start

Everything runs in the flake's dev shell (Rust 1.95.0, QEMU, just, shellcheck,
all pinned):

```bash
nix develop
just run x86_64          # boot, run the in-tree selftest, power off
just run aarch64
just --list              # every recipe
```

`just run ARCH "init=/bin/hello -- one two"` boots another program from the
test initramfs; the serial console is the terminal.

## Layout

- `core/` (`mos-core`): the portable kernel, in safe Rust: memory management,
  tmpfs with `/proc` and `/dev`, pipes, loopback sockets, the tty, tasks,
  signals, futexes, the scheduler, the interrupt registry and irq domains,
  the Linux syscall layer for both architectures, and the driver model with
  virtio-mmio and the block layer (`docs/specs/`). Host unit tests run it on
  a fake machine.
- `kernel/` (`mos-kernel`): the machine layer and the only `unsafe`: boot
  code, trap entry and exit, the UART, the interrupt controller, clocks.
  x86_64 boots through PVH on QEMU's `pc` machine (8259, 8254, 16550, all
  at their fixed PC addresses); aarch64 boots as an arm64 Image on QEMU's
  `virt` machine and finds its devices in the device tree (GICv2, generic
  timer, PL011, virtio-mmio slots).
- `user/` (`mos-user`): the test userland on raw syscalls: `hello`,
  `selftest`, `mos-run` (a test init), `irqtest` and `blktest`.
- `xtask/`: packs the test initramfs.
- `scripts/`: build, QEMU and test drivers behind the `just` recipes.

`design.md` has the execution model, the interrupt architecture (the
registry, the irq domain, what a handler may do, how a driver requests an
interrupt), its requirements with the tests that cover them, and the
limitations.

## Interrupts

The kernel runs with interrupts masked. One is taken only while a thread is in
user mode or while the machine idles, so handlers never nest and never
interrupt kernel code. There is one registry of handlers. Whoever wants an
interrupt requests it: the machine's irq domain turns the firmware's
description into a controller line and trigger mode (a device-tree specifier
through the GIC's binding on aarch64, the legacy ISA line on x86_64), the mode
is programmed at the controller, and the handler is registered under a name.
The timer tick and the console UART are the first two registrants; drivers
request theirs when they bind. A handler quiets its device and says whether to
wake waiting tasks; the work is done by the task. Nothing polls a device:
console input arrives through the UART's receive interrupt, and a read or
write on a block device (`/dev/blkN`) parks its thread until the disk's
interrupt.

`cat /proc/interrupts` shows the registrations: line, count, trigger mode,
name. Spurious interrupts are counted and not acknowledged; a line without a
handler, and a level-triggered line its handler never claims, are masked and
logged.

## Testing

```bash
just gate                # everything below, in order
just check               # rustfmt, clippy -D warnings (host and both targets), shellcheck
just test                # host unit tests of mos-core and xtask
just coverage            # line coverage of the host tests, with a floor
just qemu-test x86_64    # boot tests under QEMU (TCG)
just qemu-test aarch64
```

`just qemu-test ARCH` boots the kernel several times: the in-tree programs
from the initramfs, block I/O on a RAM disk and, on aarch64, on a virtio disk
with and without its interrupt (`scripts/qemu-test.sh`), then the console
receive interrupt with input fed from the host (`scripts/qemu-irq-test.sh`).

GitHub Actions runs Format, Lint, Tests and Coverage on every push and pull
request. It does not run the QEMU boots for now: the repository is private
and the account has no Actions budget. Until that changes, `just gate` on a
developer machine is the gate, and a branch is merged only after both
`qemu-test` runs passed locally. The boot jobs are kept in
`.github/workflows/qemu.yml` and can be started by hand
(`gh workflow run qemu.yml --ref BRANCH`).

Two more harnesses need programs from outside the repository:
`just std-harness ARCH` runs the example programs of `rust-std`, and
`just mw-test ARCH MW` boots a multicall userland as PID 1.

## License

MIT (as declared in `Cargo.toml`).
