//! Interrupt dispatch and the console receive path, on the fake machine.

use super::*;
use crate::hal::Hal;
use crate::irq::{self, Raised, Source};
use crate::testutil::FAKE_LINES;

fn pollfd(fd: u32, events: u16) -> Vec<u8> {
    [fd.to_le_bytes().to_vec(), events.to_le_bytes().to_vec(), vec![0, 0]].concat()
}

/// IRQ-3: nothing but the console interrupt moves bytes out of the UART. A
/// reader stays blocked through any number of scheduler passes and timer
/// ticks while bytes sit in the UART, and wakes when the interrupt comes.
fn a_blocked_console_read_wakes_on_the_interrupt_not_on_a_tick<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    assert!(sim.k.hal.console_irq && sim.k.hal.enabled.contains(&FAKE_LINES.console), "boot enables the receive interrupt");
    let buf = sim.alloc(1, 64);
    assert_eq!(sim.try_sys(1, Sys::Read, &[0, buf, 64]), None);
    // bytes arrive but the interrupt is not delivered yet
    sim.k.hal.input.extend(b"hi\n");
    for _ in 0..50 {
        sim.k.hal.pending.push_back(Raised::Line(FAKE_LINES.timer));
        sim.k.service_irqs(false);
        sim.advance(1_000_000);
    }
    assert!(sim.blocked(1), "timer ticks and scheduler passes do not poll the UART");
    assert_eq!(sim.k.hal.input.len(), 3, "the bytes are still in the UART");
    assert_eq!((sim.k.irqs.count(Source::Timer), sim.k.irqs.count(Source::Console)), (50, 0));
    // the UART's interrupt
    sim.k.hal.pending.push_back(Raised::Line(FAKE_LINES.console));
    sim.k.service_irqs(false);
    assert_eq!(sim.woke(1), 3);
    assert_eq!(sim.get(1, buf, 3), b"hi\n");
    assert!(sim.k.hal.input.is_empty(), "the handler emptied the UART");
    assert_eq!(sim.k.irqs.count(Source::Console), 1);
    assert_eq!(sim.k.hal.ended.iter().filter(|&&l| l == FAKE_LINES.console).count(), 1, "ended once");
    assert_eq!((sim.k.console_rx.received, sim.k.console_rx.dropped), (3, 0));
    assert!(sim.console().ends_with("hi\r\n"), "echo: {:?}", sim.console());
}

/// IRQ-3: `ppoll` and `epoll_pwait` on the console wake the same way.
fn poll_and_epoll_on_the_console_wake_on_the_interrupt<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let set = sim.put(1, &pollfd(0, abi::POLLIN));
    assert_eq!(sim.try_sys(1, Sys::Ppoll, &[set, 1, 0, 0, 8]), None);
    sim.k.hal.input.extend(b"a\n");
    sim.advance(5_000_000);
    assert!(sim.blocked(1), "no interrupt, no input");
    sim.k.hal.pending.push_back(Raised::Line(FAKE_LINES.console));
    sim.k.service_irqs(false);
    assert_eq!(sim.woke(1), 1);
    assert_eq!(u16::from_le_bytes(sim.get(1, set + 6, 2).try_into().unwrap()), abi::POLLIN);
    assert_eq!(sim.read(1, 0, 8).unwrap(), b"a\n");

    let ep = sim.sys(1, Sys::EpollCreate1, &[0]) as u64;
    let mut event = vec![0u8; 16];
    event[..4].copy_from_slice(&1u32.to_le_bytes());
    let ev = sim.put(1, &event);
    assert_eq!(sim.sys(1, Sys::EpollCtl, &[ep, abi::EPOLL_CTL_ADD, 0, ev]), 0);
    let out = sim.alloc(1, 64);
    assert_eq!(sim.try_sys(1, Sys::EpollPwait, &[ep, out, 4, u64::MAX, 0]), None);
    sim.type_keys(b"b");
    assert!(sim.blocked(1), "canonical mode: not readable before the line ends");
    sim.type_keys(b"\n");
    assert_eq!(sim.woke(1), 1);
    assert_eq!(sim.read(1, 0, 8).unwrap(), b"b\n");
    assert_eq!(sim.k.irqs.count(Source::Console), 3);
}

