# Spec 01: driver model

## Purpose

Give minimal_os one uniform way to find hardware devices, pair each with the
driver that understands it, hand that driver the device's resources for as
long as the pairing lasts, and take the resources back safely. Today the
kernel touches only fixed devices (console, timer, clock) from the
architecture layer; this model is what the virtio transport (spec 02) and
block devices (spec 03) build on.

## Sources of truth

- The **Devicetree Specification** (devicetree.org) for how nodes, their
  compatibility lists, register ranges, interrupt specifiers, address and
  size cells, and the status property are encoded.
- The device tree QEMU actually generates for the `virt` machine (written to
  a file with its `dumpdtb` machine option) for what is present.
- This spec for the model itself.

## Scope

In scope: buses, device records, driver registration, matching, the binding
lifecycle, device resources (memory-mapped register windows, interrupt lines,
DMA memory), and how resource access is cut off when a binding ends.

Not in scope for the first version: hot-plug at run time, power management
(suspend and resume), loadable drivers, multiple processors, user-visible
device files, and PCI. The design must not rule any of these out.

## Terms

- **Bus:** a source of devices of one kind, with its own way of describing a
  device and of deciding whether a driver fits it. The first two buses are a
  *platform bus* (devices described by the boot-time device tree, or by a
  fixed table where there is no device tree) and a *virtio bus* (devices
  found through the virtio transport, spec 02).
- **Device record:** what a bus knows about one device: a stable index on
  its bus, its identity for matching (for example, device-tree compatibility
  strings, or a virtio device type), and its resources.
- **Driver:** code that knows how to operate a class of devices. A driver
  declares which device identities it supports and provides a *bind*
  operation and an *unbind* operation.
- **Binding:** the pairing of one device record with one driver, from a
  successful bind until unbind finishes.
- **Resource:** a hardware facility a device owns: a physical address range
  of device registers, an interrupt line, or a region of memory shared with
  the device for DMA.
- **Resource handle:** what a driver holds to use a resource. Its validity is
  tied to the binding (DM-12).

## Where the logic lives

- DM-1: All of the model (buses, records, matching, binding, handle
  validity) must live in core and be testable on the host with fake devices.
- DM-2: The HAL gains only the privileged primitives the model needs:
  register-width reads and writes at a physical address with device-memory
  semantics, memory-ordering barriers, and the interrupt controller
  (translating a firmware interrupt description into a controller line and
  its trigger mode, programming that mode, masking and unmasking a line).
  Each register primitive must check that the address lies inside a window
  the platform has declared as device memory, and must refuse otherwise.
  Host tests use a fake HAL that records accesses and simulates devices.
  The controller primitives are the kernel's own (`design.md`, "Irq
  domain"): there is one interrupt controller interface, shared with the
  kernel's dispatch loop, not a second one for drivers.
- DM-3: The kernel crate must map every declared device window with
  device-memory attributes (uncached, no merging or reordering of accesses)
  before any driver touches it.

## Discovery

- DM-4: At boot, after the memory map is known, each bus enumerates its
  devices once and creates a device record for each. On aarch64 the platform
  bus reads the flattened device tree (core already parses it): every node
  that has a compatibility list and a register range becomes a record, with
  its register ranges and interrupt specifiers translated into resources.
  An interrupt specifier is kept as the tree gives it, together with the
  identity of the interrupt controller it is addressed to (the node's
  interrupt parent): only that controller can say which line it means
  (DM-18). Nodes whose status says they are disabled are skipped.
- DM-5: On x86_64, where there is no device tree, the platform bus takes its
  records from a fixed table chosen by the platform code, and later from
  whatever the chosen machine provides (see spec 02 for virtio on x86_64).
- DM-6: A device record is immutable once created, except for its binding
  state. Records are never removed in the first version.
- DM-7: Malformed descriptions (a register range that overflows, overlaps
  RAM or another device, or a missing required property) must produce a
  logged warning and no record; they must not stop the boot.

## Matching

- DM-8: A driver declares its supported identities as a static list. Each bus
  defines how an identity is compared: the platform bus compares
  compatibility strings exactly, trying the device's strings in the order the
  device lists them, so its most specific string wins; the virtio bus
  compares the device type number.
