//! The minimal_os kernel binary.
//!
//! Everything portable lives in `mos-core`; this crate is the machine layer:
//! boot code, trap entry and exit, the console, the interrupt controller,
//! clocks and the physical memory window, for x86_64 (`arch/x86_64`) and
//! aarch64 (`arch/aarch64`). All `unsafe` in the kernel is here.

#![no_std]
#![no_main]

extern crate alloc;

#[cfg(target_arch = "aarch64")]
#[path = "arch/aarch64/mod.rs"]
mod arch;
#[cfg(target_arch = "x86_64")]
#[path = "arch/x86_64/mod.rs"]
mod arch;

mod devices;
mod heap;
mod machine;

use core::fmt::Write;

use mos_core::arch::{Trap, UserFrame};
use mos_core::cmdline::Cmdline;
use mos_core::dev::platform::DeviceTree;
use mos_core::kernel::{Kernel, Next};
use mos_core::mm::{FrameAlloc, plan};

use machine::Machine;

/// What the architecture's boot code found out about the machine.
pub struct BootInfo<'a> {
    /// usable RAM as `(start, end)` physical ranges
    pub ram: &'a [(u64, u64)],
    /// physical ranges that must not be handed out (kernel image, initrd,
    /// device tree, firmware areas)
    pub reserved: &'a [(u64, u64)],
    /// the initramfs, as a physical range
    pub initrd: Option<(u64, u64)>,
    /// the kernel command line
    pub cmdline: &'a str,
    /// the kernel's top-level page table (x86_64), or 0
    pub kernel_root: u64,
    /// the device tree, where the platform describes devices with one
    pub dtb: Option<&'a [u8]>,
}

/// Console output for kernel messages before (and outside) the `Kernel`.
pub struct Console;

impl Write for Console {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for b in s.bytes() {
            if b == b'\n' {
                arch::console_put(b'\r');
            }
            arch::console_put(b);
        }
        Ok(())
    }
}

/// Print a kernel message line.
#[macro_export]
macro_rules! klog {
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        let _ = write!($crate::Console, "[mos] ");
        let _ = writeln!($crate::Console, $($arg)*);
    }};
}

/// The architecture-independent part of boot, then the scheduling loop.
pub fn kmain(info: &BootInfo) -> ! {
    klog!("minimal_os {} on {}", env!("CARGO_PKG_VERSION"), arch::NAME);
    let total: u64 = info.ram.iter().map(|r| r.1 - r.0).sum();
    // a quarter of RAM for the kernel heap (tmpfs contents live there)
    let heap_size = (total / 4).clamp(8 << 20, 512 << 20);
    let Some(p) = plan::plan(info.ram, info.reserved, heap_size) else {
        klog!("panic: no room for a {} MiB heap in {} MiB of RAM", heap_size >> 20, total >> 20);
        arch::shutdown(125, false);
    };
    // SAFETY: the plan took this range from usable RAM that nothing else
    // uses (the reserved ranges are cut out), and it is mapped in the
    // kernel's linear mapping.
    unsafe { heap::init(machine::phys_to_virt(p.heap.0), (p.heap.1 - p.heap.0) as usize) };
    let lo = p.free().iter().map(|r| r.0).min().unwrap_or(0);
    let hi = p.free().iter().map(|r| r.1).max().unwrap_or(0);
    let mut frames = FrameAlloc::new(lo, hi);
    for &(s, e) in p.free() {
        frames.add_free(s, e);
    }
    klog!("memory: {} MiB RAM, {} MiB heap, {} free frames", total >> 20, heap_size >> 20, frames.free_frames());
    let cmdline = Cmdline::parse(info.cmdline);
    klog!("cmdline: {}", info.cmdline);
    let initrd: &'static [u8] = match info.initrd {
        // SAFETY: the boot loader placed the initrd in this range, the range
        // is reserved from the frame allocator and the heap, and it is never
        // written: the bytes are valid and immutable for the rest of the run.
        Some((s, e)) if e > s => unsafe { core::slice::from_raw_parts(machine::phys_to_virt(s) as *const u8, (e - s) as usize) },
        _ => &[],
    };
    let semihosting = cmdline.semihosting_exit;
    // The machine's devices, from firmware where the platform has a
    // description: first the ones the machine layer drives itself (the
    // interrupt controller, the timer, the console), then everything else,
    // for the driver model.
    let tree = info.dtb.and_then(DeviceTree::parse);
    let mut machine = Machine::new(arch::init_platform(tree.as_ref()));
    let nodes = tree.as_ref().map(|tree| devices::discover(&mut machine, tree, info.ram)).unwrap_or_default();
    let mut k = Kernel::new(machine, frames, info.kernel_root);
    if !nodes.is_empty() {
        k.add_devices(nodes);
    }
    if let Err(e) = k.boot(initrd, &cmdline) {
        klog!("panic: cannot start init: errno {}", e.0);
        arch::shutdown(125, semihosting);
    }
    let mut current_root = 0;
    loop {
        match k.schedule() {
            Next::Run(tid) => {
                let (Some(root), dirty) = (k.space_root(tid), k.take_tlb_dirty(tid)) else { continue };
                if root != current_root || dirty {
                    // SAFETY: `root` is the top-level table of a live address
                    // space built by mos-core, which (on x86_64) carries the
                    // kernel's own mappings in its upper half.
                    unsafe { arch::switch_space(root) };
                    current_root = root;
                }
                let Some(frame) = k.frame_mut(tid) else { continue };
                // SAFETY: the frame belongs to a thread set up by mos-core
                // (sanitized registers) and its address space is active.
                unsafe { arch::enter_user(frame) };
                // an interrupt ended the stay in user mode: dispatch it (and
                // whatever else is pending) before looking at the thread
                let irq = frame.trap() == Trap::Irq;
                if irq {
                    arch::irq_from_user(frame);
                    k.service_irqs(true);
                }
                k.handle_trap(tid);
            }
            Next::Idle => {
                arch::idle();
                k.service_irqs(false);
            }
            Next::Shutdown(code) => {
                // every driver quiesces its device before the power goes
                k.shutdown_devices();
                klog!("power off: exit status {code}");
                arch::shutdown(code, semihosting);
            }
        }
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    klog!("panic: {info}");
    arch::shutdown(125, false);
}