/// IRQ-1: lines are dispatched by number; a spurious interrupt is counted
/// and not ended; an unknown line is ended, masked, counted and logged once.
fn interrupts_are_dispatched_by_line<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let (timer, console) = (FAKE_LINES.timer, FAKE_LINES.console);
    sim.k.hal.irq_set_enabled(77, true);
    sim.k.hal.input.extend(b"x\n");
    sim.k.hal.pending.extend([Raised::Line(timer), Raised::Spurious, Raised::Line(77), Raised::Line(console), Raised::Line(77), Raised::Line(timer)]);
    sim.k.service_irqs(true);
    assert!(sim.k.hal.pending.is_empty());
    assert_eq!(sim.k.hal.ended, [timer, 77, console, 77, timer], "every claimed line is ended, in order; the spurious one is not");
    let t = &sim.k.irqs;
    assert_eq!((t.count(Source::Timer), t.count(Source::Console), t.spurious, t.unknown), (2, 1, 1, 2));
    assert!(!sim.k.hal.enabled.contains(&77), "the unknown line is masked");
    assert!(sim.k.hal.enabled.contains(&timer) && sim.k.hal.enabled.contains(&console));
    assert_eq!(sim.console().matches("[mos] irq 77: no handler, line masked").count(), 1, "logged once: {:?}", sim.console());
    assert_eq!(sim.read(1, 0, 8).unwrap(), b"x\n");
    // an interrupt exception with nothing to claim is spurious (GIC 1023);
    // an idle wait that ends with nothing pending is not
    sim.k.service_irqs(true);
    assert_eq!(sim.k.irqs.spurious, 2);
    sim.k.service_irqs(false);
    assert_eq!(sim.k.irqs.spurious, 2);
    assert_eq!(sim.k.hal.ended.len(), 5);
}

/// IRQ-1: one call handles a bounded number of interrupts; the rest stay
/// pending at the controller for the next call.
fn one_service_call_is_bounded<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let n = irq::MAX_PER_SERVICE + 5;
    sim.k.hal.pending.extend(core::iter::repeat_n(Raised::Line(FAKE_LINES.timer), n));
    sim.k.service_irqs(true);
    assert_eq!(sim.k.hal.pending.len(), 5);
    assert_eq!(sim.k.irqs.count(Source::Timer), irq::MAX_PER_SERVICE as u64);
    sim.k.service_irqs(true);
    assert_eq!((sim.k.hal.pending.len(), sim.k.irqs.count(Source::Timer)), (0, n as u64));
    assert_eq!(sim.k.irqs.spurious, 0);
}

/// IRQ-2: when nobody reads, the terminal fills, then the ring; after that
/// bytes are dropped and counted, and the UART is still emptied every time.
/// Reading makes room and the ring's contents follow in order.
fn console_overflow_drops_and_counts<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    // raw mode without echo, so every byte is input and nothing else happens
    let tio = sim.alloc(1, 64);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[0, abi::TCGETS, tio]), 0);
    let mut raw = sim.get(1, tio, 36);
    let lflag = u32::from_le_bytes(raw[12..16].try_into().unwrap());
    raw[12..16].copy_from_slice(&(lflag & !0o13).to_le_bytes());
    // no input translation either (ICRNL)
    raw[..4].copy_from_slice(&0u32.to_le_bytes());
    let new = sim.put(1, &raw);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[0, abi::TCSETS, new]), 0);
    const TTY: usize = 65536;
    let stream = |i: usize| (i % 251) as u8;
    let total = TTY + irq::RING_SIZE + 100;
    let all: Vec<u8> = (0..total).map(stream).collect();
    for chunk in all.chunks(4096) {
        sim.type_keys(chunk);
        assert!(sim.k.hal.input.is_empty(), "the UART is emptied whatever happens to the bytes");
    }
    assert_eq!((sim.k.console_rx.len(), sim.k.tty.pending()), (irq::RING_SIZE, TTY));
    assert_eq!((sim.k.console_rx.received, sim.k.console_rx.dropped), (total as u64, 100));
    let report = String::from_utf8(sim.slurp(1, "/proc/interrupts")).unwrap();
    assert!(report.contains(&format!("RXB: {total:>10}  uart bytes received\nRXD: {:>10}  uart bytes dropped\n", 100)), "{report}");
    // everything that was not dropped comes out, in order
    let mut got = Vec::new();
    let page = sim.alloc(1, 4096);
    while got.len() < TTY + irq::RING_SIZE {
        let n = sim.sys(1, Sys::Read, &[0, page, 4096]);
        assert!(n > 0);
        got.extend(sim.get(1, page, n as usize));
    }
    assert!(got.iter().enumerate().all(|(i, &b)| b == stream(i)));
    assert_eq!(got.len(), TTY + irq::RING_SIZE);
    assert!(sim.k.console_rx.is_empty());
    let buf = sim.alloc(1, 8);
    assert_eq!(sim.try_sys(1, Sys::Read, &[0, buf, 8]), None, "nothing left");
}

