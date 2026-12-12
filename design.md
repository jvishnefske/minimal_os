# Design: minimal_os

## Overview

minimal_os is a kernel in Rust for x86_64 and aarch64 that runs static Linux
executables under QEMU. It is split so that as much as possible can be tested
without a machine:

- `mos-core` (`core/`) is the kernel proper, portable and in safe Rust
  (`#![forbid(unsafe_code)]`). It sees the machine only through the traits
  of `core/src/hal.rs`: `Hal` (console, clocks), `DevIo` (device registers,
  barriers), `IrqChip` (the interrupt controller) and `PhysMem`. Host unit
  tests run it on a fake machine (`core/src/testutil.rs`) for both
  architectures' user ABIs.
- `mos-kernel` (`kernel/`) implements those traits for the two machines and
  holds the boot code and the trap entry and exit. It contains only register
  accesses and assembly; decisions live in the core.

## Execution model

There is one CPU, one kernel stack and no kernel preemption. The machine loop
(`kernel/src/main.rs`) alternates between `Kernel::schedule` and "enter user
mode for this thread until the next trap". A syscall that cannot complete
does not sleep inside the kernel: the thread is parked with its registers
untouched and the call is run again when something has changed (a generation
counter that every wake-up event bumps), or is completed by its waker (futex,
sleep).

## Interrupts

### Model

The kernel runs with interrupts masked. An interrupt is taken in exactly two
places:

- while a thread is in user mode: it ends the stay in user mode like any
  other trap (`Trap::Irq`);
- while the machine idles (`sti; hlt; cli` on x86_64, `wfi` on aarch64).

In both cases the machine loop then calls `Kernel::service_irqs`, which
claims each pending interrupt at the controller (`IrqChip::irq_claim`), runs
the handler registered for its line (`irq::dispatch`) and ends the interrupt
(`IrqChip::irq_end`). Handlers run on the kernel stack with interrupts
masked, so they never nest and never interrupt kernel code; the kernel needs
no locks.

### One registry

There is one registry of interrupt handlers: `Kernel::irqs`, an `irq::Table`
(`core/src/irq.rs`). An entry is a registration: the controller line, its
trigger mode, a name, a count and the handler. Nothing else in the kernel
holds an interrupt handler, and nothing but `service_irqs` runs one.

Whoever wants an interrupt asks for it and gets a handle. The steps are the
same for everyone:

1. **Resolve.** The interrupt is described by firmware as an `IrqSpec`: the
   cells of a device-tree `interrupts` entry plus the phandle of the
   controller they are addressed to. `IrqChip::irq_resolve` (the irq domain,
   below) turns it into a `Line`: the controller's number for the line and
   the trigger mode the specifier asks for.
2. **Register.** `Table::request(line, name, handler)` returns an `IrqId`. A
   line has one handler: a second request for it is refused with
   `IrqError::Busy`, before the line's configuration is touched.
3. **Configure.** `IrqChip::irq_configure(line)` programs the trigger mode
   from the specifier (and priority and target CPU on the GIC). The line
   stays masked. If the controller refuses, the registration is taken out
   again.
4. **Enable.** `IrqChip::irq_set_enabled(line, true)` unmasks it. Every line
   starts masked; the machine layer enables none on its own.

The scheduler tick and the console UART are the first two registrants
(`Kernel::new`: `request_irq(hal.timer_irq(), "timer", ..)` and
`request_irq(hal.console_irq(), "uart", ..)`). A device driver does the same
through the driver model, during bind:

```rust
// in Driver::bind; resource `res` of the record is the device's interrupt
let irq: IrqHandle = cx.request_irq(res, "virtio0", Box::new(move |io: &mut H| {
    // quiet the device, note what happened, say whether anyone should wake
    IrqReturn::Wake
}))?;
irq.set_enabled(cx.io(), true)?;   // before the device is allowed to raise it
```

