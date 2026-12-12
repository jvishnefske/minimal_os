# Clean-room specifications

These documents specify new minimal_os subsystems in plain English, so they
can be implemented without reading any Linux kernel source.

## The clean-room process

- **The spec author** has read Linux kernel source while surveying it. The
  specs describe behaviour, invariants, state machines and interfaces in the
  author's own words. They contain no identifiers, type or function names,
  comments, code, file layout or module structure taken from Linux.
- **The implementer** works from these specs, the public standards they cite,
  and minimal_os's own code. The implementer must not read Linux kernel
  source (C or Rust), Linux's in-tree documentation, or the kernel inventory
  and review in `docs/kernel-rust/` (a separate pull request), and must not
  copy from other GPL-licensed operating systems. If a spec seems to need
  something only an existing implementation would show, the implementer asks
  for the spec to be amended rather than looking it up.
- **Where a public standard exists, it is the source of truth**, not these
  specs and not any implementation. These specs say which parts of the
  standard to implement and how they fit minimal_os; register offsets, bit
  numbers, field layouts and magic values are taken from the standard itself.
- **Licence:** these specs and the code written from them are MIT, like the
  rest of minimal_os.

## The specifications

| file | subsystem | depends on |
|---|---|---|
| [`01-driver-model.md`](01-driver-model.md) | buses, devices, drivers, binding, device resources | nothing new |
| [`02-virtio-mmio.md`](02-virtio-mmio.md) | the virtio MMIO transport and split virtqueues | 01 |
| [`03-block-layer.md`](03-block-layer.md) | block devices, requests, test devices, a virtio block driver | 01, 02 |
| [`04-support-helpers.md`](04-support-helpers.md) | ioctl request numbers, bit fields, typed device registers | nothing new |

Implement them in that order. 04 can be done at any time, and 01 needs the
register helpers from 04 only once a real device driver exists.

## Not specified here, because no clean room is needed

- **Safe byte-to-struct conversion:** use the `zerocopy` crate from crates.io
  (BSD-2-Clause OR Apache-2.0 OR MIT). It is an ordinary permissively licensed
  dependency; take it from crates.io, not from any copy inside another
  project. Adding it gives `mos-core` its first dependency, which is a choice
  for the project owner.
- **A QR code encoder for panic output:** an MIT-licensed encoder exists and
  may be reused with its copyright notice kept. It sits inside the Linux
  tree, so someone other than the clean-room implementer should bring it
  over, as its own change. Alternatively, write one from the public QR code
  standard (ISO/IEC 18004). Either way it needs no spec here.

## Conventions

- "Must", "must not", "should" and "may" carry their usual requirement
  meanings. Each requirement has an identifier (such as DM-3) so tests and
  reviews can refer to it.
- "Core" means the `mos-core` crate: host-testable, `#![forbid(unsafe_code)]`.
  "The kernel crate" means the bare-metal binary that implements the HAL.
  These specs keep every new piece of logic in core and push only the
  smallest privileged operations into the HAL, so that the logic is tested
  on the host with fake hardware.
- Names in these specs that refer to minimal_os's own code (`Hal`,
  `PhysMem`, the frame allocator, the FDT walker) are minimal_os's, not
  Linux's. New names are left to the implementer.