/// IRQ-4: `/proc/interrupts` shows a count per line.
fn proc_interrupts_reports_the_counters<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    sim.type_keys(b"one\n");
    sim.type_keys(b"two\n");
    sim.k.hal.pending.extend([Raised::Line(FAKE_LINES.timer), Raised::Line(9), Raised::Spurious]);
    sim.k.service_irqs(true);
    let text = String::from_utf8(sim.slurp(1, "/proc/interrupts")).unwrap();
    let want = format!(
        "           CPU0\n{:>3}: {:>10}  timer\n{:>3}: {:>10}  uart\nSPU: {:>10}  spurious\nUNK: {:>10}  unknown\nRXB: {:>10}  uart bytes received\nRXD: {:>10}  uart bytes dropped\n",
        FAKE_LINES.timer, 1, FAKE_LINES.console, 2, 1, 1, 8, 0
    );
    assert_eq!(text, want);
}

/// The negative control of the QEMU test: with `mos.console_irq=off` the
/// UART never interrupts, and since nothing polls it, input never arrives.
fn without_the_console_interrupt_there_is_no_input<F: TestFrame>() {
    let mut sim = Sim::<F>::boot_with("init=/bin/init mos.console_irq=off");
    assert!(!sim.k.hal.console_irq && !sim.k.hal.enabled.contains(&FAKE_LINES.console));
    assert!(sim.console().contains("[mos] console: receive interrupt left disabled"), "{:?}", sim.console());
    let buf = sim.alloc(1, 64);
    assert_eq!(sim.try_sys(1, Sys::Read, &[0, buf, 64]), None);
    sim.type_keys(b"never\n");
    for _ in 0..20 {
        sim.k.hal.pending.push_back(Raised::Line(FAKE_LINES.timer));
        sim.k.service_irqs(false);
        sim.advance(1_000_000);
    }
    assert!(sim.blocked(1));
    assert_eq!((sim.k.irqs.count(Source::Console), sim.k.irqs.count(Source::Timer), sim.k.hal.input.len()), (0, 20, 6));
}

/// IRQ-5: preemption follows the clock, whichever line interrupted: a thread
/// interrupted before its slice is used up continues ahead of the others,
/// one interrupted after it goes behind them.
fn any_interrupt_from_user_mode_can_end_a_time_slice<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let c = sim.fork(1);
    let order = |sim: &Sim<F>| sim.k.runq.iter().copied().collect::<Vec<_>>();
    let irq = |sim: &mut Sim<F>, tid: Pid, line: u32| {
        sim.k.hal.pending.push_back(Raised::Line(line));
        sim.k.service_irqs(true);
        sim.k.threads.get_mut(&tid).unwrap().frame.set_irq();
        sim.k.handle_trap(tid);
    };
    // both are in user mode with fresh slices; the child is interrupted
    // first, so that it is in the queue when thread 1's turn is decided
    sim.pump();
    irq(&mut sim, c, FAKE_LINES.timer);
    irq(&mut sim, 1, FAKE_LINES.console);
    assert_eq!(order(&sim), [1, c], "slice not used up: it continues first");
    sim.pump();
    sim.k.hal.now += 20_000_000;
    irq(&mut sim, c, FAKE_LINES.timer);
    irq(&mut sim, 1, FAKE_LINES.console);
    assert_eq!(order(&sim), [c, 1], "slice over: it goes to the back");
}

/// IRQ-5: time a thread spends blocked is not part of its slice. Waking
/// after a long sleep it is not preempted by the first tick.
fn time_blocked_does_not_count_against_the_slice<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let c = sim.fork(1);
    let sleep = |sim: &mut Sim<F>, tid: Pid, ns: u64| {
        let ts = sim.put(tid, &[0u64.to_le_bytes(), ns.to_le_bytes()].concat());
        assert_eq!(sim.try_sys(tid, Sys::ClockNanosleep, &[1, 0, ts, 0]), None);
    };
    let tick = |sim: &mut Sim<F>, tid: Pid| {
        sim.k.hal.now += 1_000_000;
        sim.k.hal.pending.push_back(Raised::Line(FAKE_LINES.timer));
        sim.k.service_irqs(true);
        sim.k.threads.get_mut(&tid).unwrap().frame.set_irq();
        sim.k.handle_trap(tid);
    };
    sleep(&mut sim, c, 60_000_000);
    // thread 1 runs alone for a tick, so the slice is its own, then sleeps
    tick(&mut sim, 1);
    assert_eq!(sim.k.schedule(), Next::Run(1));
    sleep(&mut sim, 1, 55_000_000);
    assert_eq!(sim.k.schedule(), Next::Idle);
    // both wake; thread 1 runs first and is interrupted a millisecond later
    sim.k.hal.now += 61_000_000;
    assert_eq!(sim.k.schedule(), Next::Run(1));
    tick(&mut sim, 1);
    assert_eq!(sim.k.runq.iter().copied().collect::<Vec<_>>(), [1, c], "1 ms into a new slice: not preempted");
}

