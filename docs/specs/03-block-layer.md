# Spec 03: block layer

## Purpose

Give minimal_os a uniform way to read and write fixed-size blocks on storage
devices, so that a future on-disk filesystem, swap, or a disk-backed root can
be written once against one interface. The first devices are two in-memory
test devices and a virtio block driver (on spec 02).

## Sources of truth

- **OASIS VIRTIO 1.2**, the block device chapter: device type, feature bits,
  configuration layout, request format, request types and status values.
  Everything about the virtio block wire format comes from there.
- This spec for everything else. No other operating system's block layer is
  a source.

## Scope

In scope: the block device interface, request validation, a bounded request
queue with completion, a null device, a RAM disk, a virtio block driver, a
registry of block devices, completion by interrupt, and device files
through which a task reads and writes a device and waits for its request.

Not in scope for the first version: partition tables, a buffer or page
cache, I/O scheduling or request merging, discard and write-zeroes, and
multiple queues per device. The interfaces must allow each of them later.

## Units and geometry

- BL-1: The addressing unit is the **sector**, 512 bytes, as in the virtio
  standard. Offsets and lengths in requests are in sectors.
- BL-2: Each device reports: its capacity in sectors; its logical block size
  in bytes (a power of two, at least 512, at most 4096 in the first version);
  whether it is read-only; and whether it has a volatile write cache (writes
  may not be durable until a flush).
- BL-3: A request's start and length must both be multiples of the logical
  block size (expressed in sectors), the length must be non-zero for reads
  and writes, and the range must lie entirely within the capacity, checked
  without integer overflow.

## Requests

- BL-4: A request has an operation (read, write or flush), a start sector, a
  length, data buffers, and a token chosen by the submitter. For read and
  write, the buffers are a list of segments, each a whole number of logical
  blocks, whose lengths add up to the request length. Flush carries no range
  and no buffers.
- BL-5: Validation (BL-3, buffer sizes, writes to a read-only device) happens
  at submission, before the device sees anything. A rejected request returns
  its buffers to the caller with an error; it is never queued.
- BL-6: Each request ends in exactly one completion, carrying the token, the
  buffers (for a read, now filled), and a status: success; I/O error;
  unsupported operation; out of range; read-only; device gone. Completion
  hands the buffers back by ownership, as in spec 02 (VM-16).
- BL-7: Requests may complete in any order. A caller that needs ordering
  waits for one completion before submitting the next.
- BL-8: **Flush semantics.** When a flush completes successfully, every write
  that had completed successfully before the flush was submitted is durable.
  Writes submitted after the flush, or still in flight when it was
  submitted, are not covered. On a device without a volatile write cache,
  flush completes successfully at once without reaching the device.
- BL-9: A write that completes with an error leaves the contents of its range
  unspecified; a read that completes with an error leaves the buffer contents
  unspecified.

## Queue and back-pressure

- BL-10: Each device has a bounded number of requests in flight, set by the
  driver (for virtio, derived from the queue size and the descriptors each
  request needs). Submitting beyond it returns a "busy" result that gives the
  request back unchanged; it is not an error and does not block.
- BL-11: The device offers a collect operation that returns the completions
  that are ready, without waiting. A device that completes by interrupt
  returns none until its interrupt handler has seen one (spec 02, VM-17):
  no completion is found by looking at such a device.
- BL-12: Nothing in the block layer waits. A caller that wants to wait is a
  task: it submits, is suspended, and collects when it is woken (BL-22).
  The caller sets the time limit; when a request runs past it, the block
  layer's give-up operation stops the device so it no longer touches any
  buffer, completes everything in flight with an I/O error, buffers
  returned, and the device takes no further requests.

## Registry

- BL-13: Drivers register each block device they create with a registry when
  bound and unregister it when unbinding begins, before the driver releases
  resources (spec 01, DM-21). Registration assigns a stable index and a name
  made of a fixed prefix and that index (for example "blk0"); names are
  never reused while the kernel runs.
- BL-14: A caller holding a reference to a registered device whose driver
  has unbound gets "device gone" from every operation (spec 01, DM-20), and
  any of its requests still in flight complete with "device gone".

## Test devices

- BL-15: **Null device.** Capacity and logical block size are chosen at
  creation. Reads return zeros, writes are accepted and discarded, flush
  succeeds. For tests it can be configured to complete requests only after a
  given number of collections, and to fail a chosen request (by sequence number or
  by sector range) with a given status, so callers' error paths can be
  tested.
