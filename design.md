# Design: minimal_os

## Overview

minimal_os is a kernel in Rust for x86_64 and aarch64 that runs static Linux
executables under QEMU. It is split so that as much as possible can be tested
without a machine:

- `mos-core` (`core/`) is the kernel proper, portable and in safe Rust
  (`#![forbid(unsafe_code)]`). It sees the machine only through the `Hal`
  trait (`core/src/hal.rs`): console, clocks, interrupt controller, physical
  memory. Host unit tests run it on a fake machine (`core/src/testutil.rs`)
  for both architectures' user ABIs.
- `mos-kernel` (`kernel/`) implements `Hal` for the two machines and holds
  the boot code and the trap entry and exit. It contains only register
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
claims each pending interrupt at the controller (`Hal::irq_claim`), looks its
line up in the dispatch table (`core/src/irq.rs`), runs the source's handler
and ends the interrupt (`Hal::irq_end`). Handlers run on the kernel stack
with interrupts masked, so they never nest and never interrupt kernel code;
the kernel needs no locks.

| | x86_64 (QEMU `pc`) | aarch64 (QEMU `virt`) |
|---|---|---|
| controller | two 8259s, lines 0-15 on vectors 32-47 | GICv2 |
| timer | 8254 channel 0, line 0, 1000 Hz | virtual timer, INTID 27, 1000 Hz |
| console | 16550 COM1, line 4, IER receive-data | PL011, INTID 33, RX and RX-timeout |
| claim | the vector the CPU took (from the user frame, or recorded by the idle-path stub in a bit mask) | read of GICC_IAR |
| end | specific EOI (slave, then cascade on the master) | write of GICC_EOIR; the timer is re-armed first |

The PL011's address and interrupt number are those of the `virt` machine,
fixed in `kernel/src/arch/aarch64/mod.rs`: the kernel reads only memory,
initrd and boot arguments from the device tree.

The dispatch table maps a line number to a source and keeps a count per
line. It has two entries today (timer, console) and room for eight.

The driver model (`core/src/dev`, `docs/specs/01-driver-model.md`, DM-18) is
not connected to it yet. Drivers there complete their work by polling, the
model is torn down before the first process starts, and
`DevIo::irq_set_enabled` still answers "no routing" on the real machines. An
interrupt handle of the model names a line by its device-tree specifier;
connecting the two means translating that specifier to a line number,
registering the line in this table with a source that calls the model's
handler, and implementing `DevIo::irq_set_enabled` with the same controller
access as `Hal::irq_set_enabled`.

### Requirements

Each requirement names the tests that hold it. Host tests are in
`core/src/tests/irqs.rs` (run for both architectures) and `core/src/irq.rs`;
QEMU tests are the boots of `scripts/qemu-irq-test.sh` and
`scripts/qemu-test.sh`, run per architecture by `just qemu-test ARCH`.

- **IRQ-1 Dispatch by line.** Every interrupt is identified by its line and
  handled by the source registered for it; each claimed line is ended exactly
  once, after its handler. A spurious interrupt (8259 line 7 or 15 without
  its in-service bit, GIC INTID 1020-1023, or an interrupt exception with
  nothing to claim) is counted and gets no end-of-interrupt, except that a
  spurious line 15 ends the cascade line on the master. A line nothing is
  registered for is ended, masked at the controller, counted, and logged
  once: left alone, a level-triggered line would be raised again forever and
  hang the boot. One `service_irqs` call claims at most 32 interrupts.
  - Host: `interrupts_are_dispatched_by_line`, `one_service_call_is_bounded`,
    `the_table_routes_lines_and_counts_them`, `the_table_is_bounded`,
    `pic_spurious_lines_get_no_end_of_interrupt`,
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
- **IRQ-4 Counters.** `/proc/interrupts` shows a count per registered line,
  the spurious and unknown counts, and the bytes the console handler
  received and dropped.
  - Host: `proc_interrupts_reports_the_counters`,
    `the_report_lists_every_counter`.
  - QEMU: `irq-wake`, `irq-masked` (both print the file before and after).
- **IRQ-5 Preemption.** A thread that never traps of its own accord loses
  the CPU when its 10 ms time slice is over, and not before. A slice belongs
  to a thread: it carries on across interrupts and ends when the thread is
  preempted, blocks or exits, or when another thread gets the CPU.
  - Host: `a_spinning_thread_is_preempted_by_the_tick`,
    `any_interrupt_from_user_mode_can_end_a_time_slice`,
    `time_blocked_does_not_count_against_the_slice`.
  - QEMU: `selftest` ("a spinning process is preempted").

### Limitations

- Interrupts are not taken in kernel mode. A long syscall delays every
  interrupt until the next return to user mode or idle wait; latency is
  bounded by the longest kernel path, not by the tick.
- One CPU. No APIC or I/O APIC on x86_64, no GICv3 on aarch64, no
  message-signalled interrupts.
- Two sources only. Device interrupt numbers are compiled in, not read from
  the device tree or ACPI.
- On x86_64 a vector that is not an 8259 line (48 and above) is counted as
  unknown when it arrives from user mode but is treated as a kernel fault
  when it arrives during the idle wait. No device of the `pc` machine
  without an APIC raises one.
- The register sequences of the machine layer (8259 in-service read, slave
  EOI and cascade unmask, the GIC priority, target and configuration
  writes) have no host test; the QEMU boots cover only the paths a normal
  boot takes.
- The UART FIFOs are left as the machine set them (off under QEMU), so the
  console interrupts up to once per byte (in the QEMU test, 28 bytes took 27
  interrupts on x86_64 and between 6 and 28 on aarch64, where the handler
  picks up bytes that arrive while it drains). Turning a FIFO on resets it,
  which would drop input that arrived before the kernel started.
- Console input that overflows the tty and the ring is dropped, not
  flow-controlled.
- There is no polling fallback for the console: with `mos.console_irq=off`
  there is no console input.
- On aarch64 the tick is re-armed relative to the time the interrupt is
  handled, so the tick rate falls slightly short of 1000 Hz (2863 ticks in
  3003 ms in one measured run). Time itself comes from the counter and does
  not drift.
- The spurious-interrupt path is covered by host tests of the decision
  logic only; QEMU does not produce spurious interrupts on demand. The
  unknown-line path was exercised once by hand on both architectures (RTC
  line 8 on x86_64, a software-generated interrupt on aarch64) and is not an
  automated QEMU test.

## Testing

`just gate` runs the whole gate locally: `check` (rustfmt, clippy with
warnings as errors for the host and both bare-metal targets, shellcheck),
`test` (host unit tests), `coverage` (line coverage of the host tests against
a floor that only goes up) and `qemu-test` for both architectures. GitHub
Actions runs all of it except the QEMU boots; see `README.md`.

## Other limitations

- Everything runs as root; permission bits are stored and reported but not
  enforced.
- Boot entropy comes from the cycle counter and the wall clock; it varies
  `AT_RANDOM` and is not fit for keys.
- CPU time is not accounted per task: the CPU-time clocks follow the
  monotonic clock.
- Networking is loopback only; the root filesystem is a tmpfs unpacked from
  the initramfs.