`BindCx::request_irq` does steps 1 to 3 against the same table (through
`irq::Registrar`, which `Table` implements) and records the grant, so that
when the binding ends, by unbind or by a failed bind, the model masks the
line and removes the handler before it releases anything else (DM-18). The
handle is dead from then on, like every other resource handle (DM-12).

`/proc/interrupts` is the table: a row per registration in line order
(line, count, trigger mode, name), then the totals.

```
           CPU0
 27:       2981  level  timer
 33:         19  level  uart
 79:         17  edge   virtio0
SPU:          0  spurious
UNK:          0  unknown
RXB:         28  uart bytes received
RXD:          0  uart bytes dropped
```

### Irq domain

The interrupt controller is owned by the machine layer and seen by the core
as `hal::IrqChip`: `irq_resolve`, `irq_configure`, `irq_set_enabled`,
`irq_claim`, `irq_end`. `Hal` and `DevIo` both include it, so there is one
`irq_set_enabled` and it means "mask or unmask this controller line". (The
driver model used to have a method of the same name taking a specifier; it
is gone. A driver enables its line with `IrqHandle::set_enabled`, which
calls this one.)

The translation rules are portable code, tested on the host
(`irq::domain`); the machine layer holds the instance and the register
writes (`arch::Chip`).

| | x86_64 (QEMU `pc`) | aarch64 (QEMU `virt`) |
|---|---|---|
| controller | two 8259s, lines 0-15 on vectors 32-47 | GICv2, registers from the device tree |
| domain | `domain::Isa`: one cell, the legacy ISA line; line 2 (the cascade) is nobody's | `domain::Gic`: three cells (type, number, flags) as the `arm,cortex-a15-gic` binding defines them, accepted only if addressed to the GIC's phandle |
| line number | the ISA line | INTID: 32 + number for a shared interrupt, 16 + number for a private one |
| trigger mode | edge (ISA) | from the flags: 1 edge, 4 level; 2 and 8 only for private interrupts; anything else is refused |
| configured in | the edge/level control registers (ports 0x4d0, 0x4d1) | GICD_ICFGR, read back for a shared interrupt; priority; target CPU |
| timer | 8254 channel 0, line 0, 1000 Hz | virtual timer: third `interrupts` entry of the `arm,armv8-timer` node (INTID 27 on `virt`) |
| console | 16550 COM1, line 4, IER receive-data | PL011: the node `/chosen/stdout-path` names, its first interrupt (INTID 33 on `virt`), RX and RX-timeout |
| claim | the vector the CPU took (from the user frame, or recorded by the idle-path stub in a bit mask) | read of GICC_IAR |
| end | specific EOI (slave, then cascade on the master) | write of GICC_EOIR; the timer is re-armed first |

A device's interrupt resolves through its node's interrupt parent: the
device tree reader (`dev::platform::DeviceTree::interrupts`) finds the
nearest `interrupt-parent` and stamps its phandle on the specifier, and a
domain refuses a specifier addressed to anyone else (`IrqError::NoDomain`).
A device behind a second controller (a GPIO expander, say) therefore gets no
interrupt rather than a wrong one.

### What a handler may do

A handler runs in the context described above: kernel stack, interrupts
masked, between two kernel paths. The rules:

- **Be short.** Make the device withdraw its request and note what
  happened. Anything that takes time is left to the task that waits.
- **Quiet the device before returning.** The controller's end-of-interrupt
  follows the handler. On a level-triggered line a device still asking
  would be raised again at once, so the acknowledge at the device comes
  first: the UART handler empties the receiver, the virtio handler reads
  `InterruptStatus` and writes it to `InterruptACK`. The virtio handler does
  this whatever the trigger mode says (QEMU's device tree calls the
  virtio-mmio lines edge triggered, while the device holds its line for as
  long as a status bit is set).
- **Say what happened.** `IrqReturn::None`: the device was not asking;
  `Handled`: served, nobody waits; `Wake`: served, and blocked system calls
  should run again (the kernel bumps its generation counter).
