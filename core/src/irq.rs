//! Interrupts: the one registry of handlers, the irq domains that turn a
//! firmware description into a controller line, the console receive ring,
//! and the decisions about the two interrupt controllers that do not need a
//! register access.
//!
//! # Model
//!
//! The kernel runs with interrupts masked. One arrives either while a thread
//! is in user mode or while the machine idles; the machine loop then calls
//! [`Kernel::service_irqs`](crate::kernel::Kernel::service_irqs), which
//! claims every pending interrupt from the controller
//! ([`IrqChip::irq_claim`](crate::hal::IrqChip::irq_claim)), runs the handler
//! registered for its line in the [`Table`] and ends it
//! ([`IrqChip::irq_end`](crate::hal::IrqChip::irq_end)). Handlers therefore
//! never nest and never interrupt kernel code.
//!
//! # Registration
//!
//! Whoever wants an interrupt asks for it: the firmware's specifier
//! ([`IrqSpec`](crate::hal::IrqSpec)) is translated to a [`Line`] by the
//! controller's irq domain
//! ([`IrqChip::irq_resolve`](crate::hal::IrqChip::irq_resolve), built from
//! [`domain`]), the line's trigger mode is programmed
//! ([`IrqChip::irq_configure`](crate::hal::IrqChip::irq_configure)), and a
//! handler is registered with [`Table::request`], which returns the
//! [`IrqId`] that names the registration from then on. The scheduler tick
//! and the console UART are the first two registrants; device drivers come
//! through the driver model
//! ([`BindCx::request_irq`](crate::dev::BindCx::request_irq)), which uses the
//! same table through [`Registrar`]. A line has one handler: a second
//! request for it is refused ([`IrqError::Busy`]).
//!
//! # What a handler may do
//!
//! A handler runs on the kernel stack with interrupts masked, between two
//! kernel paths, never inside one. It must be short: make the device
//! withdraw its request (empty the UART, acknowledge the virtio interrupt
//! status), note what happened, and return. On a level-triggered line that
//! is not optional: the controller's end-of-interrupt follows the handler,
//! and a device still asking would be raised again at once. Work that takes
//! time is left to the task that waits for it: [`IrqReturn::Wake`] makes
//! every blocked system call run again.

use alloc::boxed::Box;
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

/// How a device asks for attention on its line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// a transition is the request; the controller latches it
    Edge,
    /// the line is held active for as long as the device wants service: the
    /// handler must make the device release it before the interrupt is ended
    Level,
}

impl Trigger {
    /// The word shown in `/proc/interrupts`.
    pub fn name(self) -> &'static str {
        match self {
            Trigger::Edge => "edge",
            Trigger::Level => "level",
        }
    }
}

/// An input of the machine's interrupt controller: its number there (an
/// 8259 line on x86_64, a GIC INTID on aarch64) and its trigger mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Line {
    /// the controller's number for the line
    pub number: u32,
    /// how the line is triggered
    pub trigger: Trigger,
}

/// Why an interrupt could not be resolved, configured or registered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqError {
    /// the specifier is addressed to another controller than this domain's
    NoDomain,
    /// the specifier's cells do not name a line of the controller
    BadSpec,
    /// the controller cannot give that line the trigger mode asked for
    BadTrigger,
    /// the line already has a handler: lines are not shared
    Busy,
    /// the table holds [`MAX_LINES`] registrations
    Full,
}

/// What a handler reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqReturn {
    /// its device was not asking: nothing was done
    None,
    /// the device was served; nobody waits for the result
    Handled,
    /// the device was served and there is work for a waiting task: blocked
    /// system calls are run again
    Wake,
}

/// A handler: called with the dispatch context each time its line is
/// claimed.
pub type Handler<C> = Box<dyn FnMut(&mut C) -> IrqReturn>;

/// The name of one registration; never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct IrqId(u32);

/// Most lines the table holds.
pub const MAX_LINES: usize = 64;
/// Most interrupts one call of `service_irqs` claims; the rest stay pending
/// at the controller and are taken on the next entry.
pub const MAX_PER_SERVICE: usize = 32;
/// A level-triggered line raised this many times in a row without its
/// handler claiming one of them is stuck: nobody is quieting the device.
pub const STUCK_LIMIT: u32 = 1000;

struct Entry<C> {
    id: IrqId,
    line: Line,
    name: String,
    count: u64,
    /// interrupts in a row the handler did not claim
    unclaimed: u32,
    /// `None` while the handler runs
    handler: Option<Handler<C>>,
}

