// SPDX-License-Identifier: MIT
//! A fake HAL for driver tests: declared device windows, simulated devices,
//! a register file for everything else, a clock that moves on every read,
//! and a record of every register access, barrier and interrupt change.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use crate::hal::{Barrier, DevIo, IrqChip, IrqSpec, PhysMem, Width};
use crate::irq::domain::Gic;
use crate::irq::{IrqError, Line, Raised};
use crate::testutil::FakeMem;

/// One thing the driver did to the machine.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ev {
    /// a register read: address, width
    Read(u64, Width),
    /// a register write: address, width, value
    Write(u64, Width, u64),
    /// a barrier
    Barrier(Barrier),
    /// an interrupt line's trigger mode programmed at the controller
    IrqConfig(Line),
    /// an interrupt line unmasked or masked at the controller
    Irq(u32, bool),
    /// end of interrupt for a line
    IrqEnd(u32),
    /// a memory read (only in the trace): address, length
    MemRead(u64, usize),
    /// a memory write (only in the trace): address, length
    MemWrite(u64, usize),
}

/// A simulated device behind a register window.
pub trait FakeDevice {
    /// A register read at `off`.
    fn read(&mut self, off: u64, w: Width, mem: &mut FakeMem) -> u64;
    /// A register write at `off`.
    fn write(&mut self, off: u64, w: Width, v: u64, mem: &mut FakeMem);
}

impl<T: FakeDevice> FakeDevice for Rc<RefCell<T>> {
    fn read(&mut self, off: u64, w: Width, mem: &mut FakeMem) -> u64 {
        self.borrow_mut().read(off, w, mem)
    }
    fn write(&mut self, off: u64, w: Width, v: u64, mem: &mut FakeMem) {
        self.borrow_mut().write(off, w, v, mem)
    }
}

/// The fake machine.
pub struct FakeDevHal {
    /// physical memory (DMA buffers live here)
    pub mem: FakeMem,
    /// simulated devices: base, length, device
    pub devices: Vec<(u64, u64, Box<dyn FakeDevice>)>,
    /// windows declared as device memory; accesses elsewhere are refused
    pub declared: Vec<(u64, u64)>,
    /// registers not backed by a simulated device
    pub regs: BTreeMap<u64, u64>,
    /// every access, barrier and interrupt change, in order
    pub events: Vec<Ev>,
    /// the clock
    pub now: Cell<u64>,
    /// how far the clock moves on each read
    pub tick: u64,
    /// log lines
    pub logs: Vec<String>,
    /// the phandle of the machine's interrupt controller (its irq domain
    /// is the GIC's)
    pub gic: u32,
    /// the controller refuses to configure any line
    pub refuse_config: bool,
    /// when set, every event and every memory access, in order
    pub trace: Option<RefCell<Vec<Ev>>>,
}

impl Default for FakeDevHal {
    fn default() -> Self {
        FakeDevHal {
            mem: FakeMem::default(),
            devices: Vec::new(),
            declared: Vec::new(),
            regs: BTreeMap::new(),
            events: Vec::new(),
            now: Cell::new(1_000),
            tick: 1_000,
            logs: Vec::new(),
            gic: 0,
            refuse_config: false,
            trace: None,
        }
    }
}

impl FakeDevHal {
    /// A machine with these windows declared as device memory.
    pub fn with_windows(windows: &[(u64, u64)]) -> Self {
        FakeDevHal { declared: windows.to_vec(), ..Default::default() }
    }

    /// Attach a simulated device and declare its window.
    pub fn attach(&mut self, base: u64, len: u64, dev: Box<dyn FakeDevice>) {
        self.devices.push((base, len, dev));
        self.declared.push((base, len));
    }

    fn allowed(&self, pa: u64, w: Width) -> bool {
        self.declared.iter().any(|&(b, l)| pa >= b && pa + w.bytes() <= b + l)
    }

    /// Whether any log line contains `s`.
    pub fn logged(&self, s: &str) -> bool {
        self.logs.iter().any(|l| l.contains(s))
    }

    fn note(&self, e: Ev) {
        if let Some(t) = &self.trace {
            t.borrow_mut().push(e);
        }
    }

    fn event(&mut self, e: Ev) {
        self.note(e);
        self.events.push(e);
    }

    /// Start recording memory accesses too, in [`FakeDevHal::trace`].
    pub fn start_trace(&mut self) {
        self.trace = Some(RefCell::new(Vec::new()));
    }

    /// Stop tracing and return the trace.
    pub fn take_trace(&mut self) -> Vec<Ev> {
        self.trace.take().map(RefCell::into_inner).unwrap_or_default()
    }

    /// The register accesses only.
    pub fn accesses(&self) -> Vec<Ev> {
        self.events.iter().copied().filter(|e| matches!(e, Ev::Read(..) | Ev::Write(..))).collect()
    }
}

impl PhysMem for FakeDevHal {
    fn read(&self, pa: u64, buf: &mut [u8]) {
        self.note(Ev::MemRead(pa, buf.len()));
        self.mem.read(pa, buf);
    }
    fn write(&mut self, pa: u64, data: &[u8]) {
        self.note(Ev::MemWrite(pa, data.len()));
        self.mem.write(pa, data);
    }
}

impl DevIo for FakeDevHal {
    fn mmio_read(&mut self, pa: u64, width: Width) -> Option<u64> {
        if !self.allowed(pa, width) {
            return None;
        }
        self.event(Ev::Read(pa, width));
        let Self { devices, mem, regs, .. } = self;
        for (b, l, d) in devices.iter_mut() {
            if pa >= *b && pa < *b + *l {
                return Some(d.read(pa - *b, width, mem));
            }
        }
        Some(regs.get(&pa).copied().unwrap_or(0))
    }

    fn mmio_write(&mut self, pa: u64, width: Width, value: u64) -> bool {
        if !self.allowed(pa, width) {
            return false;
        }
        self.event(Ev::Write(pa, width, value));
        let Self { devices, mem, regs, .. } = self;
        for (b, l, d) in devices.iter_mut() {
            if pa >= *b && pa < *b + *l {
                d.write(pa - *b, width, value, mem);
                return true;
            }
        }
        regs.insert(pa, value);
        true
    }

    fn barrier(&mut self, kind: Barrier) {
        self.event(Ev::Barrier(kind));
    }

    fn clock_ns(&self) -> u64 {
        let t = self.now.get();
        self.now.set(t + self.tick);
        t
    }

    fn log(&mut self, args: core::fmt::Arguments) {
        self.logs.push(args.to_string());
    }
}

impl IrqChip for FakeDevHal {
    fn irq_resolve(&self, spec: &IrqSpec) -> Result<Line, IrqError> {
        Gic { phandle: self.gic }.translate(spec)
    }
    fn irq_configure(&mut self, line: Line) -> Result<(), IrqError> {
        if self.refuse_config {
            return Err(IrqError::BadTrigger);
        }
        self.event(Ev::IrqConfig(line));
        Ok(())
    }
    fn irq_set_enabled(&mut self, line: u32, on: bool) {
        self.event(Ev::Irq(line, on));
    }
    fn irq_claim(&mut self) -> Option<Raised> {
        None
    }
    fn irq_end(&mut self, line: u32) {
        self.event(Ev::IrqEnd(line));
    }
}

/// The machine is its own dispatch context in driver tests: the table's
/// handlers are the drivers' and get the machine itself.
impl crate::irq::Context<FakeDevHal> for FakeDevHal {
    fn machine(&mut self) -> &mut FakeDevHal {
        self
    }
}
