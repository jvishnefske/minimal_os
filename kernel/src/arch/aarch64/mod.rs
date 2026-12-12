//! aarch64 on QEMU's `virt` machine: Image boot at EL1, PL011 console, GICv2,
//! the generic timer, the PL031 real-time clock, PSCI and semihosting.
//!
//! Boot path: QEMU's `-kernel` loads the flat Image (boot.s starts with the
//! Linux arm64 header), passes the device tree in x0 and puts the initrd
//! and the command line in `/chosen`.
//!
//! Devices come from the device tree ([`init_platform`]): the GIC's
//! registers and phandle, the virtual timer's interrupt, the console
//! UART's registers and interrupt, the real-time clock. The one address
//! compiled in is [`EARLY_UART`], for messages printed before the tree has
//! been read.
//!
//! Interrupts: the kernel runs with them masked (PSTATE.I set). One ends a
//! stay in user mode (the EL0 IRQ vector) or the `wfi` in `idle`; in both
//! cases it is still pending at the GIC, and [`Chip::claim`] acknowledges
//! it there (GICC_IAR) for the portable dispatcher. [`Chip`] is the
//! machine's irq domain and controller: it translates device-tree
//! specifiers with the GIC binding and programs each line's trigger mode,
//! priority and target when the line is requested.

use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use mos_core::dev::arm;
use mos_core::dev::platform::DeviceTree;
use mos_core::fdt;
use mos_core::hal::IrqSpec;
use mos_core::irq::domain::Gic;
use mos_core::irq::{IrqError, Line, Raised, gic};

use crate::{BootInfo, klog};

global_asm!(include_str!("boot.s"));
global_asm!(include_str!("trap.s"));

/// Architecture name for the boot banner.
pub const NAME: &str = "aarch64";
/// The user register frame.
pub type Frame = mos_core::arch::Aarch64Frame;
/// Physical memory is mapped at this virtual offset (TTBR1).
pub const PHYS_OFFSET: u64 = 0xffff_0000_0000_0000;
/// The linear mapping covers physical addresses below this (see boot.s).
pub const PHYS_LIMIT: u64 = 4 << 30;
/// Below this the linear mapping uses device memory attributes (boot.s).
const DEVICE_LIMIT: u64 = 1 << 30;

/// Whether the physical range `[start, end)` is mapped with device memory
/// attributes, so a driver's register window may lie there (spec 01, DM-3).
pub fn is_device_memory(start: u64, end: u64) -> bool {
    start < end && end <= DEVICE_LIMIT
}

/// EARLY CONSOLE FALLBACK: the PL011 of QEMU's `virt` machine. Used only
/// for what is printed before the device tree has been read (the heap does
/// not exist yet), and afterwards only if the tree names no usable console;
/// every other device address and interrupt comes from the tree.
const EARLY_UART: u64 = 0x0900_0000;
/// The console PL011's registers: the early fallback until
/// [`init_platform`] has found the console in the device tree.
static UART: AtomicU64 = AtomicU64::new(EARLY_UART);
/// The priority given to every interrupt (anything below the mask of 0xff).
const IRQ_PRIORITY: u32 = 0xa0;
/// PL011 interrupt bits: receive, and receive timeout (bytes waiting in
/// the FIFO below the trigger level).
const UART_INT_RX: u32 = 1 << 4;
const UART_INT_RT: u32 = 1 << 6;
const TICK_HZ: u64 = 1000;

static SEMIHOSTING: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    /// Run user code from `frame` until it traps; see trap.s.
    pub fn enter_user(frame: *mut Frame);
    static __kernel_start: u8;
    static __kernel_end: u8;
}

fn mmio_read(addr: u64) -> u32 {
    // SAFETY: `addr` is a register of one of this module's devices: an
    // offset below the size `device` checked (word aligned, inside the
    // device block of the linear mapping, boot.s) from a base that
    // `device` returned, or an offset inside the page at `EARLY_UART`,
    // which is in that block too. A volatile 32-bit read is how these
    // registers are accessed; it touches no Rust object.
    unsafe { core::ptr::read_volatile((addr + PHYS_OFFSET) as *const u32) }
}