/// IRQ-2: `TCSETSF` discards unread input, the part still in the ring
/// included, so that stale bytes are not delivered after the flush.
fn a_terminal_flush_discards_the_ring_too<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let tio = sim.alloc(1, 64);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[0, abi::TCGETS, tio]), 0);
    let mut raw = sim.get(1, tio, 36);
    let lflag = u32::from_le_bytes(raw[12..16].try_into().unwrap());
    raw[12..16].copy_from_slice(&(lflag & !0o13).to_le_bytes());
    let new = sim.put(1, &raw);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[0, abi::TCSETS, new]), 0);
    // fill the terminal and put 500 more bytes in the ring
    let old = vec![b'o'; 65536 + 500];
    for chunk in old.chunks(4096) {
        sim.type_keys(chunk);
    }
    assert_eq!((sim.k.console_rx.len(), sim.k.tty.pending()), (500, 65536));
    assert_eq!(sim.sys(1, Sys::Ioctl, &[0, abi::TCSETSF, new]), 0);
    assert_eq!((sim.k.console_rx.len(), sim.k.tty.pending()), (0, 0));
    assert_eq!(sim.k.console_rx.dropped, 0, "discarded on request, not dropped");
    let buf = sim.alloc(1, 8);
    assert_eq!(sim.try_sys(1, Sys::Read, &[0, buf, 8]), None, "nothing to read after the flush");
    sim.type_keys(b"n");
    assert_eq!(sim.woke(1), 1);
    assert_eq!(sim.get(1, buf, 1), b"n", "the new byte, not a stale one");
}

/// IRQ-5: a thread that never traps of its own accord loses the CPU when
/// its time slice is over, with the tick arriving every millisecond. (The
/// slice must not start again each time the thread is resumed after a tick.)
fn a_spinning_thread_is_preempted_by_the_tick<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let c = sim.fork(1);
    // thread 1 sleeps for 30 ms; the child spins in user mode
    let ts = sim.put(1, &[0u64.to_le_bytes(), 30_000_000u64.to_le_bytes()].concat());
    assert_eq!(sim.try_sys(1, Sys::ClockNanosleep, &[1, 0, ts, 0]), None);
    // the machine loop: whoever runs is interrupted by the tick 1 ms later
    let tick = |sim: &mut Sim<F>, tid: Pid| {
        sim.k.hal.now += 1_000_000;
        sim.k.hal.pending.push_back(Raised::Line(FAKE_LINES.timer));
        sim.k.service_irqs(true);
        sim.k.threads.get_mut(&tid).unwrap().frame.set_irq();
        sim.k.handle_trap(tid);
    };
    tick(&mut sim, c);
    let mut ticks = 1;
    loop {
        match sim.k.schedule() {
            Next::Run(1) => break,
            Next::Run(tid) => {
                assert_eq!(tid, c);
                tick(&mut sim, tid);
                ticks += 1;
                assert!(ticks < 200, "the sleeper never got the CPU back from the spinning thread");
            }
            other => panic!("{other:?}"),
        }
    }
    // woken at 30 ms, it runs when the spinner's 10 ms slice ends
    assert!((30..=40).contains(&ticks), "{ticks}");
    assert_eq!(sim.ret(1), Some(0));
}

both_arches!(
    a_blocked_console_read_wakes_on_the_interrupt_not_on_a_tick,
    poll_and_epoll_on_the_console_wake_on_the_interrupt,
    interrupts_are_dispatched_by_line,
    one_service_call_is_bounded,
    console_overflow_drops_and_counts,
    proc_interrupts_reports_the_counters,
    without_the_console_interrupt_there_is_no_input,
    any_interrupt_from_user_mode_can_end_a_time_slice,
    time_blocked_does_not_count_against_the_slice,
    a_terminal_flush_discards_the_ring_too,
    a_spinning_thread_is_preempted_by_the_tick,
);
