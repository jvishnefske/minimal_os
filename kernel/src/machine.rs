//! The `Hal` implementation: physical memory through the linear mapping,
//! the console and the clocks of the architecture layer; the `IrqChip`
//! implementation, which is the architecture's interrupt controller and
//! irq domain ([`arch::Chip`]); and the `DevIo` implementation drivers use:
//! register access inside declared device windows, barriers, the clock and
//! the log.

use alloc::vec::Vec;

use mos_core::hal::{Barrier, DevIo, Hal, IrqChip, IrqSpec, PhysMem, Width};
use mos_core::irq::{IrqError, Line, Raised};

use crate::arch;

/// The kernel virtual address of physical address `pa`.
pub fn phys_to_virt(pa: u64) -> usize {
    (pa + arch::PHYS_OFFSET) as usize
}

/// The machine the kernel runs on.
pub struct Machine {
    boot_epoch_ns: u64,
    /// the interrupt controller and its irq domain
    chip: arch::Chip,
    /// register windows the platform declared as device memory
    windows: Vec<(u64, u64)>,
}

impl Machine {
    /// Read the wall clock once; from then on time comes from the counter.
    pub fn new(chip: arch::Chip) -> Self {
        let epoch = chip.rtc_seconds().saturating_mul(1_000_000_000);
        Machine { boot_epoch_ns: epoch.saturating_sub(arch::now_ns()), chip, windows: Vec::new() }
    }

    /// Declare a device's register window (spec 01, DM-3). Only windows
    /// the linear mapping maps with device memory attributes are accepted.
    pub fn declare_window(&mut self, base: u64, len: u64) -> bool {
        let ok = base.checked_add(len).is_some_and(|end| arch::is_device_memory(base, end));
        if ok {
            self.windows.push((base, len));
        }
        ok
    }

    /// Whether an access of `w` at `pa` is aligned and inside a declared
    /// window.
    fn in_window(&self, pa: u64, w: Width) -> bool {
        pa.is_multiple_of(w.bytes()) && self.windows.iter().any(|&(b, l)| pa >= b && pa.checked_add(w.bytes()).is_some_and(|end| end <= b + l))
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

    fn console_rx_irq(&mut self, on: bool) {
        arch::console_rx_irq(on);
    }

    fn timer_irq(&self) -> IrqSpec {
        self.chip.timer_irq()
    }

    fn console_irq(&self) -> Option<IrqSpec> {
        self.chip.console_irq()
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

impl IrqChip for Machine {
    fn irq_resolve(&self, spec: &IrqSpec) -> Result<Line, IrqError> {
        self.chip.resolve(spec)
    }

    fn irq_configure(&mut self, line: Line) -> Result<(), IrqError> {
        self.chip.configure(line)
    }

    fn irq_set_enabled(&mut self, line: u32, on: bool) {
        self.chip.set_enabled(line, on);
    }

    fn irq_claim(&mut self) -> Option<Raised> {
        self.chip.claim()
    }

    fn irq_end(&mut self, line: u32) {
        self.chip.end(line);
    }
}

impl DevIo for Machine {
    fn mmio_read(&mut self, pa: u64, width: Width) -> Option<u64> {
        if !self.in_window(pa, width) {
            return None;
        }
        let va = phys_to_virt(pa);
        // SAFETY: `pa` is aligned for the access and inside a window the
        // platform declared, which `declare_window` only accepts where the
        // linear mapping uses device memory attributes (aarch64 boot.s; no
        // window is accepted on x86_64). A
        // volatile access of the register's width is how device registers
        // are read; it touches no Rust object.
        Some(unsafe {
            match width {
                Width::W8 => u64::from(core::ptr::read_volatile(va as *const u8)),
                Width::W16 => u64::from(core::ptr::read_volatile(va as *const u16)),
                Width::W32 => u64::from(core::ptr::read_volatile(va as *const u32)),
                Width::W64 => core::ptr::read_volatile(va as *const u64),
            }
        })
    }

    fn mmio_write(&mut self, pa: u64, width: Width, value: u64) -> bool {
        if !self.in_window(pa, width) {
            return false;
        }
        let va = phys_to_virt(pa);
        // SAFETY: as in `mmio_read`; the value fits the width (the register
        // layer checks it, and the casts keep only the low bytes).
        unsafe {
            match width {
                Width::W8 => core::ptr::write_volatile(va as *mut u8, value as u8),
                Width::W16 => core::ptr::write_volatile(va as *mut u16, value as u16),
                Width::W32 => core::ptr::write_volatile(va as *mut u32, value as u32),
                Width::W64 => core::ptr::write_volatile(va as *mut u64, value),
            }
        }
        true
    }

    fn barrier(&mut self, kind: Barrier) {
        arch::barrier(kind);
    }

    fn clock_ns(&self) -> u64 {
        arch::now_ns()
    }

    fn log(&mut self, args: core::fmt::Arguments) {
        crate::klog!("{args}");
    }
}