fn mmio_write(addr: u64, v: u32) {
    // SAFETY: as for `mmio_read`.
    unsafe { core::ptr::write_volatile((addr + PHYS_OFFSET) as *mut u32, v) };
}

macro_rules! sysreg {
    ($name:literal) => {{
        let v: u64;
        // SAFETY: reading this system register has no side effects.
        unsafe { asm!(concat!("mrs {}, ", $name), out(reg) v, options(nomem, nostack, preserves_flags)) };
        v
    }};
}

/// The CPU's cycle counter (the virtual counter).
pub fn cycles() -> u64 {
    sysreg!("cntvct_el0")
}

/// Nanoseconds since boot.
pub fn now_ns() -> u64 {
    (cycles() as u128 * 1_000_000_000 / sysreg!("cntfrq_el0").max(1) as u128) as u64
}

fn uart() -> u64 {
    UART.load(Ordering::Relaxed)
}

/// Write a byte to the serial console.
pub fn console_put(b: u8) {
    while mmio_read(uart() + 0x18) & 0x20 != 0 {}
    mmio_write(uart(), b as u32);
}

/// A byte received on the serial console, if any. Reading the last one
/// makes the UART drop both of its receive interrupts: the line is level
/// triggered, and this is what quiets it before the end of interrupt.
pub fn console_get() -> Option<u8> {
    (mmio_read(uart() + 0x18) & 0x10 == 0).then(|| mmio_read(uart()) as u8)
}

/// Make the UART interrupt on received data (UARTIMSC), or stop.
pub fn console_rx_irq(on: bool) {
    mmio_write(uart() + 0x38, if on { UART_INT_RX | UART_INT_RT } else { 0 });
}

/// PL011: enable transmit and receive (QEMU needs no baud rate), no
/// interrupts yet (`console_rx_irq` turns the receive ones on). The line
/// control register is not written: QEMU needs nothing from it, and
/// changing its FIFO-enable bit could discard input that arrived before the
/// kernel started.
fn init_uart() {
    mmio_write(uart() + 0x38, 0);
    mmio_write(uart() + 0x30, 0x301);
}

/// `AT_HWCAP` as Linux reports it, from the ID registers.
pub fn hwcap() -> (u64, u64) {
    let isar0 = sysreg!("id_aa64isar0_el1");
    let field = |shift: u32| (isar0 >> shift) & 0xf;
    let mut cap = 0b11; // FP, ASIMD: the kernel requires and enables them
    cap |= u64::from(field(4) >= 1) << 3; // AES
    cap |= u64::from(field(4) >= 2) << 4; // PMULL
    cap |= u64::from(field(8) >= 1) << 5; // SHA1
    cap |= u64::from(field(12) >= 1) << 6; // SHA2
    cap |= u64::from(field(16) >= 1) << 7; // CRC32
    cap |= u64::from(field(20) >= 2) << 8; // ATOMICS
    (cap, 0)
}

/// Install a user page table (TTBR0) and flush the TLB and instruction
/// caches.
///
/// # Safety
/// `root` must be the top-level table of a well-formed user address space.
pub unsafe fn switch_space(root: u64) {
    // SAFETY: TTBR0 only maps user addresses; the kernel runs from TTBR1
    // and is unaffected by the switch.
    unsafe {
        asm!("msr ttbr0_el1, {}", "isb", "tlbi vmalle1", "ic iallu", "dsb nsh", "isb", in(reg) root, options(nostack, preserves_flags));
    }
}

fn arm_timer() {
    let ticks = sysreg!("cntfrq_el0") / TICK_HZ;
    // SAFETY: programs the EL1 virtual timer, which this kernel owns:
    // next expiry in one tick, enabled, unmasked.
    unsafe { asm!("msr cntv_tval_el0, {t}", "msr cntv_ctl_el0, {one}", t = in(reg) ticks, one = in(reg) 1u64, options(nomem, nostack, preserves_flags)) };
}

