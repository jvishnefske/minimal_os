//! aarch64 on QEMU's `virt` machine: Image boot at EL1, PL011 console, GICv2,
//! the generic timer, the PL031 real-time clock, PSCI and semihosting.
//!
//! Boot path: QEMU's `-kernel` loads the flat Image (boot.s starts with the
//! Linux arm64 header), passes the device tree in x0 and puts the initrd
//! and the command line in `/chosen`. Device addresses are those of the
//! `virt` machine; only memory, initrd and bootargs are read from the tree.
//!
//! Interrupts: the kernel runs with them masked (PSTATE.I set). One ends a
//! stay in user mode (the EL0 IRQ vector) or the `wfi` in `idle`; in both
//! cases it is still pending at the GIC, and `irq_claim` acknowledges it
//! there (GICC_IAR) for the portable dispatcher.

use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicBool, Ordering};

use mos_core::fdt;
use mos_core::irq::{Lines, Raised, gic};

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

const UART: u64 = 0x0900_0000;
const RTC: u64 = 0x0901_0000;
const GICD: u64 = 0x0800_0000;
const GICC: u64 = 0x0801_0000;
/// The virtual timer's interrupt (PPI 11).
const TIMER_INTID: u32 = 27;
/// The PL011's interrupt: shared peripheral interrupt 1 of the `virt`
/// machine, INTID 32 + 1. Fixed here like the UART's address: the kernel
/// does not read device nodes from the device tree.
const UART_INTID: u32 = 33;
/// The priority given to both interrupts (anything below the mask of 0xff).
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
    // SAFETY: `addr` is a register of a device of the `virt` machine, inside
    // the device block of the linear mapping (boot.s); a volatile 32-bit
    // read is how these registers are accessed.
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

/// Write a byte to the serial console.
pub fn console_put(b: u8) {
    while mmio_read(UART + 0x18) & 0x20 != 0 {}
    mmio_write(UART, b as u32);
}

/// A byte received on the serial console, if any. Reading the last one
/// makes the UART drop both of its receive interrupts.
pub fn console_get() -> Option<u8> {
    (mmio_read(UART + 0x18) & 0x10 == 0).then(|| mmio_read(UART) as u8)
}

/// Make the UART interrupt on received data (UARTIMSC), or stop.
pub fn console_rx_irq(on: bool) {
    mmio_write(UART + 0x38, if on { UART_INT_RX | UART_INT_RT } else { 0 });
}

/// Seconds since the Unix epoch, from the PL031 real-time clock.
pub fn rtc_seconds() -> u64 {
    mmio_read(RTC) as u64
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

/// The lines of the timer and the console UART.
pub fn irq_lines() -> Lines {
    Lines { timer: TIMER_INTID, console: UART_INTID }
}

/// Nothing to record: the interrupt that ended a stay in user mode is
/// still pending at the GIC, where `irq_claim` finds it.
pub fn irq_from_user(_frame: &Frame) {}

/// Acknowledge the highest-priority pending interrupt at the GIC. `None`
/// when there is none (INTID 1023), in which case nothing is to be ended.
pub fn irq_claim() -> Option<Raised> {
    gic::intid(mmio_read(GICC + 0xc)).map(Raised::Line)
}

/// End of interrupt for a claimed line; for the timer, after programming
/// the next tick (which is what makes the timer drop its request).
pub fn irq_end(line: u32) {
    if line == TIMER_INTID {
        arm_timer();
    }
    mmio_write(GICC + 0x10, line);
}

/// Enable or disable a line at the distributor (GICD_ISENABLER/ICENABLER).
pub fn irq_set_enabled(line: u32, on: bool) {
    if let Some((index, bit)) = gic::bit(line) {
        mmio_write(GICD + if on { 0x100 } else { 0x180 } + 4 * index, bit);
    }
}

/// Set one byte of a one-byte-per-interrupt distributor register bank.
fn gicd_set_byte(bank: u64, line: u32, value: u32) {
    if let Some((index, shift)) = gic::byte(line) {
        let reg = GICD + bank + 4 * index;
        mmio_write(reg, mmio_read(reg) & !(0xff << shift) | value << shift);
    }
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

fn init_devices() {
    // PL011: enable transmit and receive (QEMU needs no baud rate), no
    // interrupts yet (`console_rx_irq` turns the receive ones on). The line
    // control register is not written: QEMU needs nothing from it, and
    // changing its FIFO-enable bit could discard input that arrived before
    // the kernel started.
    mmio_write(UART + 0x38, 0);
    mmio_write(UART + 0x30, 0x301);
    // GICv2: one priority for both interrupts; the UART's shared interrupt
    // goes to this CPU and is level triggered (configuration bits 00)
    gicd_set_byte(0x400, TIMER_INTID, IRQ_PRIORITY);
    gicd_set_byte(0x400, UART_INTID, IRQ_PRIORITY);
    gicd_set_byte(0x800, UART_INTID, 1);
    let config = GICD + 0xc00 + 4 * (UART_INTID / 16) as u64;
    mmio_write(config, mmio_read(config) & !(0b11 << (UART_INTID % 16 * 2)));
    // enable the distributor and the CPU interface, accept every priority,
    // enable the virtual timer's interrupt (the UART's is enabled through
    // `irq_set_enabled` once the kernel is ready for it)
    mmio_write(GICD, 1);
    irq_set_enabled(TIMER_INTID, true);
    mmio_write(GICC + 4, 0xff);
    mmio_write(GICC, 1);
    arm_timer();
}

/// Called from boot.s with the MMU on and the physical address of the
/// device tree.
#[unsafe(no_mangle)]
extern "C" fn aarch64_start(dtb: u64) -> ! {
    init_devices();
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
