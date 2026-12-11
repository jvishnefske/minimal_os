//! The `Hal` implementation: physical memory through the linear mapping,
//! the console and the clocks of the architecture layer.

use mos_core::hal::{Hal, PhysMem};

use crate::arch;

/// The kernel virtual address of physical address `pa`.
pub fn phys_to_virt(pa: u64) -> usize {
    (pa + arch::PHYS_OFFSET) as usize
}

/// The machine the kernel runs on.
pub struct Machine {
    boot_epoch_ns: u64,
}

impl Machine {
    /// Read the wall clock once; from then on time comes from the counter.
    pub fn new() -> Self {
        let epoch = arch::rtc_seconds().saturating_mul(1_000_000_000);
        Machine { boot_epoch_ns: epoch.saturating_sub(arch::now_ns()) }
    }
}

fn check(pa: u64, len: usize) {
    assert!(pa.checked_add(len as u64).is_some_and(|end| end <= arch::PHYS_LIMIT), "physical access outside the linear mapping: {pa:#x}+{len:#x}");
}

impl PhysMem for Machine {
    fn read(&self, pa: u64, buf: &mut [u8]) {
        check(pa, buf.len());
        // SAFETY: the range lies inside the linear mapping of physical
        // memory (checked above). mos-core only passes addresses of frames
        // it owns or page tables it built, which the kernel's own code and
        // data never overlap (they are reserved from the frame allocator).
        unsafe { core::ptr::copy_nonoverlapping(phys_to_virt(pa) as *const u8, buf.as_mut_ptr(), buf.len()) };
    }

    fn write(&mut self, pa: u64, data: &[u8]) {
        check(pa, data.len());
        // SAFETY: as in `read`; the frames written are owned by mos-core
        // (user pages and page tables), never Rust objects of the kernel.
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), phys_to_virt(pa) as *mut u8, data.len()) };
    }

    fn zero_frame(&mut self, pa: u64) {
        check(pa, 4096);
        // SAFETY: as in `write`.
        unsafe { core::ptr::write_bytes(phys_to_virt(pa) as *mut u8, 0, 4096) };
    }
}

impl Hal for Machine {
    type Frame = arch::Frame;

    fn console_write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            arch::console_put(b);
        }
    }

    fn console_read(&mut self) -> Option<u8> {
        arch::console_get()
    }

    fn now_ns(&self) -> u64 {
        arch::now_ns()
    }

    fn boot_epoch_ns(&self) -> u64 {
        self.boot_epoch_ns
    }

    fn entropy(&mut self) -> u64 {
        // the cycle counter at an unpredictable point of boot, mixed with
        // the wall clock; good enough to vary AT_RANDOM, not for keys
        arch::cycles() ^ self.boot_epoch_ns.rotate_left(17)
    }

    fn hwcap(&self) -> (u64, u64) {
        arch::hwcap()
    }
}