- DM-9: When a driver is registered, the model tries it against every
  unbound record on its bus. When a record is created, the model tries every
  registered driver of that bus. In both cases ties go to the driver whose
  matching identity is most specific (earliest in the device's list), then
  to the driver registered first.
- DM-10: A record is offered to at most one driver at a time. If bind fails,
  the next matching driver may be tried; if none succeeds the record stays
  unbound and the failure is logged with the error.

## Binding lifecycle

Each device record is in exactly one of these states:

| state | meaning | next states |
|---|---|---|
| Unbound | no driver owns the device | Binding |
| Binding | a driver's bind operation is running | Bound, Unbound |
| Bound | the driver owns the device and its resources | Unbinding |
| Unbinding | the driver's unbind operation is running, or resources are being reclaimed | Unbound |

- DM-11: Bind receives the device record and returns either a driver-owned
  state value (kept by the model for the life of the binding) or an error.
  On error, every resource handle created during that bind attempt must be
  invalidated and every resource released, in reverse order of acquisition,
  exactly as if unbind had run. The driver must not need to write this
  cleanup itself.
- DM-12: Resource handles are created only through the binding and are valid
  only while the binding is Bound (or Binding, for handles created during
  bind). Once a binding enters Unbinding, every use of every handle from that
  binding must fail with a distinct "device gone" error and must not touch
  the hardware. This holds even if a handle was copied into some other
  long-lived structure: validity is checked at each use, not at creation.
- DM-13: Unbind first moves the record to Unbinding (so handles start
  failing), then calls the driver's unbind operation with its state value so
  it can quiesce the device (stop DMA, reset it), then releases all resources
  in reverse order of acquisition, then drops the driver state, then marks
  the record Unbound. Release must happen even if the driver's unbind
  operation reports an error.
- DM-14: A resource window can be granted to at most one binding at a time.
  A second request for an overlapping range must fail.
- DM-15: Some operations are only meaningful inside particular phases (for
  example, configuring a device is allowed during bind and while bound, but
  not after unbind starts). Where the language allows, encode the phase in
  the types the driver receives, so that calling a phase-inappropriate
  operation does not compile; otherwise check at run time and return an
  error. The phases are: during bind, while bound, and during unbind.

## Resources

- DM-16: **Register windows.** A handle gives reads and writes of 8, 16, 32
  and 64 bits at an offset inside the window. Every access checks the offset
  and width against the window size and natural alignment and fails rather
  than touching memory outside it. Accesses are performed in program order
  and are never combined, split or elided.
- DM-17: **DMA memory.** A handle owns whole physical frames from the frame
  allocator, zeroed on allocation, with both a physical address (to give to
  the device) and safe byte-level read and write through the HAL's physical
  memory access. Frames are returned to the allocator only after the device
  can no longer access them: after the driver has quiesced the device during
  unbind. Requests for more than one contiguous frame must fail cleanly
  until the frame allocator supports contiguous allocation.
- DM-18: **Interrupts.** Device work is completed by interrupt, not by
  polling. During bind a driver requests the interrupt that one of its
  record's resources describes, giving a name and a handler, and gets a
  handle. The request (a) has the platform's interrupt controller translate
  the firmware description into a controller line and a trigger mode, and
  fails if the description is addressed to another controller or is not
  valid for this one; (b) registers the handler in the kernel's one table
  of interrupt handlers, and fails if the line already has a handler (lines
  are not shared); (c) programs the trigger mode the description asks for,
  undoing (b) if the controller refuses. The line stays masked until the
  driver unmasks it through the handle, which it must do before it lets the
  device raise the interrupt. The model keeps no handlers of its own and
  dispatches nothing: the kernel's dispatch loop runs the handler.
  The handler runs in the kernel's interrupt context (interrupts masked,
  never inside another kernel path). It is given the HAL and nothing else.
  It must make the device withdraw its request before returning, since the
  controller is told the interrupt has ended right after, and must leave
  longer work to the task that waits for the device; it reports whether the
  device was asking and whether waiting tasks should be woken.
  When the binding ends, by unbind or by a failed bind, the model masks the
  line and removes the handler before it releases the binding's other
  resources; the handle fails like every other handle from then on (DM-12).
- DM-19: **Ordering.** Drivers must have barriers to order: (a) writes to DMA
  memory before a subsequent register write that tells the device to look,
  and (b) a register read or memory read that says the device finished
  before reads of the data it wrote. The HAL provides them; on the fake HAL
  they are recorded so tests can assert they were issued.

## Lifetime and sharing

- DM-20: Device records are owned by the model and referred to by an index
  or a counted reference. Anything outside the driver that refers to a device
  (a block device registered by a driver, spec 03) must not keep the device
  alive past unbind: it must observe "device gone" after unbind, through the
  same validity rule as DM-12.
- DM-21: Driver state values may hold resource handles and anything else the
  driver needs. They must not be reachable from outside the binding except
  through interfaces the driver registers with other subsystems, which are
  unregistered during unbind before resources are released.

## Errors

The model distinguishes at least: no matching driver; bind failed (with the
driver's reason); resource out of range or misaligned; resource already
granted; device gone; out of memory. Errors are values, never panics.

## Tests required

- Host tests with a fake bus and fake devices covering: discovery from a
  generated device tree (core can already build one), skipped disabled and
  malformed nodes, matching order and ties, bind failure cleanup in reverse
  order, unbind order, every handle failing after unbind starts, a handle
  stashed elsewhere failing after unbind, overlapping window refusal,
  barrier calls recorded around a simulated DMA hand-off, an interrupt
  requested, configured, unmasked and delivered to its handler through the
  kernel's table, a second request for the same line refused, descriptions
  the controller cannot translate refused with nothing left registered, and
  the handler removed and the line masked when the binding ends.
- A QEMU test on aarch64 `virt` that enumerates the device tree and logs the
  records found, and boots unchanged when no driver has a device to drive.

## Acceptance

All DM requirements have a test or a stated reason they are checked by
review only; `just check`, `just test` and `just coverage` pass; both QEMU
targets still boot and run the existing tests.
