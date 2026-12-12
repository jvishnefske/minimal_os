# Spec 02: virtio over MMIO

## Purpose

Let minimal_os talk to virtio devices on QEMU through the memory-mapped
(MMIO) transport, so that block (spec 03) and later network, console and
entropy devices can be driven with one transport and one queue
implementation.

## Source of truth

**OASIS "Virtual I/O Device (VIRTIO) Version 1.2"** (or a later version of
the same standard), in particular its chapters on basic device facilities
(device status, feature bits, configuration space, virtqueues), the split
virtqueue format, the MMIO transport, and device initialisation.

Every register offset, bit value, magic number, structure layout, alignment
and size comes from that standard. This spec says which parts to implement,
in what order, and how they fit minimal_os. Where this spec and the standard
disagree, the standard wins and this spec should be corrected.

For where devices are found: the **Devicetree Specification** and QEMU's own
documentation for the `virt` (aarch64) and `microvm` (x86_64) machines.

## Scope

In scope: the modern MMIO transport (version 2 in the standard's terms),
feature negotiation, device status handling, configuration-space reads,
split virtqueues without the optional ring features, completion by the
device's interrupt, and a virtio bus for the driver model (spec 01).

Not in scope for the first version: the legacy MMIO transport (version 1),
the PCI transport, packed virtqueues, indirect descriptors, the event-index
notification feature, shared memory regions, and any specific device type
other than what spec 03 needs.

## Discovery

- VM-1: **aarch64 `virt`:** QEMU describes each virtio-mmio slot as a device
  tree node with a compatibility string for virtio-mmio, one register range
  and one interrupt. Take the exact string from the device tree QEMU
  generates (QEMU writes it to a file with its `dumpdtb` machine option),
  not from any operating system's binding documents. The platform
  bus (spec 01) creates a record for each such node, and a platform driver
  for that compatibility string binds to it.
- VM-2: **x86_64:** the current `pc` machine has no virtio-mmio slots. The
  implementer should add an option to boot under QEMU's `microvm` machine,
  which supports PVH boot and virtio-mmio, and take the way that machine
  reports its virtio-mmio slots (command-line entries or firmware tables)
  from QEMU's documentation. Until then, virtio is aarch64-only and the x86_64
  build must still compile and pass its tests with no virtio devices present.
- VM-3: On bind, the transport driver checks the identification registers as
  the standard requires: the magic value, the transport version (only the
  modern version is accepted; anything else is logged and the bind fails),
  and the device type. A device type of zero means the slot is empty: the
  bind succeeds but registers no virtio device, so the empty slot is not
  offered to other drivers.
- VM-4: For each non-empty slot, the transport driver creates one record on
  the virtio bus, identified by the device type, and that record's lifetime
  is tied to the transport's binding (unbinding the transport unbinds the
  virtio device first).

## Device initialisation

Follow the standard's initialisation sequence exactly. In outline:

1. Reset the device, and wait until the status register reads back as reset.
2. Set the status bits that say the guest has noticed the device and has a
   driver for it.
3. Read the device's offered features (all feature words) and choose the
   subset to accept: the features the device-type driver asks for, plus the
   transport-level features this spec requires (VM-6), and nothing else.
4. Write the accepted features, set the "features OK" status bit, and read
   the status back. If the device cleared it, the device rejected the
   feature set: set the failure status bit and fail the bind.
5. Perform device-specific setup: read configuration space, set up each
   virtqueue the device type needs (VM-10 onwards).
6. Set the "driver OK" status bit. Only now may the driver make requests.

- VM-5: Any failure after step 1 must set the failure status bit before the
  bind returns its error, and must release every queue's memory only after
  the device has been reset (so the device can no longer touch it).
- VM-6: The driver must accept the feature that marks a modern (version 1 or
  later) device, and must fail the bind if the device does not offer it. It
  must not accept any feature it does not implement, including the optional
  ring features listed under "not in scope".
- VM-7: The device's status may report that it needs a reset. The transport
  checks for this each time it collects completions and on each request
  submission;
  when set, it fails outstanding and new requests with an I/O error and
  reports the device as broken. Recovery (reset and re-initialise) is a later
  feature.

## Configuration space

- VM-8: Device-type drivers read configuration fields through the transport
  at an offset and width. Reads must use the generation counter as the
  standard describes: read the counter, read the fields, read the counter
  again, and retry if it changed, so a multi-field read is consistent.
- VM-9: Configuration fields are little-endian as the standard defines for
  modern devices; the transport converts to native values.

## Split virtqueues