/// The registry of interrupt handlers: one registration per line, with its
/// name, trigger mode and count, and the counts of what matched no line.
/// `C` is what handlers are called with (the kernel, in the kernel).
pub struct Table<C> {
    entries: Vec<Entry<C>>,
    next_id: u32,
    /// interrupts the controller raised without a line to show
    pub spurious: u64,
    /// interrupts on lines nothing is registered for
    pub unknown: u64,
    /// the unregistered lines seen so far (each is logged and masked once)
    seen_unknown: Vec<u32>,
}

impl<C> Default for Table<C> {
    fn default() -> Self {
        Table { entries: Vec::new(), next_id: 0, spurious: 0, unknown: 0, seen_unknown: Vec::new() }
    }
}

/// What [`dispatch`] did with a claimed line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dispatch {
    /// the line's handler ran and reported this
    Ran(IrqReturn),
    /// the handler ran, and with that a level-triggered line has been
    /// raised [`STUCK_LIMIT`] times in a row without being claimed: the
    /// caller masks it (reported once, at the limit)
    Stuck,
    /// nothing is registered for the line (counted as unknown)
    Unowned,
}

impl<C> Table<C> {
    /// Register `handler` for `line` under `name`. The caller has resolved
    /// and configured the line; enabling it at the controller is the
    /// caller's next step. Refused when the line already has a handler
    /// (lines are not shared) or the table is full.
    pub fn request(&mut self, line: Line, name: &str, handler: Handler<C>) -> Result<IrqId, IrqError> {
        if self.entries.iter().any(|e| e.line.number == line.number) {
            return Err(IrqError::Busy);
        }
        if self.entries.len() >= MAX_LINES {
            return Err(IrqError::Full);
        }
        let id = IrqId(self.next_id);
        self.next_id += 1;
        self.entries.push(Entry { id, line, name: name.into(), count: 0, unclaimed: 0, handler: Some(handler) });
        Ok(id)
    }

    /// Remove a registration and drop its handler. Returns its line, which
    /// the caller masks at the controller (before or after; nothing is
    /// dispatched in between). `None` for an id that is not registered.
    pub fn free(&mut self, id: IrqId) -> Option<Line> {
        let at = self.entries.iter().position(|e| e.id == id)?;
        Some(self.entries.remove(at).line)
    }

    /// The line of a registration.
    pub fn line(&self, id: IrqId) -> Option<Line> {
        self.entries.iter().find(|e| e.id == id).map(|e| e.line)
    }

    /// The registration named `name`.
    pub fn find(&self, name: &str) -> Option<IrqId> {
        self.entries.iter().find(|e| e.name == name).map(|e| e.id)
    }

    /// Interrupts counted for the registration named `name` (0 if there is
    /// none).
    pub fn count(&self, name: &str) -> u64 {
        self.entries.iter().find(|e| e.name == name).map_or(0, |e| e.count)
    }

    /// Number of registrations.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing is registered.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Count an interrupt on `line` and take its handler out for the call.
    fn begin(&mut self, line: u32) -> Option<(IrqId, Handler<C>)> {
        let taken = self.entries.iter_mut().find(|e| e.line.number == line).and_then(|e| {
            let handler = e.handler.take()?;
            e.count += 1;
            Some((e.id, handler))
        });
        if taken.is_none() {
            self.unknown += 1;
        }
        taken
    }

    /// Put a handler back after its call (unless it freed its own
    /// registration meanwhile). True when that call made the line stuck.
    fn finish(&mut self, id: IrqId, handler: Handler<C>, r: IrqReturn) -> bool {
        let Some(e) = self.entries.iter_mut().find(|e| e.id == id) else { return false };
        e.handler = Some(handler);
        e.unclaimed = if r == IrqReturn::None { e.unclaimed.saturating_add(1) } else { 0 };
        e.line.trigger == Trigger::Level && e.unclaimed == STUCK_LIMIT
    }

    /// Remember an unregistered line; `true` the first time it is seen
    /// (the lines remembered are bounded: beyond that every one is "new").
    pub fn first_unknown(&mut self, line: u32) -> bool {
        if self.seen_unknown.contains(&line) {
            return false;
        }
        if self.seen_unknown.len() < MAX_LINES {
            self.seen_unknown.push(line);
        }
        true
    }

