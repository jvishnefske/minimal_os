//! Fakes for the host unit tests: physical memory and a machine.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};

use crate::arch::UserFrame;
use crate::hal::{Hal, PhysMem};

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

/// A fake machine: memory, a console that records output, a clock the test
/// advances by hand.
pub struct FakeHal<F> {
    /// physical memory
    pub mem: FakeMem,
    /// everything written to the console
    pub out: Vec<u8>,
    /// bytes waiting to be read from the console
    pub input: VecDeque<u8>,
    /// the monotonic clock
    pub now: u64,
    seed: u64,
    _frame: core::marker::PhantomData<F>,
}

impl<F> Default for FakeHal<F> {
    fn default() -> Self {
        FakeHal { mem: FakeMem::default(), out: Vec::new(), input: VecDeque::new(), now: 1_000_000, seed: 7, _frame: core::marker::PhantomData }
    }
}

impl<F> FakeHal<F> {
    /// The console output so far, as text.
    pub fn output(&self) -> String {
        String::from_utf8_lossy(&self.out).into_owned()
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