/// Order memory and device accesses for drivers: `dsb` with the matching
/// scope, which also orders accesses to device memory.
pub fn barrier(kind: mos_core::hal::Barrier) {
    use mos_core::hal::Barrier;
    // SAFETY: data synchronization barriers only wait for earlier accesses.
    unsafe {
        match kind {
            Barrier::Write => asm!("dsb st", options(nostack, preserves_flags)),
            Barrier::Read => asm!("dsb ld", options(nostack, preserves_flags)),
            Barrier::Full => asm!("dsb sy", options(nostack, preserves_flags)),
        }
    }
}

/// Nothing to record: the interrupt that ended a stay in user mode is
/// still pending at the GIC, where [`Chip::claim`] finds it.
pub fn irq_from_user(_frame: &Frame) {}

/// The machine's interrupt controller and irq domain, and the fixed
/// devices found with it: all of it read from the device tree.
pub struct Chip {
    /// the distributor's registers
    gicd: u64,
    /// the CPU interface's registers
    gicc: u64,
    /// how the GIC's node turns a specifier into an INTID and trigger mode
    domain: Gic,
    /// the virtual timer's interrupt, as the tree describes it
    timer: IrqSpec,
    /// its INTID: `end` re-arms the timer for this line
    timer_line: u32,
    /// the console UART's interrupt, if the tree names one
    console: Option<IrqSpec>,
    /// the PL031's registers, if there is one
    rtc: Option<u64>,
}

impl Chip {
    /// The irq domain: the GIC's device-tree binding.
    pub fn resolve(&self, spec: &IrqSpec) -> Result<Line, IrqError> {
        self.domain.translate(spec)
    }

    /// Program a line before it is enabled: its priority, this CPU as the
    /// target of a shared interrupt, and the trigger mode its specifier
    /// asked for (GICD_ICFGR). A shared interrupt must take the mode; for a
    /// private one the GIC architecture lets the hardware fix it, so the
    /// write is attempted and what the register then holds is accepted.
    pub fn configure(&mut self, line: Line) -> Result<(), IrqError> {
        let shared = line.number >= gic::FIRST_SHARED;
        let (index, shift) = gic::config(line.number).ok_or(IrqError::BadSpec)?;
        let reg = self.gicd + 0xc00 + 4 * index;
        let want = gic::config_bits(line.trigger) << shift;
        mmio_write(reg, mmio_read(reg) & !(0b11 << shift) | want);
        if shared && mmio_read(reg) & (0b10 << shift) != want {
            return Err(IrqError::BadTrigger);
        }
        self.set_byte(0x400, line.number, IRQ_PRIORITY);
        if shared {
            self.set_byte(0x800, line.number, 1);
        }
        Ok(())
    }

    /// Set one byte of a one-byte-per-interrupt distributor register bank.
    fn set_byte(&self, bank: u64, line: u32, value: u32) {
        if let Some((index, shift)) = gic::byte(line) {
            let reg = self.gicd + bank + 4 * index;
            mmio_write(reg, mmio_read(reg) & !(0xff << shift) | value << shift);
        }
    }

    /// Enable or disable a line at the distributor
    /// (GICD_ISENABLER/ICENABLER).
    pub fn set_enabled(&mut self, line: u32, on: bool) {
        if let Some((index, bit)) = gic::bit(line) {
            mmio_write(self.gicd + if on { 0x100 } else { 0x180 } + 4 * index, bit);
        }
    }

    /// Acknowledge the highest-priority pending interrupt at the GIC.
    /// `None` when there is none (INTID 1023), in which case nothing is to
    /// be ended.
    pub fn claim(&mut self) -> Option<Raised> {
        gic::intid(mmio_read(self.gicc + 0xc)).map(Raised::Line)
    }

    /// End of interrupt for a claimed line; for the timer, after
    /// programming the next tick (which is what makes the timer, a
    /// level-triggered source, drop its request).
    pub fn end(&mut self, line: u32) {
        if self.timer_line == line {
            arm_timer();
        }
        mmio_write(self.gicc + 0x10, line);
    }