    /// The text of `/proc/interrupts`: a row per registration in line
    /// order (line, count, trigger mode, name), then the spurious and
    /// unknown counts and the console receive totals.
    pub fn report(&self, rx: &Ring) -> String {
        let mut out = String::from("           CPU0\n");
        let mut rows: Vec<&Entry<C>> = self.entries.iter().collect();
        rows.sort_by_key(|e| e.line.number);
        for e in rows {
            out.push_str(&format!("{:>3}: {:>10}  {:<5}  {}\n", e.line.number, e.count, e.line.trigger.name(), e.name));
        }
        let mut row = |label: &str, count: u64, name: &str| out.push_str(&format!("{label:>3}: {count:>10}  {name}\n"));
        row("SPU", self.spurious, "spurious");
        row("UNK", self.unknown, "unknown");
        row("RXB", rx.received, "uart bytes received");
        row("RXD", rx.dropped, "uart bytes dropped");
        out
    }
}

/// Run the handler registered for a claimed `line` with `cx`, which holds
/// the table (`table` says where). The handler is out of the table while it
/// runs, so it may use everything in `cx`, the table included: it can free
/// its own registration or request another line.
pub fn dispatch<C>(cx: &mut C, table: impl Fn(&mut C) -> &mut Table<C>, line: u32) -> Dispatch {
    let Some((id, mut handler)) = table(cx).begin(line) else { return Dispatch::Unowned };
    let r = handler(cx);
    if table(cx).finish(id, handler, r) { Dispatch::Stuck } else { Dispatch::Ran(r) }
}

#[cfg(test)]
impl<C> Table<C> {
    /// [`dispatch`] for tests that keep the table next to the context
    /// instead of in it.
    pub(crate) fn run(&mut self, cx: &mut C, line: u32) -> Dispatch {
        let Some((id, mut handler)) = self.begin(line) else { return Dispatch::Unowned };
        let r = handler(cx);
        if self.finish(id, handler, r) { Dispatch::Stuck } else { Dispatch::Ran(r) }
    }
}

/// A dispatch context that holds the machine `H`: what lets the handlers of
/// device drivers, which see nothing but the machine, live in the same
/// table as everyone else's.
pub trait Context<H> {
    /// The machine.
    fn machine(&mut self) -> &mut H;
}

/// A device driver's handler: it is given the machine, to make its device
/// withdraw the request, and nothing else.
pub type DevHandler<H> = Box<dyn FnMut(&mut H) -> IrqReturn>;

/// The registry as the driver model sees it: the kernel's [`Table`], which
/// is the only implementation.
pub trait Registrar<H> {
    /// [`Table::request`] with a driver's handler.
    fn request_irq(&mut self, line: Line, name: &str, handler: DevHandler<H>) -> Result<IrqId, IrqError>;
    /// [`Table::free`].
    fn free_irq(&mut self, id: IrqId) -> Option<Line>;
}

impl<H: 'static, C: Context<H>> Registrar<H> for Table<C> {
    fn request_irq(&mut self, line: Line, name: &str, mut handler: DevHandler<H>) -> Result<IrqId, IrqError> {
        self.request(line, name, Box::new(move |cx: &mut C| handler(cx.machine())))
    }

    fn free_irq(&mut self, id: IrqId) -> Option<Line> {
        self.free(id)
    }
}

/// Irq domains: how a firmware interrupt specifier names a line of one kind
/// of controller. The machine layer owns the instance for its controller
/// and answers [`IrqChip::irq_resolve`](crate::hal::IrqChip::irq_resolve)
/// with it.
pub mod domain {
    use super::{IrqError, Line, Trigger};
    use crate::hal::IrqSpec;

    /// Specifier type cell: a shared peripheral interrupt.
    pub const GIC_SPI: u32 = 0;
    /// Specifier type cell: a private peripheral interrupt.
    pub const GIC_PPI: u32 = 1;
    /// The first INTID of the shared peripheral interrupts.
    pub const SPI_BASE: u32 = 32;
    /// The first INTID of the private peripheral interrupts.
    pub const PPI_BASE: u32 = 16;
    /// Flag bits of the third cell that hold the trigger type.
    pub const FLAGS_TRIGGER: u32 = 0xf;
    /// Trigger type: low-to-high edge.
    pub const EDGE_RISING: u32 = 1;
    /// Trigger type: high-to-low edge.
    pub const EDGE_FALLING: u32 = 2;
    /// Trigger type: active high level.
    pub const LEVEL_HIGH: u32 = 4;
    /// Trigger type: active low level.
    pub const LEVEL_LOW: u32 = 8;

