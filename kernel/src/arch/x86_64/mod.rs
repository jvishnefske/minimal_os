//! x86_64: PVH boot, GDT/IDT/TSS, `syscall`, the 8259 PIC and 8254 PIT, the
//! 16550 serial console, the TSC clock and the CMOS real-time clock.
//!
//! Boot path: QEMU's `-kernel` loads the ELF and, finding the PVH note,
//! enters `pvh_start` (boot.s) in 32-bit protected mode. No GRUB, no
//! assembler outside rustc, no disk image.
//!
//! Devices are the fixed legacy ones of the PC: this platform hands the
//! kernel no device tree, and the kernel reads no other firmware table.
//! Finding more would take ACPI (the MADT for an APIC, the DSDT's AML for
//! device resources) or enumerating PCI configuration space.
//!
//! Interrupts: the two 8259s deliver lines 0 to 15 as vectors 32 to 47.
//! The kernel runs with them masked (IF clear); one is taken from user mode
//! (its vector is in the frame) or inside `idle` (trap.s records its line
//! in `IRQ_PENDING`). Either way it is in service at the 8259 until
//! [`Chip::end`]; [`Chip::claim`] hands the recorded lines to the portable
//! dispatcher one by one. [`Chip`] is the machine's irq domain and
//! controller: a specifier is the legacy ISA line, edge triggered, and
//! nothing more until there is an APIC.

use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use mos_core::arch::x86;
use mos_core::dev::platform::DeviceTree;
use mos_core::hal::IrqSpec;
use mos_core::irq::domain::Isa;
use mos_core::irq::{IrqError, Line, Raised, pic};
use mos_core::pvh;

use crate::{BootInfo, klog};

global_asm!(include_str!("boot.s"), options(att_syntax));
global_asm!(include_str!("trap.s"), options(att_syntax));

/// Architecture name for the boot banner.
pub const NAME: &str = "x86_64";
/// The user register frame.
pub type Frame = mos_core::arch::X86Frame;
/// Physical memory is mapped at this virtual offset.
pub const PHYS_OFFSET: u64 = 0xffff_8000_0000_0000;
/// The linear mapping covers physical addresses below this (see boot.s).
pub const PHYS_LIMIT: u64 = 4 << 30;

const COM1: u16 = 0x3f8;
/// Command and data (mask) ports of the master and the slave 8259.
const PIC1: u16 = 0x20;
const PIC2: u16 = 0xa0;
/// The edge/level control registers of the two 8259s.
const ELCR1: u16 = 0x4d0;
const ELCR2: u16 = 0x4d1;
/// The vector of 8259 line 0.
const PIC_VECTOR: u32 = 32;
/// 8259 lines: the 8254 timer and the first serial port.
const TIMER_LINE: u32 = 0;
const COM1_LINE: u32 = 4;
const TICK_HZ: u64 = 1000;
const PIT_HZ: u64 = 1_193_182;

// Written by the assembly in trap.s; the kernel is single-CPU and these are
// only touched with interrupts off.
#[unsafe(no_mangle)]
static KERNEL_RSP: AtomicU64 = AtomicU64::new(0);
#[unsafe(no_mangle)]
static CUR_FRAME: AtomicU64 = AtomicU64::new(0);
#[unsafe(no_mangle)]
static SCRATCH_RSP: AtomicU64 = AtomicU64::new(0);
/// 8259 lines taken and not yet claimed: bit N is line N.
#[unsafe(no_mangle)]
static IRQ_PENDING: AtomicU32 = AtomicU32::new(0);
/// A vector taken from user mode that is not an 8259 line (0: none).
static OTHER_VECTOR: AtomicU32 = AtomicU32::new(0);

static TSC_HZ: AtomicU64 = AtomicU64::new(1);
static TSC_BOOT: AtomicU64 = AtomicU64::new(0);

unsafe extern "C" {
    /// Run user code from `frame` until it traps; see trap.s.
    pub fn enter_user(frame: *mut Frame);
    fn syscall_entry();
    static isr_stubs: u8;
    static boot_pml4: u8;
    static __kernel_phys_start: u8;
    static __kernel_phys_end: u8;
    static __interrupt_stack_top: u8;
}

fn outb(port: u16, v: u8) {
    // SAFETY: port I/O to devices this module owns (PIC, PIT, UART, CMOS,
    // QEMU's exit devices) has no memory-safety effect.
    unsafe { asm!("out dx, al", in("dx") port, in("al") v, options(nomem, nostack, preserves_flags)) };
}

