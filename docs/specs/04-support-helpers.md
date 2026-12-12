# Spec 04: support helpers

Three small, independent helpers that device drivers and the syscall layer
need. Each lives in core with host tests.

## A. ioctl request numbers

### Source of truth

The Linux user-space ABI: the layout of ioctl request numbers that programs
compiled for Linux pass to the `ioctl` system call. minimal_os already
implements this ABI and matches some request numbers as raw constants. Take
the layout from user-space documentation of the ABI (for example the
`ioctl(2)` manual page and its references), or derive it from request
numbers of known ioctls observed from a user-space program; do not read
kernel source for it.

### Requirements

- IO-1: Provide a way to build a request number from its four parts: the
  data-transfer direction (none, user to kernel, kernel to user, both), the
  size of the argument structure, a type byte that names the subsystem, and a
  command number within it. Building must be usable in constant expressions,
  and must fail at compile time (or, where the language cannot, in a test)
  when the size does not fit its field.
- IO-2: Provide the reverse: split a request number into its four parts.
- IO-3: The field widths and positions are those of the generic layout used
  by both x86_64 and aarch64 Linux; if a future architecture differs, the
  layout becomes a per-architecture constant set.
- IO-4: Existing raw constants in core keep their values. Where a constant
  is an encoded request (not every legacy terminal ioctl is), it may be
  rewritten using the builder, with a test that the value is unchanged.

### Tests

Round trip build-then-split for every direction and boundary sizes; known
request numbers of a few common ioctls, taken from observed user-space
values, reproduced by the builder.

## B. Bit fields and masks

- BF-1: Constant functions that produce a mask of contiguous bits between a
  high and a low bit position (inclusive), for 32- and 64-bit values, failing
  at compile time when the positions are reversed or out of range.
- BF-2: Extract a field from a value given its mask, and insert a field
  value into a value, reporting an error (not truncating silently) when the
  field value does not fit.
- BF-3: A way to declare a value type with named bit fields (position,
  width, and optionally an enumeration of legal values), giving a getter per
  field and a builder-style setter per field, with the raw value available.
  Reading a field whose bits hold an undefined enumeration value returns an
  error, not a panic. A declarative macro written for minimal_os is fine; an
  existing permissively licensed crate (for example `bitflags` for flag sets)
  may be used instead where it covers the need.

### Tests

Masks at the edges (bit 0, the top bit, full width); extract and insert
round trips; overflow rejection; undefined enumeration values.

## C. Typed device registers

- RG-1: A way to describe a device's registers once: for each register, its
  offset in the register window, its width (8, 16, 32 or 64 bits), whether it
  can be read, written or both, and its fields (using B). The description
  produces one type per register.
- RG-2: Reading a register through a register-window handle (spec 01,
  DM-16) returns that register's type; writing takes it. Reading a
  write-only register or writing a read-only one does not compile.
- RG-3: A read-modify-write helper reads, applies a change to the fields,
  and writes back, as two accesses with nothing between them.
- RG-4: A polling helper reads a register until a condition on its fields
  holds or a timeout from the HAL clock expires, returning the last value or
  a timeout error. It never spins without a time limit.
- RG-5: Registers at a computed offset (a base plus a stride times an index,
  for arrays of identical registers) are supported, with the index bounds
  checked against a declared count.
- RG-6: As an alternative to writing this, the permissively licensed
  `tock-registers` crate (Apache-2.0 OR MIT) provides similar register
  descriptions; if used, it must be wired to minimal_os's bounds-checked
  register windows rather than raw pointers, so that core stays free of
  `unsafe`.

### Tests

Against the fake HAL: each access lands at the right offset with the right
width; read-modify-write issues exactly one read and one write; polling
succeeds, and times out using a fake clock; array index bounds.