    /// The domain of an ARM GIC as its device-tree binding
    /// (`arm,cortex-a15-gic`, three interrupt cells) defines it: the cells
    /// are the type (0 shared, 1 private), the number within the type
    /// (shared 0 to 987, private 0 to 15) and flags whose low four bits are
    /// the trigger type (1 rising edge, 2 falling edge, 4 level high, 8
    /// level low; bits 8 to 15 are the CPU mask of a private interrupt).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Gic {
        /// the phandle of the controller's node: specifiers addressed to
        /// any other interrupt parent are not this domain's
        pub phandle: u32,
    }

    impl Gic {
        /// The INTID and trigger mode a specifier names. A shared interrupt
        /// reaches the GIC as rising edge or active high level only (the
        /// other two polarities are invalid for it in the binding); a
        /// private one is wired inside the CPU, so its polarity is not the
        /// GIC's business and all four types are accepted.
        pub fn translate(&self, spec: &IrqSpec) -> Result<Line, IrqError> {
            if spec.parent != self.phandle {
                return Err(IrqError::NoDomain);
            }
            let &[kind, number, flags] = spec.as_slice() else { return Err(IrqError::BadSpec) };
            let (base, count, private) = match kind {
                GIC_SPI => (SPI_BASE, 988, false),
                GIC_PPI => (PPI_BASE, 16, true),
                _ => return Err(IrqError::BadSpec),
            };
            if number >= count {
                return Err(IrqError::BadSpec);
            }
            let trigger = match flags & FLAGS_TRIGGER {
                EDGE_RISING => Trigger::Edge,
                LEVEL_HIGH => Trigger::Level,
                EDGE_FALLING if private => Trigger::Edge,
                LEVEL_LOW if private => Trigger::Level,
                _ => return Err(IrqError::BadTrigger),
            };
            Ok(Line { number: base + number, trigger })
        }
    }

    /// The domain of the PC's pair of 8259s: a specifier is one cell, the
    /// legacy ISA line (0 to 15), and ISA lines are edge triggered. There
    /// is no device tree on this platform: the specifiers come from the
    /// machine layer's fixed table and have no interrupt parent (0).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Isa;

    impl Isa {
        /// The 8259 line a specifier names. Line 2 is the cascade input of
        /// the master and cannot be a device's.
        pub fn translate(&self, spec: &IrqSpec) -> Result<Line, IrqError> {
            if spec.parent != 0 {
                return Err(IrqError::NoDomain);
            }
            match spec.as_slice() {
                &[line] if line < 16 && line != super::pic::CASCADE => Ok(Line { number: line, trigger: Trigger::Edge }),
                _ => Err(IrqError::BadSpec),
            }
        }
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
    use super::{IrqError, Trigger};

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

    /// One write to the edge/level control registers (ELCR: port 0x4d0 for
    /// lines 0 to 7, 0x4d1 for 8 to 15; a set bit makes the line level
    /// triggered).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Elcr {
        /// the register of lines 8 to 15
        pub high: bool,
        /// the line's bit in that register
        pub bit: u8,
        /// set the bit (level) or clear it (edge)
        pub level: bool,
    }

    /// What giving `line` the trigger mode `trigger` takes: an ELCR write,
    /// or nothing for the lines the PC fixes as edge triggered (the timer,
    /// keyboard, cascade, clock and coprocessor lines: 0, 1, 2, 8 and 13),
    /// which cannot be made level triggered at all.
    pub fn configure(line: u32, trigger: Trigger) -> Result<Option<Elcr>, IrqError> {
        let level = trigger == Trigger::Level;
        match line {
            0 | 1 | 2 | 8 | 13 if level => Err(IrqError::BadTrigger),
            0 | 1 | 2 | 8 | 13 => Ok(None),
            3..=15 => Ok(Some(Elcr { high: line >= 8, bit: 1 << (line % 8), level })),
            _ => Err(IrqError::BadSpec),
        }
    }
}

/// The ARM generic interrupt controller, version 2.
pub mod gic {
    use super::Trigger;

    /// INTIDs from here up are special: 1023 is "no pending interrupt".
    pub const SPECIAL: u32 = 1020;
    /// The first shared peripheral interrupt: below it are the software
    /// generated (0 to 15) and private peripheral (16 to 31) interrupts.
    pub const FIRST_SHARED: u32 = 32;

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