fn inb(port: u16) -> u8 {
    let v: u8;
    // SAFETY: as for `outb`.
    unsafe { asm!("in al, dx", in("dx") port, out("al") v, options(nomem, nostack, preserves_flags)) };
    v
}

fn wrmsr(msr: u32, v: u64) {
    // SAFETY: only called with the MSRs of the syscall mechanism and values
    // that are valid for them (kernel entry point, selector layout, flag mask).
    unsafe { asm!("wrmsr", in("ecx") msr, in("eax") v as u32, in("edx") (v >> 32) as u32, options(nomem, nostack, preserves_flags)) };
}

/// The CPU's cycle counter.
pub fn cycles() -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: rdtsc only reads the time-stamp counter.
    unsafe { asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags)) };
    (hi as u64) << 32 | lo as u64
}

/// Nanoseconds since boot.
pub fn now_ns() -> u64 {
    let ticks = cycles().wrapping_sub(TSC_BOOT.load(Ordering::Relaxed));
    (ticks as u128 * 1_000_000_000 / TSC_HZ.load(Ordering::Relaxed) as u128) as u64
}

/// Write a byte to the serial console.
pub fn console_put(b: u8) {
    while inb(COM1 + 5) & 0x20 == 0 {}
    outb(COM1, b);
}

/// A byte received on the serial console, if any. Reading the last one
/// makes the UART drop its interrupt request.
pub fn console_get() -> Option<u8> {
    (inb(COM1 + 5) & 1 != 0).then(|| inb(COM1))
}

/// Make the UART interrupt when it holds received data (IER bit 0), or stop.
pub fn console_rx_irq(on: bool) {
    outb(COM1 + 1, on as u8);
}

fn cmos(reg: u8) -> u8 {
    outb(0x70, reg);
    inb(0x71)
}

