//! Interrupt dispatch: which source an interrupt line belongs to, the
//! per-line counters, the console receive ring, and the decisions about the
//! two interrupt controllers that do not need a register access.
//!
//! # Model
//!
//! The kernel runs with interrupts masked. One arrives either while a thread
//! is in user mode or while the machine idles; the machine loop then calls
//! [`Kernel::service_irqs`](crate::kernel::Kernel::service_irqs), which
//! claims every pending interrupt from the controller
//! ([`Hal::irq_claim`](crate::hal::Hal::irq_claim)), looks its line up in
//! the [`Table`], runs the source's handler and ends it
//! ([`Hal::irq_end`](crate::hal::Hal::irq_end)). Handlers therefore never
//! nest and never interrupt kernel code.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// What the interrupt controller handed over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Raised {
    /// this line is in service and must be ended once handled
    Line(u32),
    /// the controller raised an interrupt and then had none to show (8259
    /// IRQ 7 or 15 without an in-service bit): nothing to end
    Spurious,
}

/// The sources the kernel has handlers for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// the scheduler tick
    Timer,
    /// the console UART's receiver
    Console,
}

impl Source {
    /// The name shown in `/proc/interrupts`.
    pub fn name(self) -> &'static str {
        match self {
            Source::Timer => "timer",
            Source::Console => "uart",
        }
    }
}

/// The lines of the built-in sources, as the machine's interrupt controller
/// numbers them (8259 line numbers on x86_64, GIC INTIDs on aarch64).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lines {
    /// the scheduler tick
    pub timer: u32,
    /// the console UART
    pub console: u32,
}

/// Most lines the table holds.
pub const MAX_LINES: usize = 8;
/// Most interrupts one call of `service_irqs` claims; the rest stay pending
/// at the controller and are taken on the next entry.
pub const MAX_PER_SERVICE: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    line: u32,
    source: Source,
    count: u64,
}

/// The dispatch table: line number to source, with a count per line and
/// the counts of what matched no line.
#[derive(Debug, Default)]
pub struct Table {
    entries: Vec<Entry>,
    /// interrupts the controller raised without a line to show
    pub spurious: u64,
    /// interrupts on lines nothing is registered for
    pub unknown: u64,
    /// the unregistered lines seen so far (each is logged and masked once)
    seen_unknown: Vec<u32>,
}

impl Table {
    /// Route `line` to `source`. `false` if the line is taken or the table
    /// is full.
    pub fn register(&mut self, line: u32, source: Source) -> bool {
        if self.entries.len() >= MAX_LINES || self.entries.iter().any(|e| e.line == line) {
            return false;
        }
        self.entries.push(Entry { line, source, count: 0 });
        true
    }

    /// Count an interrupt on `line` and say whose it is; `None` for a line
    /// nothing is registered for (counted as unknown).
    pub fn dispatch(&mut self, line: u32) -> Option<Source> {
        match self.entries.iter_mut().find(|e| e.line == line) {
            Some(e) => {
                e.count += 1;
                Some(e.source)
            }
            None => {
                self.unknown += 1;
                None
            }
        }
    }

    /// Remember an unregistered line; `true` the first time it is seen
    /// (the lines remembered are bounded: beyond that every one is "new").
    pub fn first_unknown(&mut self, line: u32) -> bool {
        if self.seen_unknown.contains(&line) {
            return false;
        }
        if self.seen_unknown.len() < 4 * MAX_LINES {
            self.seen_unknown.push(line);
        }
        true
    }

    /// Interrupts counted for `source` so far.
    pub fn count(&self, source: Source) -> u64 {
        self.entries.iter().filter(|e| e.source == source).map(|e| e.count).sum()
    }

    /// The text of `/proc/interrupts`: a line per registered source, then
    /// the spurious and unknown counts and the console receive totals.
    pub fn report(&self, rx: &Ring) -> String {
        let mut out = String::from("           CPU0\n");
        let mut row = |label: &str, count: u64, name: &str| out.push_str(&format!("{label:>3}: {count:>10}  {name}\n"));
        for e in &self.entries {
            row(&format!("{}", e.line), e.count, e.source.name());
        }
        row("SPU", self.spurious, "spurious");
        row("UNK", self.unknown, "unknown");
        row("RXB", rx.received, "uart bytes received");
        row("RXD", rx.dropped, "uart bytes dropped");
        out
    }
}

/// Capacity of the console receive ring.
pub const RING_SIZE: usize = 1024;

/// The console receive ring: bytes the interrupt handler took out of the
/// UART, waiting for the terminal's line discipline. It is bounded and
/// never blocks: when it is full a byte is dropped and counted.
#[derive(Debug)]
pub struct Ring {
    buf: [u8; RING_SIZE],
    head: usize,
    len: usize,
    /// bytes taken from the UART, dropped ones included
    pub received: u64,
    /// bytes dropped because the ring was full
    pub dropped: u64,
}

impl Default for Ring {
    fn default() -> Self {
        Ring { buf: [0; RING_SIZE], head: 0, len: 0, received: 0, dropped: 0 }
    }
}

