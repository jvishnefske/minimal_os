//! Fakes for the host unit tests: physical memory and a machine with a
//! UART and an interrupt controller.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::arch::UserFrame;
use crate::hal::{Hal, PhysMem};
use crate::irq::{Lines, Raised};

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

/// The interrupt lines of the fake machine.
pub const FAKE_LINES: Lines = Lines { timer: 30, console: 34 };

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
    /// the monotonic clock
    pub now: u64,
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
            // like the real machines, the timer line is unmasked from the start
            enabled: BTreeSet::from([FAKE_LINES.timer]),
            ended: Vec::new(),
            now: 1_000_000,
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

impl<F> PhysMem for FakeHal<F> {
    fn read(&self, pa: u64, buf: &mut [u8]) {
        self.mem.read(pa, buf);
    }
    fn write(&mut self, pa: u64, data: &[u8]) {
        self.mem.write(pa, data);
    }
}

impl<F: UserFrame> Hal for FakeHal<F> {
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
    fn irq_lines(&self) -> Lines {
        FAKE_LINES
    }
    fn irq_claim(&mut self) -> Option<Raised> {
        self.pending.pop_front()
    }
    fn irq_end(&mut self, line: u32) {
        self.ended.push(line);
    }
    fn irq_set_enabled(&mut self, line: u32, on: bool) {
        if on {
            self.enabled.insert(line);
        } else {
            self.enabled.remove(&line);
        }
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