/// Seconds since the Unix epoch, from the CMOS real-time clock (UTC).
fn rtc_seconds() -> u64 {
    while cmos(0x0a) & 0x80 != 0 {}
    let binary = cmos(0x0b) & 4 != 0;
    let rd = |reg| {
        let v = cmos(reg);
        if binary { v as u64 } else { ((v >> 4) * 10 + (v & 15)) as u64 }
    };
    let (sec, min, hour, day, month, year) = (rd(0), rd(2), rd(4), rd(7), rd(8), 2000 + rd(9));
    // days since 1970-01-01 (civil-from-days, inverted)
    let (y, m) = if month <= 2 { (year - 1, month + 9) } else { (year, month - 3) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (m * 306 + 5) / 10 + day - 1 - 719_468;
    ((days * 24 + hour) * 60 + min) * 60 + sec
}

/// `AT_HWCAP`: CPUID leaf 1 EDX, as Linux reports it.
pub fn hwcap() -> (u64, u64) {
    (core::arch::x86_64::__cpuid(1).edx as u64, 0)
}

/// Load a new top-level page table (which also flushes the TLB).
///
/// # Safety
/// `root` must be a PML4 whose upper half maps the kernel.
pub unsafe fn switch_space(root: u64) {
    // SAFETY: per the contract the kernel stays mapped across the switch.
    unsafe { asm!("mov cr3, {}", in(reg) root, options(nostack, preserves_flags)) };
}

/// No register window is accepted for drivers: the linear mapping maps
/// everything as ordinary memory, and the `pc` machine has no virtio-mmio
/// slots (spec 02, VM-2).
pub fn is_device_memory(_start: u64, _end: u64) -> bool {
    false
}

/// Order memory and device accesses for drivers.
pub fn barrier(kind: mos_core::hal::Barrier) {
    use mos_core::hal::Barrier;
    // SAFETY: fences only order earlier memory accesses before later ones.
    unsafe {
        match kind {
            Barrier::Write => asm!("sfence", options(nostack, preserves_flags)),
            Barrier::Read => asm!("lfence", options(nostack, preserves_flags)),
            Barrier::Full => asm!("mfence", options(nostack, preserves_flags)),
        }
    }
}

/// Record the interrupt that ended a stay in user mode, for [`Chip::claim`].
pub fn irq_from_user(frame: &Frame) {
    let vector = frame.regs[x86::VECTOR] as u32;
    match vector.checked_sub(PIC_VECTOR) {
        Some(line) if line < 16 => IRQ_PENDING.store(IRQ_PENDING.load(Ordering::Relaxed) | 1 << line, Ordering::Relaxed),
        _ => OTHER_VECTOR.store(vector, Ordering::Relaxed),
    }
}

/// The machine's interrupt controller and irq domain: the pair of 8259s
/// and the legacy ISA lines. The interrupts of the two built-in sources are
/// the PC's fixed ones.
pub struct Chip;

impl Chip {
    /// The irq domain: a specifier is the ISA line.
    pub fn resolve(&self, spec: &IrqSpec) -> Result<Line, IrqError> {
        Isa.translate(spec)
    }

    /// Give a line the trigger mode its specifier asked for, in the
    /// edge/level control registers, and check that the register took it.
    /// The line stays masked.
    pub fn configure(&mut self, line: Line) -> Result<(), IrqError> {
        if let Some(w) = pic::configure(line.number, line.trigger)? {
            let port = if w.high { ELCR2 } else { ELCR1 };
            let now = inb(port);
            outb(port, if w.level { now | w.bit } else { now & !w.bit });
            if (inb(port) & w.bit != 0) != w.level {
                return Err(IrqError::BadTrigger);
            }
        }
        Ok(())
    }

    /// Unmask or mask a line at the 8259s.
    pub fn set_enabled(&mut self, line: u32, on: bool) {
        let Some((slave, bit)) = pic::mask_bit(line) else { return };
        let port = if slave { PIC2 + 1 } else { PIC1 + 1 };
        let mask = inb(port);
        outb(port, if on { mask & !bit } else { mask | bit });
        if slave && on {
            // a slave line reaches the CPU through the master's cascade line
            outb(PIC1 + 1, inb(PIC1 + 1) & !(1 << pic::CASCADE));
        }
    }

    /// The next interrupt that was taken and not handled yet. An 8259 line
    /// is reported by its line number, any other vector by the vector
    /// number (which no line has); a line 7 or 15 that is not in service is
    /// spurious.
    pub fn claim(&mut self) -> Option<Raised> {
        let other = OTHER_VECTOR.swap(0, Ordering::Relaxed);
        if other != 0 {
            return Some(Raised::Line(other));
        }
        let pending = IRQ_PENDING.load(Ordering::Relaxed);
        if pending == 0 {
            return None;
        }
        let line = pending.trailing_zeros();
        IRQ_PENDING.store(pending & !(1 << line), Ordering::Relaxed);
        if line == 7 || line == 15 {
            // OCW3: the next read of each command port gives the in-service register
            outb(PIC1, 0x0b);
            outb(PIC2, 0x0b);
            let isr = (inb(PIC2) as u16) << 8 | inb(PIC1) as u16;
            if pic::is_spurious(line, isr) {
                if let Some(cmd) = pic::spurious_eoi(line) {
                    outb(PIC1, cmd);
                }
                return Some(Raised::Spurious);
            }
        }
        Some(Raised::Line(line))
    }

    /// End of interrupt for a claimed line (nothing for a vector that is
    /// not an 8259 line: there is no controller to tell).
    pub fn end(&mut self, line: u32) {
        let (slave, master) = pic::eoi(line);
        if let Some(cmd) = slave {
            outb(PIC2, cmd);
        }
        if let Some(cmd) = master {
            outb(PIC1, cmd);
        }
    }

    /// The 8254's interrupt: ISA line 0.
    pub fn timer_irq(&self) -> IrqSpec {
        IrqSpec::new(&[TIMER_LINE]).unwrap_or_default()
    }

    /// The first serial port's interrupt: ISA line 4.
    pub fn console_irq(&self) -> Option<IrqSpec> {
        IrqSpec::new(&[COM1_LINE])
    }

    /// Seconds since the Unix epoch, from the CMOS real-time clock.
    pub fn rtc_seconds(&self) -> u64 {
        rtc_seconds()
    }
}

/// The devices are the PC's fixed ones and were set up at entry
/// (`init_devices`): there is no firmware description to read.
pub fn init_platform(_tree: Option<&DeviceTree>) -> Chip {
    klog!("platform: fixed PC devices (8259, 8254, 16550 at {COM1:#x}); no firmware tables are read");
    Chip
}

/// Wait for the next interrupt.
pub fn idle() {
    // SAFETY: `sti; hlt` enables interrupts only for the halt; the handler
    // (kernel_trap in trap.s) touches nothing but IRQ_PENDING and returns
    // here, where interrupts are disabled again. A second line may get in
    // before the `cli`: IRQ_PENDING has a bit for each.
    // (No `nomem`: the handler that runs inside the halt writes that static.)
    unsafe { asm!("sti", "hlt", "cli", options(nostack)) };
}

/// Power off. With QEMU's `isa-debug-exit` device the process exits with
/// status `2 * code + 1`; otherwise the ACPI power-off port ends the run
/// with status 0.
pub fn shutdown(code: i32, _semihosting: bool) -> ! {
    outb(0xf4, code as u8);
    // SAFETY: a word write to QEMU's ACPI PM1a control port (S5 sleep).
    unsafe { asm!("out dx, ax", in("dx") 0x604u16, in("ax") 0x2000u16, options(nomem, nostack, preserves_flags)) };
    loop {
        // SAFETY: halting with interrupts off is the end of the line.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}

#[repr(C, packed)]
struct Tss {
    reserved0: u32,
    rsp: [u64; 3],
    reserved1: u64,
    ist: [u64; 7],
    reserved2: u64,
    reserved3: u16,
    iomap: u16,
}

#[repr(C, packed)]
struct DescPtr {
    limit: u16,
    base: u64,
}

struct Tables {
    gdt: [u64; 8],
    idt: [[u64; 2]; 256],
    tss: Tss,
}

struct TablesCell(core::cell::UnsafeCell<Tables>);
// SAFETY: written once during single-threaded boot, read-only (by the CPU)
// afterwards.
unsafe impl Sync for TablesCell {}

static TABLES: TablesCell = TablesCell(core::cell::UnsafeCell::new(Tables {
    gdt: [0; 8],
    idt: [[0; 2]; 256],
    tss: Tss { reserved0: 0, rsp: [0; 3], reserved1: 0, ist: [0; 7], reserved2: 0, reserved3: 0, iomap: 104 },
}));

fn init_tables() {
    // SAFETY: boot is single-threaded and nothing else references TABLES yet.
    let t = unsafe { &mut *TABLES.0.get() };
    let tss_addr = &raw const t.tss as u64;
    // the top of the stack reserved (in boot.s) for traps from user mode
    t.tss.rsp[0] = &raw const __interrupt_stack_top as u64;
    t.gdt = [
        0,
        0x00af_9a00_0000_ffff, // 0x08 kernel code
        0x00cf_9200_0000_ffff, // 0x10 kernel data
        0x00cf_f200_0000_ffff, // 0x18 user data (sysret base)
        0x00cf_f200_0000_ffff, // 0x20 user data
        0x00af_fa00_0000_ffff, // 0x28 user code
        // 0x30 TSS (available 64-bit TSS, two slots)
        0x0000_8900_0000_0067 | (tss_addr & 0xff_ffff) << 16 | (tss_addr >> 24 & 0xff) << 56,
        tss_addr >> 32,
    ];
    // the table of 256 16-byte stubs in trap.s
    let stubs = &raw const isr_stubs as u64;
    for (v, gate) in t.idt.iter_mut().enumerate() {
        let h = stubs + 16 * v as u64;
        // interrupt gate, kernel code segment; breakpoints may come from ring 3
        let dpl = if v == 3 || v == 4 { 3u64 } else { 0 };
        gate[0] = (h & 0xffff) | 0x08 << 16 | (0x8e00 | dpl << 13) << 32 | (h >> 16 & 0xffff) << 48;
        gate[1] = h >> 32;
    }
    let gdtr = DescPtr { limit: 63, base: t.gdt.as_ptr() as u64 };
    let idtr = DescPtr { limit: 4095, base: t.idt.as_ptr() as u64 };
    // SAFETY: the tables are static and correctly formed; the far return
    // reloads CS with the same kernel code selector the boot GDT used.
    unsafe {
        asm!(
            "lgdt [{gdtr}]",
            "lidt [{idtr}]",
            "push 0x08",
            "lea {tmp}, [rip + 2f]",
            "push {tmp}",
            "retfq",
            "2:",
            "mov ax, 0x10",
            "mov ds, ax",
            "mov es, ax",
            "mov ss, ax",
            "mov ax, 0x30",
            "ltr ax",
            gdtr = in(reg) &gdtr,
            idtr = in(reg) &idtr,
            tmp = out(reg) _,
            out("ax") _,
        );
    }
    wrmsr(0xc000_0081, 0x0018_0008 << 32); // STAR: syscall CS 0x08, sysret base 0x18
    wrmsr(0xc000_0082, syscall_entry as *const () as u64); // LSTAR
    wrmsr(0xc000_0084, 0x47700); // SFMASK: clear IF, DF, TF, NT, AC on entry
}

fn init_devices() {
    // 16550: 115200 8N1, interrupts off for now (`console_rx_irq` turns
    // the receive interrupt on once the kernel can handle it). The FIFO
    // control register is left alone: resetting the FIFOs would drop input
    // that arrived before the kernel started. MCR: DTR, RTS and OUT2, which
    // on a PC gates the UART's interrupt output to the 8259.
    outb(COM1 + 1, 0);
    outb(COM1 + 3, 0x80);
    outb(COM1, 1);
    outb(COM1 + 1, 0);
    outb(COM1 + 3, 3);
    outb(COM1 + 4, 0x0b);
    // 8259: remap lines 0-15 to vectors 32-47, every line masked (a line is
    // unmasked through `Chip::set_enabled` when its handler is registered)
    for (port, v) in [
        (PIC1, 0x11),
        (PIC2, 0x11),
        (PIC1 + 1, PIC_VECTOR as u8),
        (PIC2 + 1, PIC_VECTOR as u8 + 8),
        (PIC1 + 1, 1 << pic::CASCADE),
        (PIC2 + 1, pic::CASCADE as u8),
        (PIC1 + 1, 1),
        (PIC2 + 1, 1),
        (PIC1 + 1, 0xff),
        (PIC2 + 1, 0xff),
    ] {
        outb(port, v);
    }
    // calibrate the TSC against PIT channel 2 over 10 ms
    let count = (PIT_HZ / 100) as u16;
    outb(0x61, (inb(0x61) & !2) | 1);
    outb(0x43, 0xb0);
    outb(0x42, count as u8);
    outb(0x42, (count >> 8) as u8);
    let start = cycles();
    while inb(0x61) & 0x20 == 0 {}
    let hz = (cycles() - start) * 100;
    TSC_HZ.store(hz.max(1), Ordering::Relaxed);
    TSC_BOOT.store(start, Ordering::Relaxed);
    // 8254 channel 0: the scheduler tick
    let div = (PIT_HZ / TICK_HZ) as u16;
    outb(0x43, 0x34);
    outb(0x40, div as u8);
    outb(0x40, (div >> 8) as u8);
    // SAFETY: fninit resets the x87 state; SSE was enabled in boot.s.
    unsafe { asm!("fninit", options(nomem, nostack)) };
}

/// Called from boot.s in long mode with the physical address of the PVH
/// start info.
#[unsafe(no_mangle)]
extern "C" fn x86_start(start_info: u64) -> ! {
    init_devices();
    init_tables();
    // only for its view of physical memory: the kernel's machine is made
    // in `kmain`
    let mem = crate::machine::Machine::new(Chip);
    let Some(info) = pvh::parse(&mem, start_info) else {
        klog!("panic: no PVH start info at {start_info:#x}");
        shutdown(125, false);
    };
    // only memory below the end of the linear mapping is usable
    let mut ram = [(0u64, 0u64); pvh::MAX_RAM];
    let mut n = 0;
    for &(s, e) in &info.ram[..info.ram_count] {
        if s < PHYS_LIMIT {
            ram[n] = (s, e.min(PHYS_LIMIT));
            n += 1;
        }
    }
    // linker-script symbols delimiting the loaded kernel image
    let (kstart, kend) = (&raw const __kernel_phys_start as u64, &raw const __kernel_phys_end as u64);
    let cmdline = if info.cmdline == 0 {
        ""
    } else {
        // SAFETY: QEMU placed a NUL-terminated command line here, in low
        // memory that is reserved below and never reused.
        let bytes = unsafe { core::ffi::CStr::from_ptr(crate::machine::phys_to_virt(info.cmdline) as *const core::ffi::c_char) }.to_bytes();
        core::str::from_utf8(bytes).unwrap_or("")
    };
    // the first MiB holds firmware data, the start info and the command line
    let reserved = [(0, 0x10_0000), (kstart, kend), info.initrd.unwrap_or((0, 0))];
    // the boot PML4 from boot.s (linked at its physical address)
    let kernel_root = &raw const boot_pml4 as u64;
    crate::kmain(&BootInfo { ram: &ram[..n], reserved: &reserved, initrd: info.initrd, cmdline, kernel_root, dtb: None })
}

/// An exception in kernel mode: a kernel bug. Report and stop.
#[unsafe(no_mangle)]
extern "C" fn kernel_fault(vector: u64, error: u64, rip: u64, cr2: u64) -> ! {
    klog!("panic: kernel exception {vector} error {error:#x} at rip {rip:#x} cr2 {cr2:#x}");
    shutdown(125, false);
}