    /// The virtual timer's interrupt.
    pub fn timer_irq(&self) -> IrqSpec {
        self.timer
    }

    /// The console UART's interrupt.
    pub fn console_irq(&self) -> Option<IrqSpec> {
        self.console
    }

    /// Seconds since the Unix epoch, from the PL031 real-time clock (0
    /// without one).
    pub fn rtc_seconds(&self) -> u64 {
        self.rtc.map_or(0, |rtc| mmio_read(rtc) as u64)
    }
}

/// The size of the register block this module uses of each device: the
/// offsets it accesses all lie below it.
const GICD_SIZE: u64 = 0x1000;
const GICC_SIZE: u64 = 0x20;
const UART_SIZE: u64 = 0x40;
const RTC_SIZE: u64 = 4;

/// A device's register block as the device tree gives it, if this module
/// may access `need` bytes of registers there: the block is word aligned,
/// at least that large, and the linear mapping maps all of it as device
/// memory. The tree is firmware data: nothing in it is taken on trust
/// before it becomes an address.
fn device(regs: (u64, u64), need: u64) -> Option<u64> {
    let (base, size) = regs;
    let end = base.checked_add(size)?;
    (base.is_multiple_of(4) && size >= need && is_device_memory(base, end)).then_some(base)
}

/// Find the machine's fixed devices in the device tree and bring the
/// interrupt controller up: every line masked, not pending and not active,
/// whatever the firmware left behind (a line is configured and enabled when
/// somebody requests it), distributor and CPU interface on, every priority
/// accepted, the first tick armed. A tree without a usable interrupt
/// controller or timer interrupt ends the boot here: there is nothing to
/// schedule with.
pub fn init_platform(tree: Option<&DeviceTree>) -> Chip {
    let found = tree.ok_or("the device tree is unusable").and_then(arm::describe);
    let p = match found {
        Ok(p) => p,
        Err(why) => {
            klog!("panic: {why}");
            shutdown(125, false);
        }
    };
    let (Some(gicd), Some(gicc)) = (device(p.gic.dist, GICD_SIZE), device(p.gic.cpu, GICC_SIZE)) else {
        klog!("panic: the registers of the interrupt controller {} are not usable device memory", p.gic.path);
        shutdown(125, false);
    };
    klog!("platform: gic {}: distributor {gicd:#x}, cpu interface {gicc:#x}", p.gic.path);
    let domain = Gic { phandle: p.gic.phandle };
    let timer_line = match domain.translate(&p.timer) {
        Ok(line) => line.number,
        Err(e) => {
            klog!("panic: the timer's interrupt {:x?} is not one of the interrupt controller's: {e:?}", p.timer.as_slice());
            shutdown(125, false);
        }
    };
    let console = match p.console.as_ref().map(|c| (c, device(c.regs, UART_SIZE))) {
        Some((c, Some(base))) => {
            UART.store(base, Ordering::Relaxed);
            init_uart();
            klog!("platform: console {} at {base:#x}", c.path);
            c.irq
        }
        Some((c, None)) => {
            klog!("platform: the registers of console {} are not usable device memory: staying on the early console at {EARLY_UART:#x}, without input", c.path);
            None
        }
        None => {
            klog!("platform: no console in the device tree: staying on the early console at {EARLY_UART:#x}, without input");
            None
        }
    };
    // GICD_TYPER says how many banks of 32 lines the distributor has; in
    // each, disable every line (ICENABLER) and clear what is pending
    // (ICPENDR) or active (ICACTIVER)
    for bank in 0..=u64::from(mmio_read(gicd + 4) & 0x1f) {
        for clear in [0x180, 0x280, 0x380] {
            mmio_write(gicd + clear + 4 * bank, u32::MAX);
        }
    }
    mmio_write(gicd, 1);
    mmio_write(gicc + 4, 0xff);
    mmio_write(gicc, 1);
    arm_timer();
    Chip { gicd, gicc, domain, timer: p.timer, timer_line, console, rtc: p.rtc.and_then(|regs| device(regs, RTC_SIZE)) }
}