- BL-16: **RAM disk.** Capacity and logical block size chosen at creation;
  storage is allocated from the kernel heap up front, zeroed. Reads return
  what was last written; no volatile cache, so flush is immediate. It must be
  usable from host tests and, in the kernel, as a scratch device.

## Virtio block driver

- BL-17: A virtio-bus driver (spec 02) binds to the block device type. It
  negotiates only these optional features when offered: read-only, block
  size, and flush (each defined in the standard). It reads capacity and, if
  negotiated, the block size from configuration space. If flush is not
  negotiated the device has no volatile cache from the block layer's point
  of view.
- BL-18: Each block request becomes one virtqueue chain in the standard's
  format: a device-readable header (request type and starting sector),
  then the data segments (device-readable for writes, device-writable for
  reads, absent for flush), then a device-writable status byte. The header
  and status live in a per-request slot of DMA memory owned by the driver.
- BL-19: The device's status byte maps to block statuses: success to
  success, "unsupported" to unsupported operation, anything else (including
  a value the standard does not define) to I/O error. A completion whose
  written-bytes count is shorter than the status byte position is an I/O
  error.
- BL-20: Data buffers handed to the device must be physical frames the
  device can reach, so the block layer's buffer type for virtio requests is
  frame-backed DMA memory (spec 01, DM-17). The device hands out such
  buffers, one frame each, from a pool it sets aside at bind, and takes
  them back; a device that needs no DMA hands out heap buffers through the
  same operation, so callers need not know which kind they have. A request
  with a heap buffer for a device that needs DMA is refused.
- BL-21: The driver's in-flight limit is the number of chains that fit in
  the queue, given that each request uses at least three descriptors.

## Device files

- BL-22: Each registered device appears as a block special file named after
  its registry name. A read or write on it is one request: the calling task
  submits it and is suspended; the device's interrupt wakes suspended
  tasks; the task collects, and continues if its completion is there or is
  suspended again if not. Other wake-ups make the task look again, and it
  finds nothing unless the interrupt came (BL-11). A flush request is made
  the same way by the file-synchronisation calls.
- BL-23: Offset and length must be whole logical blocks, else the call
  fails as invalid; one call transfers at most one frame and reports how
  much, so callers loop. A read at or past the end returns zero bytes; a
  write there fails for lack of space; a write to a read-only device is
  refused. The device's size, logical block size and read-only state can be
  queried through the file.
- BL-24: A request with no completion after 30 seconds is given up (BL-12)
  and the call fails with an I/O error. A signal does not end the wait,
  except the one that cannot be caught. A request belongs to the call that
  made it: when the call ends without its completion (the task dies, or the
  file is closed or replaced under the call), the request stays in flight
  with nobody waiting; when its completion arrives it is discarded and its
  buffer returned to the device, and the task's next call starts a request
  of its own. Because nobody waits for such a request, each new request
  first collects what has completed, and gives the device up if one of
  them has run past the time limit. When every buffer of the device is in
  use, a further caller waits without a request in flight until one is
  returned. A buffer is cleared each time it is handed out.

## Testing

- Host tests: validation (alignment, zero length, overflow at the end of the
  device, read-only writes, segment sums); completion exactly once per
  request; out-of-order completion with the null device; busy when full and
  the request returned unchanged; a collection that looks once and hands
  each completion out once; giving up on a device; flush ordering rules on a model device that records
  durability; RAM disk equivalence against a simple model over a long
  random sequence of reads, writes and flushes (property test); registry
  names never reused; "device gone" after unbind, including in-flight
  requests.
- Host tests of the virtio block driver against the simulated device from
  spec 02 extended with the standard's block request handling: header and
  status layout, read and write data paths, flush only when negotiated,
  status mapping, short-completion handling, the buffer pool, and nothing
  collected before the interrupt.
- Host tests of the device files on a booted kernel with the simulated
  device: a blocked read that stays blocked through timer ticks and other
  wake-ups and completes on the device's interrupt; the same with the line
  masked, ending at the time limit; data written and read back; argument
  checks; a killed waiter; more waiters than buffers.
- A QEMU test on aarch64 `virt` with a small disk image attached as a virtio
  block device, driven by a user program through the device file: read a
  known pattern written into the image by the test script, write blocks,
  flush, read them back, and check that the device's interrupt count rose
  with the requests; the script checks the image afterwards. A second boot
  with the device's interrupt line left masked is the negative control: the
  read must not complete.

## Acceptance

All BL requirements have a test or a stated reason they are checked by
review only; `just check`, `just test` and `just coverage` pass; existing
QEMU tests still pass on both architectures.