impl Ring {
    /// Store a received byte; `false` if it was dropped.
    pub fn push(&mut self, b: u8) -> bool {
        self.received += 1;
        if self.is_full() {
            self.dropped += 1;
            return false;
        }
        self.buf[(self.head + self.len) % RING_SIZE] = b;
        self.len += 1;
        true
    }

    /// The oldest stored byte.
    pub fn pop(&mut self) -> Option<u8> {
        if self.len == 0 {
            return None;
        }
        let b = self.buf[self.head];
        self.head = (self.head + 1) % RING_SIZE;
        self.len -= 1;
        Some(b)
    }

    /// Discard what is stored (a terminal flush); the totals keep counting.
    pub fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }

    /// Bytes stored.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Nothing stored.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// No room: the next byte would be dropped.
    pub fn is_full(&self) -> bool {
        self.len == RING_SIZE
    }
}

/// The pair of cascaded 8259 interrupt controllers of the PC: lines 0 to 7
/// on the master, 8 to 15 on the slave, which hangs off master line 2.
pub mod pic {
    /// The master line the slave controller is cascaded on.
    pub const CASCADE: u32 = 2;
    /// "Specific end of interrupt" for the chip's line `n` is `EOI | n`.
    pub const EOI: u8 = 0x60;

    /// True when `line` was raised although it is not in service: the
    /// controller's answer to a request that went away before the CPU
    /// acknowledged it. `isr` holds the in-service bits of both chips
    /// (slave in the high byte). Only the lowest-priority line of each chip
    /// (7 and 15) can be spurious.
    pub fn is_spurious(line: u32, isr: u16) -> bool {
        (line == 7 || line == 15) && isr & (1 << line) == 0
    }

    /// The end-of-interrupt commands for a serviced `line`, as `(slave,
    /// master)`: a slave line also ends the cascade line on the master.
    pub fn eoi(line: u32) -> (Option<u8>, Option<u8>) {
        match line {
            0..=7 => (None, Some(EOI | line as u8)),
            8..=15 => (Some(EOI | (line - 8) as u8), Some(EOI | CASCADE as u8)),
            _ => (None, None),
        }
    }

    /// The command for the master after a spurious `line`: none for line 7
    /// (no in-service bit was set anywhere), but for line 15 the master did
    /// put its cascade line in service and must be told that ended.
    pub fn spurious_eoi(line: u32) -> Option<u8> {
        (line == 15).then_some(EOI | CASCADE as u8)
    }

    /// The mask register `(is_slave, bit)` that holds `line`.
    pub fn mask_bit(line: u32) -> Option<(bool, u8)> {
        match line {
            0..=7 => Some((false, 1 << line)),
            8..=15 => Some((true, 1 << (line - 8))),
            _ => None,
        }
    }
}

/// The ARM generic interrupt controller, version 2.
pub mod gic {
    /// INTIDs from here up are special: 1023 is "no pending interrupt".
    pub const SPECIAL: u32 = 1020;

    /// The interrupt an acknowledge-register value names. `None` for the
    /// special INTIDs: nothing was acknowledged, so nothing may be ended.
    pub fn intid(iar: u32) -> Option<u32> {
        let id = iar & 0x3ff;
        (id < SPECIAL).then_some(id)
    }

    /// Where a line's bit lives in the banks of one-bit-per-interrupt
    /// registers (enable, disable): `(register index, bit mask)`.
    pub fn bit(line: u32) -> Option<(u64, u32)> {
        (line < SPECIAL).then(|| ((line / 32) as u64, 1 << (line % 32)))
    }