/// Wait for the next interrupt. Interrupts stay masked in the kernel: `wfi`
/// returns when one is pending, and the caller then claims it at the GIC.
pub fn idle() {
    // SAFETY: wfi only suspends the CPU until an interrupt is pending.
    unsafe { asm!("wfi", options(nomem, nostack, preserves_flags)) };
}

/// Power off. With semihosting (`mos.exit=semihosting`, QEMU `-semihosting`)
/// QEMU exits with status `code`; otherwise PSCI SYSTEM_OFF ends the run
/// with status 0.
pub fn shutdown(code: i32, semihosting: bool) -> ! {
    if semihosting || SEMIHOSTING.load(Ordering::Relaxed) {
        // SYS_EXIT with (ADP_Stopped_ApplicationExit, status)
        let block = [0x20026u64, code as u64];
        // SAFETY: the semihosting call convention: w0 = operation, x1 =
        // parameter block, `hlt #0xf000` traps to the host.
        unsafe { asm!("hlt #0xf000", inout("x0") 0x18u64 => _, in("x1") block.as_ptr(), options(nostack)) };
    }
    // SAFETY: PSCI SYSTEM_OFF through the hypervisor call conduit QEMU's
    // virt machine provides; it does not return.
    unsafe { asm!("hvc #0", inout("x0") 0x8400_0008u64 => _, out("x1") _, out("x2") _, out("x3") _, options(nomem, nostack)) };
    loop {
        // SAFETY: nothing left to do but wait.
        unsafe { asm!("wfi", options(nomem, nostack, preserves_flags)) };
    }
}

/// Called from boot.s with the MMU on and the physical address of the
/// device tree.
#[unsafe(no_mangle)]
extern "C" fn aarch64_start(dtb: u64) -> ! {
    // the early console: everything else waits for the device tree
    init_uart();
    let virt = crate::machine::phys_to_virt(dtb) as *const u8;
    // SAFETY: QEMU placed a device tree at `dtb`, inside RAM and therefore
    // inside the linear mapping; its header gives the total size. The range
    // is reserved below and never written.
    let header = unsafe { core::slice::from_raw_parts(virt, 8) };
    let size = fdt::total_size(header).unwrap_or(0);
    // SAFETY: as above, now for the whole blob.
    let blob = unsafe { core::slice::from_raw_parts(virt, size) };
    let Some(info) = fdt::boot_info(blob) else {
        klog!("panic: no device tree at {dtb:#x}");
        shutdown(125, false);
    };
    // the heap does not exist yet, so no `Cmdline::parse` here
    SEMIHOSTING.store(info.bootargs.split_whitespace().any(|w| w == "mos.exit=semihosting"), Ordering::Relaxed);
    let mut ram = [(0u64, 0u64); fdt::MAX_MEMORY];
    let mut n = 0;
    for &(base, len) in &info.memory[..info.memory_count] {
        if base < PHYS_LIMIT {
            ram[n] = (base, base.saturating_add(len).min(PHYS_LIMIT));
            n += 1;
        }
    }
    // linker-script symbols delimiting the kernel image (virtual addresses)
    let (kstart, kend) = (&raw const __kernel_start as u64 - PHYS_OFFSET, &raw const __kernel_end as u64 - PHYS_OFFSET);
    let reserved = [(kstart, kend), (dtb, dtb + size as u64), info.initrd.unwrap_or((0, 0))];
    crate::kmain(&BootInfo { ram: &ram[..n], reserved: &reserved, initrd: info.initrd, cmdline: info.bootargs, kernel_root: 0, dtb: Some(blob) })
}

/// An exception in kernel mode: a kernel bug. Report and stop.
#[unsafe(no_mangle)]
extern "C" fn kernel_fault(esr: u64, elr: u64, far: u64) -> ! {
    klog!("panic: kernel exception esr {esr:#x} at pc {elr:#x} far {far:#x}");
    shutdown(125, false);
}