- **What it can touch.** The table is generic over what handlers are called
  with. The kernel's own handlers get the kernel (the console handler feeds
  the terminal). A driver's handler gets only the machine (`&mut H`) and
  what it captured, which is what keeps it short by construction: it has no
  way to reach a queue, a buffer or a task.

Two guards keep a misbehaving line from hanging the machine. A line nothing
is registered for is ended, masked, counted and logged once. A
level-triggered line raised `STUCK_LIMIT` (1000) times in a row without its
handler claiming one is masked and logged: nobody is quieting the device.
An edge-triggered line in the same position is only counted, since it
cannot storm.

### Block I/O by interrupt

Nothing polls a device. The request path for a block device
(`core/src/syscall/blk.rs`, `core/src/block`, `core/src/virtio`):

1. `read`, `write`, `pread64`, `pwrite64` or `fsync` on `/dev/blkN` builds
   one request, submits it (`Registry::submit`, which never waits), records
   it in the thread (`Thread::blk`) and parks the thread.
2. The device finishes and raises its interrupt. The handler
   (`virtio::mmio::Transport::interrupt`) acknowledges the status at the
   device, records the causes in a `Notice` and returns `Wake`.
3. Blocked calls run again. The call finds its request in flight and looks
   for the completion (`Registry::reap`, once). The virtio block driver
   reads the used ring only if the `Notice` holds a cause, so a completion
   is never found by looking: without the interrupt, a woken call finds
   nothing and parks again, however often other events wake it.
4. The completion carries the request's buffers back; the call copies the
   data out, returns the buffer to the device and returns.

The pieces that waited by polling are removed: `BlockDev::sync` and its
bounce loop, `SplitQueue::wait_for`, and the boot-time self-test that used
them. What remains of "wait until" is the virtio reset during bind and
unbind, which reads the status register until it is zero, bounded at
100 ms: the standard requires the wait and offers no interrupt for it.

Details that follow from the model:

- A request that gets no completion in 30 s (`BLK_TIMEOUT_NS`) is given up:
  the device is reset so it no longer touches any buffer, everything in
  flight fails with `EIO` and the device takes no more requests.
- A request belongs to the system call that made it, for as long as each
  pass of the call comes back to wait for it. Only SIGKILL ends the wait
  early. When the call ends another way (the thread is killed, or its
  descriptor is closed or replaced under it and the retry fails or parks
  elsewhere), the request is orphaned (`Kernel::blk_orphans`): the thread's
  next call starts a request of its own, and the orphan's completion only
  returns its buffer when it arrives.
- Nobody waits for an orphan, so the next caller looks after it: every new
  request first collects what the device has completed, and gives the
  device up if an orphan has run out of time. Without that, killing a
  process with every buffer in flight would leave the disk unusable.
- A buffer is cleared each time the device hands it out, so one caller
  cannot be shown what another left in the frame, even by a device that
  claims to have written data it did not write.
- Offset and length must be whole logical blocks (`EINVAL` otherwise, as
  with `O_DIRECT`), and one call moves at most a page: the driver's DMA
  buffers are single frames. Callers loop, as for any short count.
- A device without an interrupt cannot be driven: the virtio block driver
  refuses to bind one. A RAM disk (`mos.ramdisk=KIB`) completes inside
  `submit`, so its requests are done by the time the call looks.

### Devices from firmware

On aarch64 the machine layer reads its fixed devices from the device tree
(`dev::arm::describe`, called from `arch::init_platform` once the heap
exists): the GIC's distributor and CPU interface registers and its phandle
(the root's interrupt parent, which must be a GICv2), the virtual timer's
interrupt, the console PL011's registers and interrupt (`stdout-path`,
through `/aliases`, else the first PL011), and the PL031. A tree without a
GICv2 or a timer interrupt, or whose timer interrupt the GIC's binding
cannot translate, stops the boot with a message. The tree is firmware data
and is treated as such: before an address from it is used, the register
block must be word aligned, as large as the offsets the machine layer
accesses, and inside the range the boot page tables map as device memory.
The GIC is put into a known state first (every line disabled, not pending,
not active), whatever the firmware left. Every other
device is a record in the driver model, made from its node
(`dev::platform::discover_in`): on `virt`, the 32 virtio-mmio slots, of
which the transport driver binds all and the block driver binds those that
hold a disk.

