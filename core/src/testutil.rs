//! Fakes for the host unit tests: physical memory and a machine with a
//! UART, an interrupt controller with a GIC-style irq domain, and device
//! windows that simulated devices can sit behind.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;

use crate::arch::UserFrame;
use crate::hal::{Barrier, DevIo, Hal, IrqChip, IrqSpec, PhysMem, Width};
use crate::irq::domain::Gic;
use crate::irq::{IrqError, Line, Raised};
use crate::tests::fakedev::FakeDevice;

/// Sparse fake physical memory: frames appear (zeroed) when first touched.
#[derive(Default)]
pub struct FakeMem {
    frames: RefCell<BTreeMap<u64, Box<[u8; 4096]>>>,
}

impl PhysMem for FakeMem {
    fn read(&self, pa: u64, buf: &mut [u8]) {
        let mut frames = self.frames.borrow_mut();
        for (i, b) in buf.iter_mut().enumerate() {
            let a = pa + i as u64;
            *b = frames.entry(a & !4095).or_insert_with(|| Box::new([0; 4096]))[(a & 4095) as usize];
        }
    }
    fn write(&mut self, pa: u64, data: &[u8]) {
        let frames = self.frames.get_mut();
        for (i, b) in data.iter().enumerate() {
            let a = pa + i as u64;
            frames.entry(a & !4095).or_insert_with(|| Box::new([0; 4096]))[(a & 4095) as usize] = *b;
        }
    }
}

/// The lines of the fake machine's built-in sources.
pub struct Lines {
    /// the scheduler tick
    pub timer: u32,
    /// the console UART
    pub console: u32,
}

/// The interrupt lines of the fake machine: what [`FAKE_TIMER`] and
/// [`FAKE_CONSOLE`] resolve to.
pub const FAKE_LINES: Lines = Lines { timer: 30, console: 34 };
/// The phandle of the fake machine's interrupt controller.
pub const FAKE_GIC: u32 = 1;
/// The tick's specifier: private interrupt 14, level.
pub const FAKE_TIMER: [u32; 3] = [1, 14, 4];
/// The console UART's specifier: shared interrupt 2, level.
pub const FAKE_CONSOLE: [u32; 3] = [0, 2, 4];

/// A device's interrupt output, wired to a line of the fake controller.
pub struct Wire {
    /// the controller line
    pub line: u32,
    /// whether the device is asking right now
    pub asserted: Rc<dyn Fn() -> bool>,
}

/// A fake machine: memory, a console that records output, a clock the test
/// advances by hand.
pub struct FakeHal<F> {
    /// physical memory
    pub mem: FakeMem,
    /// everything written to the console
    pub out: Vec<u8>,
    /// bytes waiting in the console UART
    pub input: VecDeque<u8>,
    /// the console UART interrupts on received bytes
    pub console_irq: bool,
    /// interrupts pending at the controller, in the order it will offer them
    pub pending: VecDeque<Raised>,
    /// the lines unmasked at the controller
    pub enabled: BTreeSet<u32>,
    /// every end of interrupt, in order
    pub ended: Vec<u32>,
    /// every line configured, with its trigger mode, in order
    pub configured: Vec<Line>,
    /// the controller refuses to configure this line
    pub refuse_line: Option<u32>,
    /// firmware describes no console interrupt
    pub no_console_irq: bool,
    /// simulated devices behind register windows: base, length, device
    pub devices: Vec<(u64, u64, Box<dyn FakeDevice>)>,
    /// the devices' interrupt outputs
    pub wires: Vec<Wire>,
    /// the monotonic clock
    pub now: u64,
    /// how far the clock drivers read moves on each reading (0: it stands
    /// still unless the test moves `now`), and how far that has taken it
    pub driver_clock_step: u64,
    driver_clock: Cell<u64>,
    seed: u64,
    _frame: core::marker::PhantomData<F>,
}

impl<F> Default for FakeHal<F> {
    fn default() -> Self {
        FakeHal {
            mem: FakeMem::default(),
            out: Vec::new(),
            input: VecDeque::new(),
            console_irq: false,
            pending: VecDeque::new(),
            // every line is masked until the kernel enables it
            enabled: BTreeSet::new(),
            ended: Vec::new(),
            configured: Vec::new(),
            refuse_line: None,
            no_console_irq: false,
            devices: Vec::new(),
            wires: Vec::new(),
            now: 1_000_000,
            driver_clock_step: 0,
            driver_clock: Cell::new(0),
            seed: 7,
            _frame: core::marker::PhantomData,
        }
    }
}

impl<F> FakeHal<F> {
    /// The console output so far, as text.
    pub fn output(&self) -> String {
        String::from_utf8_lossy(&self.out).into_owned()
    }