    /// Where a line's byte lives in the banks of one-byte-per-interrupt
    /// registers (priority, target): `(register index, shift)`.
    pub fn byte(line: u32) -> Option<(u64, u32)> {
        (line < SPECIAL).then(|| ((line / 4) as u64, (line % 4) * 8))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_routes_lines_and_counts_them() {
        let mut t = Table::default();
        assert!(t.register(27, Source::Timer));
        assert!(t.register(33, Source::Console));
        assert!(!t.register(33, Source::Timer), "a line has one source");
        assert_eq!(t.dispatch(27), Some(Source::Timer));
        assert_eq!(t.dispatch(27), Some(Source::Timer));
        assert_eq!(t.dispatch(33), Some(Source::Console));
        assert_eq!(t.dispatch(40), None);
        assert_eq!((t.count(Source::Timer), t.count(Source::Console), t.unknown, t.spurious), (2, 1, 1, 0));
        assert!(t.first_unknown(40));
        assert!(!t.first_unknown(40), "an unknown line is new once");
        assert!(t.first_unknown(41));
    }

    #[test]
    fn the_table_is_bounded() {
        let mut t = Table::default();
        for line in 0..MAX_LINES as u32 {
            assert!(t.register(line, Source::Timer));
        }
        assert!(!t.register(100, Source::Timer), "full");
        // the memory of unknown lines is bounded too: past it, each is new
        for line in 0..4 * MAX_LINES as u32 {
            assert!(t.first_unknown(1000 + line));
        }
        assert!(t.first_unknown(5000));
        assert!(t.first_unknown(5000));
    }

    #[test]
    fn the_report_lists_every_counter() {
        let mut t = Table::default();
        t.register(0, Source::Timer);
        t.register(4, Source::Console);
        for _ in 0..1234 {
            t.dispatch(0);
        }
        t.dispatch(4);
        t.dispatch(9);
        t.spurious = 2;
        let mut rx = Ring::default();
        rx.push(b'a');
        let text = t.report(&rx);
        let want = "           CPU0\n  0:       1234  timer\n  4:          1  uart\nSPU:          2  spurious\nUNK:          1  unknown\nRXB:          1  uart bytes received\nRXD:          0  uart bytes dropped\n";
        assert_eq!(text, want);
        assert_eq!((Source::Timer.name(), Source::Console.name()), ("timer", "uart"));
    }

    #[test]
    fn the_ring_is_first_in_first_out_and_wraps() {
        let mut r = Ring::default();
        assert!(r.is_empty());
        assert_eq!(r.pop(), None);
        // several times around the buffer
        for round in 0..5u32 {
            for i in 0..700u32 {
                assert!(r.push((round * 7 + i) as u8));
            }
            assert_eq!(r.len(), 700);
            for i in 0..700u32 {
                assert_eq!(r.pop(), Some((round * 7 + i) as u8));
            }
            assert!(r.is_empty());
        }
        assert_eq!((r.received, r.dropped), (3500, 0));
    }

    #[test]
    fn a_full_ring_drops_and_counts() {
        let mut r = Ring::default();
        for i in 0..RING_SIZE {
            assert!(r.push(i as u8));
        }
        assert!(r.is_full());
        assert!(!r.push(0xee), "full: dropped, not blocked");
        assert!(!r.push(0xef));
        assert_eq!((r.len(), r.received, r.dropped), (RING_SIZE, RING_SIZE as u64 + 2, 2));
        // what was stored is intact and in order; room is usable again
        assert_eq!(r.pop(), Some(0));
        assert!(r.push(0x55));
        for i in 1..RING_SIZE {
            assert_eq!(r.pop(), Some(i as u8));
        }
        assert_eq!(r.pop(), Some(0x55));
        assert_eq!(r.pop(), None);
        // a flush discards what is stored and leaves the totals alone
        r.push(1);
        r.push(2);
        r.clear();
        assert!(r.is_empty());
        assert_eq!(r.pop(), None);
        assert_eq!((r.received, r.dropped), (RING_SIZE as u64 + 5, 2));
        assert!(r.push(3));
        assert_eq!(r.pop(), Some(3));
    }

    #[test]
    fn pic_spurious_lines_get_no_end_of_interrupt() {
        // IRQ 7 raised with its in-service bit clear: spurious, no EOI at all
        assert!(pic::is_spurious(7, 0x0000));
        assert_eq!(pic::spurious_eoi(7), None);
        // a real IRQ 7 (parallel port) has the bit set
        assert!(!pic::is_spurious(7, 0x0080));
        // IRQ 15: the slave's in-service bit decides; the master's cascade
        // line is in service either way and is ended
        assert!(pic::is_spurious(15, 0x0004));
        assert_eq!(pic::spurious_eoi(15), Some(0x62));
        assert!(!pic::is_spurious(15, 0x8004));
        // no other line can be spurious, whatever the register says
        for line in (0..16).filter(|l| *l != 7 && *l != 15) {
            assert!(!pic::is_spurious(line, 0));
        }
        assert!(!pic::is_spurious(200, 0));
    }

    #[test]
    fn pic_lines_are_ended_specifically() {
        assert_eq!(pic::eoi(0), (None, Some(0x60)));
        assert_eq!(pic::eoi(4), (None, Some(0x64)));
        assert_eq!(pic::eoi(8), (Some(0x60), Some(0x62)));
        assert_eq!(pic::eoi(14), (Some(0x66), Some(0x62)));
        assert_eq!(pic::eoi(16), (None, None), "not a PIC line");
        assert_eq!(pic::mask_bit(4), Some((false, 0x10)));
        assert_eq!(pic::mask_bit(10), Some((true, 0x04)));
        assert_eq!(pic::mask_bit(48), None);
    }

    #[test]
    fn gic_special_intids_are_not_interrupts() {
        assert_eq!(gic::intid(27), Some(27));
        assert_eq!(gic::intid(33), Some(33));
        // the CPU id of a software-generated interrupt sits above the INTID
        assert_eq!(gic::intid(1 << 10 | 5), Some(5));
        assert_eq!(gic::intid(1019), Some(1019));
        for special in 1020..=1023 {
            assert_eq!(gic::intid(special), None, "nothing to end");
        }
        assert_eq!(gic::bit(27), Some((0, 1 << 27)));
        assert_eq!(gic::bit(33), Some((1, 1 << 1)));
        assert_eq!(gic::bit(1023), None);
        assert_eq!(gic::byte(27), Some((6, 24)));
        assert_eq!(gic::byte(33), Some((8, 8)));
        assert_eq!(gic::byte(1020), None);
    }
}
