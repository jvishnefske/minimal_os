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
- `apps/`: programs built on rust-std's std, in a workspace of their own:
  `embassy-demo` (embassy on std).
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

### rust-std and embassy on the kernel

These run programs built with [rust-std](https://github.com/jvishnefske/rust-std)
(the real Rust std on `*-unknown-linux-none`, no libc) on the kernel; the
flake builds them with rust-std's pinned nightly:

```bash
just std-harness x86_64      # rust-std's example programs, with its harness's expectations
just stdtests x86_64 abort   # std's own test suite, every test in a child process
just stdtests x86_64 unwind  # the same with panic=unwind, every test on a thread
just embassy-test x86_64     # apps/embassy-demo: embassy's executor, timers and channels
just userland x86_64         # all four
```

`just stdtests` boots once per test executable of std's
`library/std/tests` (25 of them, some 430 tests: threads, sync, time,
processes, pipes, env, fs paths). The tests skipped are listed with the
reason in `scripts/stdtests-skip-*`; rust-std's own harness skips the same.

`apps/embassy-demo` runs embassy's std executor and std time driver
(`embassy-executor`, `embassy-time`, `embassy-sync`, `embassy-futures`, the
releases middleware's firmware uses) as an ordinary static program: one-shot
timers, a ticker, a bounded channel between tasks, a std thread waking the
parked executor, timeouts and `select`, and 16 tasks on one time driver;
`embassy-demo shell` serves a command loop on standard input, which
`just embassy-test` also drives over the serial console.

`just mw-test ARCH MW` boots middleware's multicall `mw` (its init and
shell, built with rust-std) as PID 1 and drives the shell and its applets;
`just mw-test ARCH MW yes` also has that shell start `embassy-demo`, run its
checks, and feed its command loop through a pipe and a redirect.

GitHub Actions runs all of the above but `mw-test` on every push and pull
request (`.github/workflows/ci.yml`); `just gate` is the in-tree part of it
for a developer machine.

## License

MIT (as declared in `Cargo.toml`).