    /// Bytes arrive at the console UART. Like the real one it raises its
    /// interrupt only if that is enabled in the UART and unmasked at the
    /// controller, and only once while the request stands.
    pub fn receive(&mut self, bytes: &[u8]) {
        self.input.extend(bytes);
        let line = Raised::Line(FAKE_LINES.console);
        if self.console_irq && self.enabled.contains(&FAKE_LINES.console) && !self.pending.contains(&line) {
            self.pending.push_back(line);
        }
    }
}

impl<F> FakeHal<F> {
    /// Put a simulated device behind the window at `base`, with its
    /// interrupt output on `line`.
    pub fn attach(&mut self, base: u64, len: u64, dev: Box<dyn FakeDevice>, line: u32, asserted: Rc<dyn Fn() -> bool>) {
        self.devices.push((base, len, dev));
        self.wires.push(Wire { line, asserted });
    }

    /// The controller looks at its inputs: a device that is asking, on a
    /// line that is unmasked and not already pending, becomes a pending
    /// interrupt. Tests call this when "the interrupt arrives"; until then
    /// a device that has finished its work is just a device with its line
    /// raised.
    pub fn sample(&mut self) {
        for w in &self.wires {
            let line = Raised::Line(w.line);
            if (w.asserted)() && self.enabled.contains(&w.line) && !self.pending.contains(&line) {
                self.pending.push_back(line);
            }
        }
    }
}

impl<F> PhysMem for FakeHal<F> {
    fn read(&self, pa: u64, buf: &mut [u8]) {
        self.mem.read(pa, buf);
    }
    fn write(&mut self, pa: u64, data: &[u8]) {
        self.mem.write(pa, data);
    }
}

impl<F: UserFrame + 'static> Hal for FakeHal<F> {
    type Frame = F;
    fn console_write(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }
    fn console_read(&mut self) -> Option<u8> {
        self.input.pop_front()
    }
    fn console_rx_irq(&mut self, on: bool) {
        self.console_irq = on;
    }
    fn timer_irq(&self) -> IrqSpec {
        IrqSpec::new(&FAKE_TIMER).unwrap_or_default().with_parent(FAKE_GIC)
    }
    fn console_irq(&self) -> Option<IrqSpec> {
        (!self.no_console_irq).then(|| IrqSpec::new(&FAKE_CONSOLE).unwrap_or_default().with_parent(FAKE_GIC))
    }
    fn now_ns(&self) -> u64 {
        self.now
    }
    fn boot_epoch_ns(&self) -> u64 {
        1_700_000_000_000_000_000
    }
    fn entropy(&mut self) -> u64 {
        self.seed = self.seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.seed
    }
    fn hwcap(&self) -> (u64, u64) {
        (3, 0)
    }
}

impl<F> IrqChip for FakeHal<F> {
    fn irq_resolve(&self, spec: &IrqSpec) -> Result<Line, IrqError> {
        Gic { phandle: FAKE_GIC }.translate(spec)
    }
    fn irq_configure(&mut self, line: Line) -> Result<(), IrqError> {
        if self.refuse_line == Some(line.number) {
            return Err(IrqError::BadTrigger);
        }
        self.configured.push(line);
        Ok(())
    }
    fn irq_set_enabled(&mut self, line: u32, on: bool) {
        if on {
            self.enabled.insert(line);
        } else {
            self.enabled.remove(&line);
        }
    }
    fn irq_claim(&mut self) -> Option<Raised> {
        self.pending.pop_front()
    }
    fn irq_end(&mut self, line: u32) {
        self.ended.push(line);
    }
}

impl<F> DevIo for FakeHal<F> {
    fn mmio_read(&mut self, pa: u64, width: Width) -> Option<u64> {
        let Self { devices, mem, .. } = self;
        devices.iter_mut().find(|(b, l, _)| pa >= *b && pa + width.bytes() <= *b + *l).map(|(b, _, d)| d.read(pa - *b, width, mem))
    }
    fn mmio_write(&mut self, pa: u64, width: Width, value: u64) -> bool {
        let Self { devices, mem, .. } = self;
        devices.iter_mut().find(|(b, l, _)| pa >= *b && pa + width.bytes() <= *b + *l).map(|(b, _, d)| d.write(pa - *b, width, value, mem)).is_some()
    }
    fn barrier(&mut self, _kind: Barrier) {}
    fn clock_ns(&self) -> u64 {
        let ahead = self.driver_clock.get();
        self.driver_clock.set(ahead + self.driver_clock_step);
        self.now + ahead
    }
    fn log(&mut self, args: core::fmt::Arguments) {
        self.out.extend_from_slice(format!("[mos] {args}\r\n").as_bytes());
    }
}
