//! What the portable core needs from the machine.

use crate::arch::UserFrame;
use crate::irq::{IrqError, Line, Raised};

/// Access to physical memory through the kernel's linear mapping.
///
/// Addresses are physical; the core only passes addresses of frames it got
/// from the frame allocator or found in a page table it built.
pub trait PhysMem {
    /// Copy `buf.len()` bytes from physical address `pa`.
    fn read(&self, pa: u64, buf: &mut [u8]);
    /// Copy `data` to physical address `pa`.
    fn write(&mut self, pa: u64, data: &[u8]);
    /// Zero the 4 KiB frame at `pa`.
    fn zero_frame(&mut self, pa: u64) {
        self.write(pa, &[0u8; 4096]);
    }
    /// Read a little-endian word (a page-table entry).
    fn read_u64(&self, pa: u64) -> u64 {
        let mut b = [0u8; 8];
        self.read(pa, &mut b);
        u64::from_le_bytes(b)
    }
    /// Write a little-endian word (a page-table entry).
    fn write_u64(&mut self, pa: u64, v: u64) {
        self.write(pa, &v.to_le_bytes());
    }
}

/// The machine's interrupt controller and its irq domain. There is one
/// controller, and this is the only way to it: the kernel's dispatch loop,
/// the built-in sources and the driver model all enable, claim and end lines
/// through these five operations.
pub trait IrqChip {
    /// The irq domain: translate a firmware interrupt specifier into a line
    /// of this controller and the trigger mode the specifier asks for.
    fn irq_resolve(&self, spec: &IrqSpec) -> Result<Line, IrqError>;
    /// Program `line`'s trigger mode, and whatever else the controller
    /// needs before the line can be enabled (priority, target CPU). The
    /// line stays masked.
    fn irq_configure(&mut self, line: Line) -> Result<(), IrqError>;
    /// Unmask or mask `line` at the interrupt controller.
    fn irq_set_enabled(&mut self, line: u32, on: bool);
    /// The next pending interrupt, acknowledged at the controller; `None`
    /// when nothing is pending. A [`Raised::Line`] must be finished with
    /// [`IrqChip::irq_end`] before the controller offers the next one.
    fn irq_claim(&mut self) -> Option<Raised>;
    /// End of interrupt for a claimed `line` (for the timer line this also
    /// arms the next tick where the timer needs that).
    fn irq_end(&mut self, line: u32);
}

/// The machine underneath the kernel: what drivers need ([`DevIo`]), the
/// console, the clocks and the two interrupt sources the machine layer
/// drives itself.
pub trait Hal: DevIo + 'static {
    /// The register frame of this machine's user mode.
    type Frame: UserFrame;

    /// Write bytes to the console (serial port).
    fn console_write(&mut self, bytes: &[u8]);
    /// Take a received byte out of the console UART, if one is waiting.
    /// The console interrupt handler calls this until it returns `None`,
    /// which is what makes the UART withdraw its interrupt.
    fn console_read(&mut self) -> Option<u8>;
    /// Make the console UART interrupt when it has received bytes (or stop).
    fn console_rx_irq(&mut self, on: bool);
    /// The scheduler tick's interrupt, as firmware describes it.
    fn timer_irq(&self) -> IrqSpec;
    /// The console UART's interrupt, as firmware describes it; `None` when
    /// firmware names none (the console then has no input).
    fn console_irq(&self) -> Option<IrqSpec>;
    /// Nanoseconds since boot, monotonic.
    fn now_ns(&self) -> u64;
    /// Wall-clock time at boot, in nanoseconds since the Unix epoch.
    fn boot_epoch_ns(&self) -> u64;
    /// A word of boot entropy (not cryptographic; see the limitations).
    fn entropy(&mut self) -> u64;
    /// `AT_HWCAP` and `AT_HWCAP2` for the auxiliary vector.
    fn hwcap(&self) -> (u64, u64) {
        (0, 0)
    }
}

/// The width of a device register access.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Width {
    /// 8 bits
    W8 = 1,
    /// 16 bits
    W16 = 2,
    /// 32 bits
    W32 = 4,
    /// 64 bits
    W64 = 8,
}

impl Width {
    /// The access size in bytes.
    pub const fn bytes(self) -> u64 {
        self as u64
    }
    /// The largest value an access of this width carries.
    pub const fn max(self) -> u64 {
        match self {
            Width::W8 => 0xff,
            Width::W16 => 0xffff,
            Width::W32 => 0xffff_ffff,
            Width::W64 => u64::MAX,
        }
    }
}

/// A memory-ordering barrier between memory and device accesses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Barrier {
    /// earlier writes (to memory or registers) are visible before later ones
    Write,
    /// earlier reads complete before later reads
    Read,
    /// all earlier accesses complete before any later one
    Full,
}

/// An interrupt specifier as the platform's firmware describes it: the
/// cells of a device-tree `interrupts` entry and the interrupt controller
/// they are addressed to. Only that controller's irq domain
/// ([`IrqChip::irq_resolve`]) can say which line it names.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct IrqSpec {
    /// the specifier's cells; the first `len` are valid
    pub cells: [u32; 4],
    /// number of valid cells
    pub len: u8,
    /// the phandle of the specifier's interrupt parent (the device-tree
    /// node of the controller it is addressed to); 0 where the platform has
    /// one controller and no device tree (the fixed table of x86_64)
    pub parent: u32,
}

impl IrqSpec {
    /// A specifier from up to four cells (more are refused), addressed to
    /// the platform's only controller (parent 0).
    pub fn new(cells: &[u32]) -> Option<Self> {
        let mut s = IrqSpec { cells: [0; 4], len: u8::try_from(cells.len()).ok()?, parent: 0 };
        s.cells.get_mut(..cells.len())?.copy_from_slice(cells);
        Some(s)
    }
    /// The same cells, addressed to the controller with phandle `parent`.
    pub fn with_parent(mut self, parent: u32) -> Self {
        self.parent = parent;
        self
    }
    /// The valid cells.
    pub fn as_slice(&self) -> &[u32] {
        &self.cells[..self.len as usize]
    }
}

/// The privileged primitives device drivers need (clean-room spec 01,
/// DM-2): register accesses with device-memory semantics, barriers, a
/// clock, the interrupt controller and a log. Every register access must lie
/// inside a window the platform declared as device memory; the HAL refuses
/// anything else.
pub trait DevIo: PhysMem + IrqChip {
    /// Read the register at physical address `pa`; `None` if the access is
    /// not inside a declared device window.
    fn mmio_read(&mut self, pa: u64, width: Width) -> Option<u64>;
    /// Write the register at physical address `pa`; `false` if refused.
    fn mmio_write(&mut self, pa: u64, width: Width, value: u64) -> bool;
    /// Order memory and device accesses.
    fn barrier(&mut self, kind: Barrier);
    /// Nanoseconds since boot, monotonic (the same clock as [`Hal::now_ns`]).
    fn clock_ns(&self) -> u64;
    /// A kernel log line from the driver layer.
    fn log(&mut self, args: core::fmt::Arguments);
}