- VM-10: For each queue a device type needs, the transport selects the
  queue, reads its maximum size, and chooses a size that is a power of two,
  no larger than the maximum, and small enough that each of the queue's three
  areas (descriptor table, driver area, device area) fits in a single 4 KiB
  frame. If the maximum is zero the queue does not exist and setup fails.
- VM-11: Each area is placed in its own zeroed frame from the driver model's
  DMA memory (spec 01, DM-17), at the alignment the standard requires (a
  frame start satisfies it). The physical addresses are written to the
  device as the standard describes, then the queue is marked ready.
- VM-12: **Descriptors.** The queue keeps a free list of descriptor slots. A
  request is a chain of one or more descriptors, each naming a physical
  buffer, its length, and whether the device may write it. All
  device-readable descriptors in a chain must precede all device-writable
  ones. Submitting a chain that needs more free slots than are available
  must fail with a "queue full" error and change nothing.
- VM-13: **Making a request available.** Write the chain's descriptors, then
  put the head index in the next slot of the driver area's ring, then issue a
  write barrier, then advance the driver area's index, then issue a full
  barrier, then notify the device by writing the queue number to the notify
  register. The index is free-running and wraps at its natural width; ring
  slots are taken modulo the queue size.
- VM-14: **Collecting completions.** Read the device area's index, then issue
  a read barrier, then process every entry between the last index seen and
  that index: each names a chain head and the number of bytes the device
  wrote. Return the chain's descriptors to the free list and hand the
  completion (head, bytes written) to the device-type driver. A completion
  naming a head that is not outstanding is a device error: log it, mark the
  device broken, and stop processing that queue.
- VM-15: The queue tracks each outstanding chain with a token supplied by the
  submitter, returned with the completion, so device-type drivers can match
  completions to their requests without trusting device-provided data
  beyond the head index.
- VM-16: Buffers handed to the device stay owned by the queue until their
  completion is collected; the submitter cannot reuse or free them before.
  In core this should be enforced by ownership (the request's buffers move
  into the queue and move back out with the completion).

## Interrupts

- VM-17: Requests are completed by the device's interrupt. Nothing polls:
  there is no operation that waits for a completion. Collecting completions
  (VM-14) reads the device's ring once and returns; the device-type driver
  calls it only when the interrupt handler has recorded a cause since the
  last collection, so a completion is never found by looking. A request
  whose interrupt never comes is the caller's to give up on (spec 03,
  BL-12); the transport then resets the device as for VM-7.
- VM-18: The transport requests the slot's interrupt for the device-type
  driver during bind (spec 01, DM-18) and installs the handler: it reads
  the interrupt status register and writes the value read to the interrupt
  acknowledge register, as the standard describes, which makes the device
  withdraw its request before the controller is told the interrupt ended;
  it adds the causes to a record the driver reads and clears when it
  collects, and asks for waiting tasks to be woken. An interrupt that finds
  the status register zero is reported as not this device's. The handler
  does nothing else: it does not read the queue. The driver unmasks the
  line before it sets the driver-ready status bit, because a device may
  interrupt from that moment and a transition on a masked line can be lost
  where the line is edge triggered. A virtio device without a usable
  interrupt cannot be driven and its bind fails.

## Unbind

- VM-19: Unbinding a virtio device first unbinds its device-type driver,
  then resets the device and waits for the reset to read back, then releases
  every queue's frames. Any request still outstanding is completed with a
  "device gone" error before its buffers are returned to the submitter.

## Testing

- Host tests with a simulated virtio-mmio device built on the fake HAL. The
  simulator implements the standard's register behaviour and a split-queue
  consumer, so tests can check: identification checks and refusal of the
  legacy version; the initialisation sequence and status values in order;
  feature rejection causing a failed bind with the failure bit set; the
  generation-counter retry; queue sizing against the frame limit; queue full
  without side effects; descriptor ordering (readable before writable);
  barrier calls in the order VM-13 and VM-14 require; index wrap-around
  after more than 65,536 requests; a bogus completion head; the needs-reset
  status; the interrupt handler's two register accesses and the record of
  causes it leaves; and unbind with requests outstanding.
- A QEMU test on aarch64 `virt` with one virtio block device attached
  (QEMU's virtio block device on the MMIO transport) that initialises the
  device and reads its capacity; spec 03 extends it.

## Acceptance

All VM requirements have a test or a stated reason they are checked by
review only; `just check`, `just test` and `just coverage` pass; the existing
QEMU tests still pass on both architectures, with and without a virtio
device attached.