One address remains in the source: `EARLY_UART` in
`kernel/src/arch/aarch64/mod.rs`, the PL011 of QEMU's `virt` machine,
labelled as the early-console fallback. It carries the messages printed
before the tree can be read, and stays the console (output only) if the
tree names none.

x86_64 keeps the fixed legacy devices: QEMU's PVH entry hands the kernel no
device tree and the kernel reads no other table. Probing would take ACPI
(the MADT to find an APIC, the DSDT's AML for device resources) or PCI
configuration-space enumeration. The `pc` machine has no virtio-mmio slot
either, so no driver binds there; see the limitations.

The driver model lives as long as the kernel does (`Kernel::devices`,
`Kernel::blocks`), and every driver is unbound before power-off
(`Kernel::shutdown_devices`): devices are reset, lines masked, handlers
removed, DMA frames returned and counted.

### Where this differs from the brief, and why

- **Handlers are not all of one type.** The brief has one registry; it does
  not say what a handler sees. The table is generic over the handler's
  context so that the console handler can be the kernel method it was,
  while a driver's handler is confined to the machine. One table, one
  dispatch path; the difference is only what a registrant is trusted with.
- **Shared lines are refused, not supported.** No device on either machine
  shares a line, sharing needs every handler on the line to be able to say
  "not mine" reliably, and a refusal is easy to see in the log. The return
  value that sharing would need (`IrqReturn::None`) is already there.
- **The handler does not complete the request; the woken task does.** The
  brief says the interrupt completes the request. Walking the used ring
  and copying status bytes is work, so it is deferred to the task, as the
  brief's own rule for handlers asks; the `Notice` keeps the guarantee that
  no completion happens without the interrupt.
- **The tick and the console are registrants but not `Driver`s.** Their
  devices are driven by the machine layer (the console must work before
  there is a heap, and the 16550 is on I/O ports, which `DevIo` does not
  have). Their device-tree records exist in the model and stay unbound.
- **x86_64 configures trigger mode too.** The brief asks for the ISA line
  and nothing more. Writing the edge/level control register is what makes
  "configured from the specifier, not assumed" true on that side as well;
  the specifier still has one cell and always means edge.
- **`mos.irq_off=NAME`** is new: it leaves a named line masked. It exists
  for the negative control of the block test, as `mos.console_irq=off`
  does for the console's.

### Requirements

Each requirement names the tests that hold it. Host tests are in
`core/src/irq.rs`, `core/src/tests/irqs.rs`, `core/src/tests/blkio.rs`
(both run for both architectures' ABIs), `core/src/tests/platform.rs` and
the driver tests (`devmodel.rs`, `virtio.rs`, `virtio_blk.rs`, `block.rs`);
QEMU tests are the boots of `scripts/qemu-test.sh` and
`scripts/qemu-irq-test.sh`, run per architecture by `just qemu-test ARCH`.

- **IRQ-1 Dispatch by line.** Every interrupt is identified by its line and
  handled by the handler registered for it; each claimed line is ended
  exactly once, after its handler. A spurious interrupt (8259 line 7 or 15
  without its in-service bit, GIC INTID 1020-1023, or an interrupt exception
  with nothing to claim) is counted and gets no end-of-interrupt, except
  that a spurious line 15 ends the cascade line on the master. A line
  nothing is registered for is ended, masked at the controller, counted, and
  logged once. One `service_irqs` call claims at most 32 interrupts.
  - Host: `interrupts_are_dispatched_by_line`, `one_service_call_is_bounded`,
    `registration_gives_a_handle_and_dispatch_runs_the_handler`,
    `a_line_nobody_owns_is_counted_and_reported_as_unowned`,
    `the_table_is_bounded`, `pic_spurious_lines_get_no_end_of_interrupt`,
    `pic_lines_are_ended_specifically`,
    `gic_special_intids_are_not_interrupts`.
  - QEMU: `irq-wake` and `irq-masked` (timer and uart counted on their own
    lines; the spurious and unknown counts must be 0 in a normal boot).
- **IRQ-2 Console receive ring.** The console interrupt handler empties the
  UART (which is what withdraws the interrupt) into a ring of 1024 bytes
  owned by the core, which feeds the tty line discipline. It never blocks:
  when the tty (64 KiB) and the ring are both full, bytes are dropped and
  counted; reading makes room and the ring's contents follow in order.
  A terminal flush (`TCSETSF`) discards the ring's contents with the rest
  of the unread input.
  - Host: `the_ring_is_first_in_first_out_and_wraps`,
    `a_full_ring_drops_and_counts`, `console_overflow_drops_and_counts`,
    `a_terminal_flush_discards_the_ring_too`.
  - QEMU: `irq-wake` (bytes received by the handler equal the bytes the host
    sent, none dropped).
- **IRQ-3 Input wakes readers; nothing polls.** A thread blocked in `read`,
  `ppoll` or `epoll_pwait` on the console wakes because the receive
  interrupt delivered input. The scheduler does not look at the UART: with
  the interrupt disabled (`mos.console_irq=off`) input is never delivered,
  however many timer ticks pass.
  - Host: `a_blocked_console_read_wakes_on_the_interrupt_not_on_a_tick`,
    `poll_and_epoll_on_the_console_wake_on_the_interrupt`,
    `without_the_console_interrupt_there_is_no_input`,
    `the_console_is_a_terminal`,
    `ctrl_c_on_the_console_signals_the_foreground_group`.
  - QEMU: `irq-wake` (the host sends each line a second after the guest's
    marker; the guest checks it was blocked for at least 500 ms and that the
    uart count rose) and `irq-masked` (the negative control: the line is
    never delivered or echoed during the guest's full 3 s wait, in which at
    least 1000 timer interrupts pass; the script checks the guest was still
    waiting a second after it sent the bytes).
- **IRQ-4 Counters.** `/proc/interrupts` shows, per registration, the line,
  the count, the trigger mode and the name; then the spurious and unknown
  counts and the bytes the console handler received and dropped.
  - Host: `proc_interrupts_reports_the_counters`,
    `the_report_lists_every_registration_in_line_order`,
    `the_disk_is_found_bound_and_registered_for_its_interrupt`.
  - QEMU: `irq-wake`, `irq-masked`, `virtio-blk`, `virtio-blk-masked` (each
    prints the file before and after).
- **IRQ-5 Preemption.** A thread that never traps of its own accord loses
  the CPU when its 10 ms time slice is over, and not before. A slice belongs
  to a thread: it carries on across interrupts and ends when the thread is
  preempted, blocks or exits, or when another thread gets the CPU.
  - Host: `a_spinning_thread_is_preempted_by_the_tick`,
    `any_interrupt_from_user_mode_can_end_a_time_slice`,
    `time_blocked_does_not_count_against_the_slice`.
  - QEMU: `selftest` ("a spinning process is preempted").
- **IRQ-6 One registry, by registration.** Every handler is a registration
  in the kernel's table: the tick's and the console's as much as a
  driver's. A registration gives a handle and can be given back; a line has
  one handler and a second request is refused; a handler may free its own
  registration; a driver's handler is removed, and its line masked, before
  its binding's resources are released, also when the bind fails halfway.
  An interrupt the machine cannot provide is reported and leaves nothing
  registered.
  - Host: `registration_gives_a_handle_and_dispatch_runs_the_handler`,
    `a_line_has_one_handler`,
    `unregistration_removes_the_handler_and_the_line_becomes_unowned`,
    `a_handler_may_use_the_table_it_is_registered_in`,
    `a_drivers_handler_is_registered_in_the_same_table_and_sees_the_machine`,
    `built_in_sources_register_like_drivers`,
    `interrupt_handlers_run_while_bound_and_are_removed_before_release`,
    `an_interrupt_the_machine_cannot_provide_is_refused_and_leaves_nothing_behind`,
    `a_failed_bind_releases_everything_in_reverse_order`,
    `a_device_without_a_usable_interrupt_is_not_bound`,
    `shutdown_unbinds_the_drivers`.
  - QEMU: every boot (the tick and the console are registrations; without
    them `selftest` and `irq-wake` fail); `virtio-blk` (a driver's).
- **IRQ-7 Irq domain.** A firmware specifier is translated to a controller
  line and a trigger mode by the domain of the controller it is addressed
  to, and by no other. GIC: type, number and flags give the INTID and the
  mode; out-of-range numbers, unknown types, wrong cell counts, missing or
  contradictory trigger flags and polarities a shared interrupt cannot have
  are refused. ISA: the line, edge; the cascade line and anything past 15
  are refused.
  - Host: `the_gic_domain_translates_type_number_and_flags`,
    `the_gic_domain_refuses_what_is_not_a_line_of_its_controller`,
    `the_isa_domain_is_the_legacy_line_edge_triggered`,
    `interrupt_parents_are_inherited_and_a_nodes_own_wins`,
    `discovery_addresses_each_interrupt_to_its_parent`,
    `interrupts_without_a_usable_parent_or_of_the_wrong_length_are_errors`.
  - QEMU: `virtio-blk` (the disk's line number and mode in the boot log and
    in `/proc/interrupts` are what QEMU's device tree says: shared interrupt
    47, rising edge, so `79` and `edge`); `irq-wake` on both architectures
    (`level` for the PL011 and the timer from the tree, `edge` for the two
    ISA lines).
- **IRQ-8 Trigger modes.** The mode is programmed at the controller from the
  specifier before the line is enabled, and the line is enabled before the
  device may raise it. A level-triggered line is quieted at the device by
  its handler before the end of interrupt. A level-triggered line whose
  handler claims none of 1000 interrupts in a row is masked and logged; an
  edge-triggered one is not.
  - Host: `pic_trigger_modes_are_set_in_the_edge_level_registers`,
    `gic_trigger_modes_are_two_bits_per_interrupt`,
    `the_interrupt_is_requested_configured_and_enabled_before_the_device_may_raise_it`,
    `the_interrupt_handler_acknowledges_and_leaves_a_notice`,
    `nothing_is_reaped_before_the_interrupt` (the handler's two register
    accesses, and the status clear before the reap),
    `a_blocked_block_read_wakes_on_the_interrupt_not_on_a_tick` (ended once,
    after the acknowledge),
    `a_level_line_nobody_quiets_is_reported_stuck_an_edge_line_is_not`,
    `a_claimed_interrupt_starts_the_stuck_count_again`,
    `a_level_line_nobody_quiets_is_masked`.
  - QEMU: `irq-wake` (a level-triggered UART line that was not quieted
    would show a count far above the bytes received, and the boot would
    crawl); the register sequences themselves have no host test, see the
    limitations.
- **IRQ-9 Block I/O is interrupt driven.** A system call on a block device
  parks its thread with the request in flight; the device's interrupt, and
  nothing else, completes it. Ticks, other wake-ups and the passage of time
  do not; with the line masked the request never completes, and after 30 s
  the device is given up. Data read is the data written. Signals other than
  SIGKILL wait for the request; a killed waiter's buffer returns with its
  completion; more waiters than buffers take turns.
  - Host: `a_blocked_block_read_wakes_on_the_interrupt_not_on_a_tick`,
    `with_the_line_masked_a_block_request_never_completes`,
    `nothing_is_reaped_before_the_interrupt`,
    `one_interrupt_may_cover_several_completions`,
    `block_reads_writes_and_flushes_go_through_the_device`,
    `block_io_arguments_are_checked`, `a_read_only_disk_refuses_writes`,
    `a_failed_request_is_an_io_error`,
    `a_signal_waits_for_the_block_request`,
    `a_killed_reader_gives_its_buffer_back`,
    `sigkill_ends_a_block_wait_even_behind_another_signal`,
    `a_request_whose_call_ended_is_not_taken_over_by_the_next_call`,
    `orphans_holding_every_buffer_do_not_wedge_the_device`,
    `orphans_of_a_dead_device_are_given_up_by_the_next_caller`,
    `a_device_that_cannot_be_stopped_keeps_its_buffer_but_not_the_thread`,
    `a_reused_buffer_does_not_carry_old_data`,
    `readers_beyond_the_buffer_pool_wait_their_turn`,
    `a_ram_disk_completes_without_an_interrupt`,
    `a_reap_looks_once_and_hands_each_completion_out_once`,
    `giving_up_stops_the_device_and_fails_what_was_in_flight`,
    `giving_up_resets_and_fails_the_device`.
  - QEMU (aarch64): `virtio-blk` (`/bin/blktest io`: the `virtio0` count in
    `/proc/interrupts` rises by at least one per request, the data read
    back is the data written, and the host finds it in the disk image) and
    `virtio-blk-masked` (the negative control, `mos.irq_off=virtio0`: a
    child's read is still blocked after 2 s, more than 1000 ticks and 20
    wake-up events the parent causes on purpose, and the `virtio0` count
    has not moved). If any path completed requests without the interrupt,
    on a tick or on a retry, the child's read would return and the test
    would fail. This was tried: with the driver's check for a notice
    removed, the boot ends with `blktest: FAIL the read completed with the
    interrupt line masked (returned 512)` and exit status 1, and 18 of the
    host tests of `blkio.rs` fail.
  - QEMU (both): `ramdisk` (the same system calls on a device without an
    interrupt).
- **IRQ-10 Devices from firmware.** On aarch64 the interrupt controller,
  the timer interrupt, the console and the real-time clock are found in the
  device tree by rule, and a tree that lacks the controller or the timer is
  refused with a reason. Cell counts and other values from the tree are
  checked before use.
  - Host: `the_virt_machine_is_described`,
    `stdout_path_is_a_path_or_an_alias_with_optional_options`,
    `the_console_is_the_stdout_node_or_the_first_enabled_pl011`,
    `a_console_interrupt_must_be_addressed_to_the_gic`,
    `the_real_time_clock_is_optional`,
    `describe_refuses_a_tree_without_a_usable_gicv2`,
    `the_gic_is_the_roots_interrupt_parent_or_else_the_first_usable_one`,
    `describe_refuses_a_tree_without_a_virtual_timer_interrupt_at_the_gic`,
    `hostile_cell_counts_are_refused_without_arithmetic_on_them`,
    `discovery_from_a_generated_device_tree`.
  - QEMU (aarch64): `boot-hello` (the two `platform:` lines name the nodes
    and addresses of QEMU's tree); every aarch64 boot depends on them.

### Limitations

- Interrupts are not taken in kernel mode. A long syscall delays every
  interrupt until the next return to user mode or idle wait; latency is
  bounded by the longest kernel path, not by the tick.
- One CPU. No APIC or I/O APIC on x86_64, no GICv3 on aarch64, no
  message-signalled interrupts.
- **x86_64 has no interrupt-driven block device.** QEMU's `pc` machine has
  no virtio-mmio slot and the kernel has no PCI, so no driver binds and no
  line beyond the timer and COM1 is ever requested there. The request path
  itself runs on x86_64 with the RAM disk, which has no interrupt. Getting
  a real one takes either virtio-pci (PCI configuration-space enumeration,
  the virtio PCI capabilities, and an interrupt route: the legacy INTx line
  from the configuration header would go through `domain::Isa` as it is)
  or QEMU's `-M microvm`, which has virtio-mmio slots but describes them on
  the kernel command line or in ACPI, not in a device tree, and delivers
  their interrupts through an I/O APIC.
- Lines are not shared: a second request for a line fails.
- A wake-up wakes every blocked system call, which each look again and park
  again if it was not for them. There are no per-device wait queues.
- A block device call moves at most a page and needs whole blocks; there is
  no page cache, no partition table and no file system on a block device.
- The interrupt parent of a node is the nearest `interrupt-parent`
  property. The Devicetree Specification also makes a node without one the
  child of its tree parent, which matters for devices under a controller or
  an `interrupt-map` nexus (PCI); neither `interrupt-map` nor
  `interrupts-extended` is read. No node of QEMU's `virt` tree that the
  kernel uses depends on these.
- The GIC's and the UART's registers must lie in the first GiB, which is
  what the boot page tables map as device memory; QEMU's high PCI window is
  reported as "not device memory" at boot and left alone.
- On x86_64 a vector that is not an 8259 line (48 and above) is counted as
  unknown when it arrives from user mode but is treated as a kernel fault
  when it arrives during the idle wait. No device of the `pc` machine
  without an APIC raises one.
- The register sequences of the machine layer (8259 in-service read, slave
  EOI and cascade unmask, the edge/level register write, the GIC priority,
  target and configuration writes) have no host test; the decisions behind
  them do, and the QEMU boots cover the paths a normal boot takes.
- A handler that reports "handled" without quieting a level-triggered
  device is not detected: the stuck-line guard counts only interrupts the
  handler did not claim. A device whose interrupt status never clears
  would be served on every return to user mode and starve it.
- The checks of the machine layer on what the device tree says (register
  blocks, the read-back of a trigger mode at the GIC and in the PC's
  edge/level registers, the boot stopping without a controller or timer)
  have no test that can make them fail: QEMU's tree is always well formed.
- The QEMU tests need the host to keep up: `blktest masked` and `irqtest
  silent` require 1000 timer interrupts in 2 s and 3 s (about 1950 and 2900
  arrive on an idle host), so a host too loaded to deliver half the ticks
  fails them.
- The UART FIFOs are left as the machine set them (off under QEMU), so the
  console interrupts up to once per byte. Turning a FIFO on resets it,
  which would drop input that arrived before the kernel started.
- Console input that overflows the tty and the ring is dropped, not
  flow-controlled.
- There is no polling fallback anywhere: with `mos.console_irq=off` there
  is no console input, and a block device whose interrupt never arrives
  fails its requests after 30 s.
- On aarch64 the tick is re-armed relative to the time the interrupt is
  handled, so the tick rate falls slightly short of 1000 Hz. Time itself
  comes from the counter and does not drift.
- The spurious-interrupt path is covered by host tests of the decision
  logic only; QEMU does not produce spurious interrupts on demand. The
  unknown-line path was exercised once by hand on both architectures and is
  not an automated QEMU test.

## Testing

`just gate` runs the whole gate locally: `check` (rustfmt, clippy with
warnings as errors for the host and both bare-metal targets, shellcheck),
`test` (host unit tests), `coverage` (line coverage of the host tests against
a floor that only goes up) and `qemu-test` for both architectures. On top of
that, `just userland ARCH` runs programs built with rust-std's std on the
kernel: rust-std's examples, std's own test suite under `panic=abort` and
`panic=unwind`, and `apps/embassy-demo` (embassy's executor and time driver
on std). GitHub Actions runs both on every push and pull request; see
`README.md`.

## Other limitations

- Everything runs as root; permission bits are stored and reported but not
  enforced.
- Boot entropy comes from the cycle counter and the wall clock; it varies
  `AT_RANDOM` and is not fit for keys.
- CPU time is not accounted per task: the CPU-time clocks follow the
  monotonic clock.
- Networking is loopback only; the root filesystem is a tmpfs unpacked from
  the initramfs.