    /// Where a line's two configuration bits live in the bank of
    /// configuration registers (GICD_ICFGR): `(register index, shift)`.
    /// `None` for the software generated interrupts, whose configuration is
    /// fixed, and the special INTIDs.
    pub fn config(line: u32) -> Option<(u64, u32)> {
        (16..SPECIAL).contains(&line).then(|| ((line / 16) as u64, (line % 16) * 2))
    }

    /// The configuration field for a trigger mode: bit 1 set for edge,
    /// clear for level (bit 0 is reserved).
    pub fn config_bits(trigger: Trigger) -> u32 {
        match trigger {
            Trigger::Edge => 0b10,
            Trigger::Level => 0b00,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::domain::{Gic, Isa};
    use super::*;
    use crate::hal::IrqSpec;

    /// A dispatch context for the table's own tests: the table, and a log
    /// the handlers write to.
    #[derive(Default)]
    struct Cx {
        irqs: Table<Cx>,
        log: Vec<&'static str>,
        answer: Option<IrqReturn>,
    }

    fn level(number: u32) -> Line {
        Line { number, trigger: Trigger::Level }
    }

    fn edge(number: u32) -> Line {
        Line { number, trigger: Trigger::Edge }
    }

    /// A handler that logs `tag` and reports the context's current answer.
    fn say(tag: &'static str) -> Handler<Cx> {
        Box::new(move |cx: &mut Cx| {
            cx.log.push(tag);
            cx.answer.unwrap_or(IrqReturn::Handled)
        })
    }

    fn run(cx: &mut Cx, line: u32) -> Dispatch {
        dispatch(cx, |cx| &mut cx.irqs, line)
    }

    #[test]
    fn registration_gives_a_handle_and_dispatch_runs_the_handler() {
        let mut cx = Cx::default();
        assert!(cx.irqs.is_empty());
        let timer = cx.irqs.request(level(27), "timer", say("tick")).unwrap();
        let uart = cx.irqs.request(level(33), "uart", say("rx")).unwrap();
        assert_ne!(timer, uart);
        assert_eq!((cx.irqs.len(), cx.irqs.line(timer), cx.irqs.line(uart)), (2, Some(level(27)), Some(level(33))));
        assert_eq!((cx.irqs.find("uart"), cx.irqs.find("nobody")), (Some(uart), None));
        assert_eq!(run(&mut cx, 27), Dispatch::Ran(IrqReturn::Handled));
        assert_eq!(run(&mut cx, 27), Dispatch::Ran(IrqReturn::Handled));
        cx.answer = Some(IrqReturn::Wake);
        assert_eq!(run(&mut cx, 33), Dispatch::Ran(IrqReturn::Wake));
        assert_eq!(cx.log, ["tick", "tick", "rx"]);
        assert_eq!((cx.irqs.count("timer"), cx.irqs.count("uart"), cx.irqs.count("nobody")), (2, 1, 0));
        assert_eq!((cx.irqs.unknown, cx.irqs.spurious), (0, 0));
    }

    #[test]
    fn a_line_nobody_owns_is_counted_and_reported_as_unowned() {
        let mut cx = Cx::default();
        cx.irqs.request(level(27), "timer", say("tick")).unwrap();
        assert_eq!(run(&mut cx, 40), Dispatch::Unowned);
        assert_eq!(run(&mut cx, 40), Dispatch::Unowned);
        assert_eq!((cx.irqs.unknown, cx.irqs.count("timer")), (2, 0));
        assert!(cx.log.is_empty(), "no handler ran");
        assert!(cx.irqs.first_unknown(40));
        assert!(!cx.irqs.first_unknown(40), "an unknown line is new once");
        assert!(cx.irqs.first_unknown(41));
    }

    #[test]
    fn a_line_has_one_handler() {
        let mut cx = Cx::default();
        let first = cx.irqs.request(level(33), "uart", say("first")).unwrap();
        // a second request for the line is refused whatever it says about
        // the trigger mode: lines are not shared
        assert_eq!(cx.irqs.request(level(33), "other", say("second")), Err(IrqError::Busy));
        assert_eq!(cx.irqs.request(edge(33), "other", say("second")), Err(IrqError::Busy));
        assert_eq!(cx.irqs.len(), 1);
        run(&mut cx, 33);
        assert_eq!(cx.log, ["first"]);
        // once it is given back, the line can be requested again
        assert_eq!(cx.irqs.free(first), Some(level(33)));
        let second = cx.irqs.request(edge(33), "other", say("second")).unwrap();
        assert_ne!(first, second, "ids are not reused");
        run(&mut cx, 33);
        assert_eq!(cx.log, ["first", "second"]);
    }

    #[test]
    fn unregistration_removes_the_handler_and_the_line_becomes_unowned() {
        let mut cx = Cx::default();
        let id = cx.irqs.request(edge(4), "uart", say("rx")).unwrap();
        run(&mut cx, 4);
        assert_eq!(cx.irqs.free(id), Some(edge(4)));
        assert_eq!(cx.irqs.free(id), None, "freed once");
        assert_eq!((cx.irqs.line(id), cx.irqs.find("uart"), cx.irqs.count("uart")), (None, None, 0));
        assert_eq!(run(&mut cx, 4), Dispatch::Unowned);
        assert_eq!((cx.log.len(), cx.irqs.unknown), (1, 1));
    }

    #[test]
    fn a_handler_may_use_the_table_it_is_registered_in() {
        // the handler is out of the table while it runs: it can free its
        // own registration (and is then dropped, not put back) or register
        // another line
        let mut cx = Cx::default();
        let id = cx.irqs.request(edge(5), "once", Box::new(|_| IrqReturn::Handled)).unwrap();
        cx.irqs.free(id);
        let id = cx
            .irqs
            .request(
                edge(5),
                "once",
                Box::new(|cx: &mut Cx| {
                    let me = cx.irqs.find("once").unwrap();
                    assert_eq!(cx.irqs.free(me), Some(edge(5)));
                    cx.irqs.request(edge(6), "next", say("next")).unwrap();
                    cx.log.push("once");
                    IrqReturn::Handled
                }),
            )
            .unwrap();
        assert_eq!(run(&mut cx, 5), Dispatch::Ran(IrqReturn::Handled));
        assert_eq!((cx.irqs.line(id), cx.irqs.len()), (None, 1));
        assert_eq!(run(&mut cx, 5), Dispatch::Unowned);
        assert_eq!(run(&mut cx, 6), Dispatch::Ran(IrqReturn::Handled));
        assert_eq!(cx.log, ["once", "next"]);
    }

    #[test]
    fn a_level_line_nobody_quiets_is_reported_stuck_an_edge_line_is_not() {
        let mut cx = Cx::default();
        cx.irqs.request(level(33), "level", say("l")).unwrap();
        cx.irqs.request(edge(4), "edge", say("e")).unwrap();
        cx.answer = Some(IrqReturn::None);
        // a level line that is raised again and again while its handler
        // says "not mine" is stuck at the limit, reported exactly once
        for _ in 1..STUCK_LIMIT {
            assert_eq!(run(&mut cx, 33), Dispatch::Ran(IrqReturn::None));
        }
        assert_eq!(run(&mut cx, 33), Dispatch::Stuck);
        assert_eq!(run(&mut cx, 33), Dispatch::Ran(IrqReturn::None), "reported once");
        // an edge line cannot storm: unclaimed edges are only counted
        for _ in 0..2 * STUCK_LIMIT {
            assert_eq!(run(&mut cx, 4), Dispatch::Ran(IrqReturn::None));
        }
        assert_eq!((cx.irqs.count("level"), cx.irqs.count("edge")), (u64::from(STUCK_LIMIT) + 1, 2 * u64::from(STUCK_LIMIT)));
    }

    #[test]
    fn a_claimed_interrupt_starts_the_stuck_count_again() {
        let mut cx = Cx::default();
        cx.irqs.request(level(33), "level", say("l")).unwrap();
        for round in 0..3 {
            cx.answer = Some(IrqReturn::None);
            for _ in 1..STUCK_LIMIT {
                assert_eq!(run(&mut cx, 33), Dispatch::Ran(IrqReturn::None), "round {round}");
            }
            // one short of the limit, the device is served after all
            cx.answer = Some(if round == 1 { IrqReturn::Wake } else { IrqReturn::Handled });
            assert!(matches!(run(&mut cx, 33), Dispatch::Ran(IrqReturn::Handled | IrqReturn::Wake)));
        }
    }

    #[test]
    fn the_table_is_bounded() {
        let mut cx = Cx::default();
        for line in 0..MAX_LINES as u32 {
            assert!(cx.irqs.request(edge(line), "x", say("x")).is_ok());
        }
        assert_eq!(cx.irqs.request(edge(100), "x", say("x")), Err(IrqError::Full));
        // the memory of unknown lines is bounded too: past it, each is new
        for line in 0..MAX_LINES as u32 {
            assert!(cx.irqs.first_unknown(1000 + line));
        }
        assert!(cx.irqs.first_unknown(5000));
        assert!(cx.irqs.first_unknown(5000));
    }

    #[test]
    fn the_report_lists_every_registration_in_line_order() {
        let mut cx = Cx::default();
        // registered out of order, reported by line number
        cx.irqs.request(edge(79), "virtio0", say("v")).unwrap();
        cx.irqs.request(level(27), "timer", say("t")).unwrap();
        cx.irqs.request(level(33), "uart", say("u")).unwrap();
        for _ in 0..1234 {
            run(&mut cx, 27);
        }
        run(&mut cx, 33);
        run(&mut cx, 79);
        run(&mut cx, 79);
        run(&mut cx, 9);
        cx.irqs.spurious = 2;
        let mut rx = Ring::default();
        rx.push(b'a');
        let text = cx.irqs.report(&rx);
        let want = "           CPU0\n 27:       1234  level  timer\n 33:          1  level  uart\n 79:          2  edge   virtio0\nSPU:          2  spurious\nUNK:          1  unknown\nRXB:          1  uart bytes received\nRXD:          0  uart bytes dropped\n";
        assert_eq!(text, want);
        assert_eq!((Trigger::Edge.name(), Trigger::Level.name()), ("edge", "level"));
    }

    /// A machine for the registrar's test: handlers of drivers see only it.
    #[derive(Default)]
    struct Machine {
        acked: u32,
    }

    #[derive(Default)]
    struct Owner {
        machine: Machine,
        irqs: Table<Owner>,
    }

    impl Context<Machine> for Owner {
        fn machine(&mut self) -> &mut Machine {
            &mut self.machine
        }
    }

    #[test]
    fn a_drivers_handler_is_registered_in_the_same_table_and_sees_the_machine() {
        let mut k = Owner::default();
        k.irqs.request(level(27), "timer", Box::new(|_| IrqReturn::Handled)).unwrap();
        let id = {
            let reg: &mut dyn Registrar<Machine> = &mut k.irqs;
            let handler: DevHandler<Machine> = Box::new(|m: &mut Machine| {
                m.acked += 1;
                IrqReturn::Wake
            });
            assert_eq!(reg.request_irq(level(27), "dev", Box::new(|_| IrqReturn::None)), Err(IrqError::Busy), "one table: the timer has the line");
            reg.request_irq(edge(79), "dev", handler).unwrap()
        };
        assert_eq!(k.irqs.line(id), Some(edge(79)));
        assert_eq!(dispatch(&mut k, |k| &mut k.irqs, 79), Dispatch::Ran(IrqReturn::Wake));
        assert_eq!((k.machine.acked, k.irqs.count("dev")), (1, 1));
        let reg: &mut dyn Registrar<Machine> = &mut k.irqs;
        assert_eq!((reg.free_irq(id), reg.free_irq(id)), (Some(edge(79)), None));
        assert_eq!(dispatch(&mut k, |k| &mut k.irqs, 79), Dispatch::Unowned);
    }

    fn spec(parent: u32, cells: &[u32]) -> IrqSpec {
        IrqSpec::new(cells).unwrap().with_parent(parent)
    }

    #[test]
    fn the_gic_domain_translates_type_number_and_flags() {
        let gic = Gic { phandle: 0x8002 };
        let at = |cells: &[u32]| gic.translate(&spec(0x8002, cells));
        // QEMU virt: the PL011 is shared interrupt 1, active high level
        assert_eq!(at(&[0, 1, 4]), Ok(level(33)));
        // its virtio-mmio slots are shared interrupts 16 and up, rising edge
        assert_eq!(at(&[0, 16, 1]), Ok(edge(48)));
        assert_eq!(at(&[0, 47, 1]), Ok(edge(79)));
        // the virtual timer is private interrupt 11; the flags also carry
        // the CPU mask of a private interrupt in bits 8 to 15
        assert_eq!(at(&[1, 11, 0x104]), Ok(level(27)));
        assert_eq!(at(&[1, 11, 0xf08]), Ok(level(27)), "active low is fine for a private interrupt");
        assert_eq!(at(&[1, 0, 0x102]), Ok(edge(16)));
        assert_eq!(at(&[1, 15, 1]), Ok(edge(31)));
        assert_eq!(at(&[0, 987, 4]), Ok(level(1019)), "the last shared interrupt");
    }

    #[test]
    fn the_gic_domain_refuses_what_is_not_a_line_of_its_controller() {
        let gic = Gic { phandle: 0x8002 };
        let at = |cells: &[u32]| gic.translate(&spec(0x8002, cells));
        // out of range for the type, or an unknown type
        assert_eq!(at(&[0, 988, 4]), Err(IrqError::BadSpec));
        assert_eq!(at(&[1, 16, 4]), Err(IrqError::BadSpec));
        assert_eq!(at(&[2, 1, 4]), Err(IrqError::BadSpec));
        // the wrong number of cells
        assert_eq!(at(&[0, 1]), Err(IrqError::BadSpec));
        assert_eq!(at(&[0, 1, 4, 0]), Err(IrqError::BadSpec));
        assert_eq!(at(&[]), Err(IrqError::BadSpec));
        // the trigger mode is taken from the specifier, never assumed: no
        // type, two types at once, and the polarities a shared interrupt
        // cannot have are all refused
        assert_eq!(at(&[0, 1, 0]), Err(IrqError::BadTrigger));
        assert_eq!(at(&[0, 1, 5]), Err(IrqError::BadTrigger));
        assert_eq!(at(&[0, 1, 2]), Err(IrqError::BadTrigger));
        assert_eq!(at(&[0, 1, 8]), Err(IrqError::BadTrigger));
        assert_eq!(at(&[1, 11, 0x100]), Err(IrqError::BadTrigger));
        // a specifier addressed to another interrupt parent (a GPIO
        // controller, say) is not this domain's, whatever its cells say
        assert_eq!(gic.translate(&spec(0x8003, &[0, 1, 4])), Err(IrqError::NoDomain));
        assert_eq!(gic.translate(&spec(0, &[0, 1, 4])), Err(IrqError::NoDomain));
    }

    #[test]
    fn the_isa_domain_is_the_legacy_line_edge_triggered() {
        let at = |cells: &[u32]| Isa.translate(&spec(0, cells));
        assert_eq!(at(&[0]), Ok(edge(0)));
        assert_eq!(at(&[4]), Ok(edge(4)));
        assert_eq!(at(&[15]), Ok(edge(15)));
        assert_eq!(at(&[2]), Err(IrqError::BadSpec), "the cascade line is nobody's");
        assert_eq!(at(&[16]), Err(IrqError::BadSpec));
        assert_eq!(at(&[4, 1]), Err(IrqError::BadSpec));
        assert_eq!(at(&[]), Err(IrqError::BadSpec));
        // there is no device tree here: a specifier with an interrupt
        // parent belongs to some other controller
        assert_eq!(Isa.translate(&spec(1, &[4])), Err(IrqError::NoDomain));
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
    fn pic_trigger_modes_are_set_in_the_edge_level_registers() {
        use pic::Elcr;
        // the serial port's line, edge: its bit in the low register is cleared
        assert_eq!(pic::configure(4, Trigger::Edge), Ok(Some(Elcr { high: false, bit: 0x10, level: false })));
        // a PCI-style level line on the slave
        assert_eq!(pic::configure(11, Trigger::Level), Ok(Some(Elcr { high: true, bit: 0x08, level: true })));
        assert_eq!(pic::configure(15, Trigger::Edge), Ok(Some(Elcr { high: true, bit: 0x80, level: false })));
        // the lines the PC fixes as edge triggered need no write, and
        // cannot be level triggered
        for line in [0, 1, 2, 8, 13] {
            assert_eq!(pic::configure(line, Trigger::Edge), Ok(None));
            assert_eq!(pic::configure(line, Trigger::Level), Err(IrqError::BadTrigger));
        }
        assert_eq!(pic::configure(16, Trigger::Edge), Err(IrqError::BadSpec), "not a PIC line");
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

    #[test]
    fn gic_trigger_modes_are_two_bits_per_interrupt() {
        // INTID 33: register 2 (interrupts 32 to 47), bits 2 and 3
        assert_eq!(gic::config(33), Some((2, 2)));
        assert_eq!(gic::config(79), Some((4, 30)));
        assert_eq!(gic::config(27), Some((1, 22)));
        // software generated interrupts have a fixed configuration
        assert_eq!(gic::config(15), None);
        assert_eq!(gic::config(1020), None);
        assert_eq!((gic::config_bits(Trigger::Edge), gic::config_bits(Trigger::Level)), (0b10, 0b00));
        assert_eq!(gic::FIRST_SHARED, domain::SPI_BASE);
    }
}
