// SPDX-License-Identifier: MIT
//! Where the fixed devices of an aarch64 machine are, read from its device
//! tree: the GICv2, the virtual timer's interrupt, the console UART and the
//! real-time clock. The machine layer needs these before any driver runs,
//! so they are found by rule here instead of through the driver model.
//!
//! The rules follow the device tree QEMU generates for its `virt` machine
//! and the bindings that tree uses (`arm,cortex-a15-gic`,
//! `arm,armv8-timer`, `arm,pl011`, `arm,pl031`).

use alloc::string::{String, ToString};

use super::platform::DeviceTree;
use crate::hal::IrqSpec;

/// The compatibility strings of a GICv2. QEMU's `virt` machine uses the
/// first. A GICv3 (`arm,gic-v3`) has other registers and is not accepted.
const GICV2: [&str; 2] = ["arm,cortex-a15-gic", "arm,gic-400"];
/// The compatibility strings of the generic timer.
const TIMER: [&str; 2] = ["arm,armv8-timer", "arm,armv7-timer"];
/// The compatibility string of the console UART.
const PL011: &str = "arm,pl011";
/// The compatibility string of the real-time clock.
const PL031: &str = "arm,pl031";
/// The virtual timer's place in the timer node's `interrupts`: they are, in
/// order, the secure physical, non-secure physical, virtual and hypervisor
/// timers.
const VIRTUAL_TIMER: usize = 2;

/// What the aarch64 machine layer needs from the device tree before any
/// driver runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Platform {
    /// the GICv2
    pub gic: Gic,
    /// the virtual timer's interrupt
    pub timer: IrqSpec,
    /// the console UART, if the tree names one
    pub console: Option<Uart>,
    /// the PL031 real-time clock's registers `(base, size)`, if there is one
    pub rtc: Option<(u64, u64)>,
}

/// A GICv2 interrupt controller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gic {
    /// the node's path
    pub path: String,
    /// the node's phandle: what interrupt specifiers addressed to this
    /// controller carry in [`IrqSpec::parent`]
    pub phandle: u32,
    /// the distributor's registers `(base, size)`
    pub dist: (u64, u64),
    /// the CPU interface's registers `(base, size)`
    pub cpu: (u64, u64),
}

/// A PL011 UART.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Uart {
    /// the node's path
    pub path: String,
    /// its registers `(base, size)`
    pub regs: (u64, u64),
    /// its interrupt, if it has one at the GIC
    pub irq: Option<IrqSpec>,
}

/// Whether the node is enabled and compatible with one of `names`.
fn usable(tree: &DeviceTree<'_>, path: &str, names: &[&str]) -> bool {
    tree.enabled(path) && tree.compatible(path).iter().any(|c| names.contains(&c.as_str()))
}

/// The node at `path` as a GICv2, if it is one that can be used: enabled,
/// an `interrupt-controller`, compatible with a GICv2 string, with a
/// phandle (interrupt specifiers name their controller by it) and with at
/// least two `reg` entries: the distributor, then the CPU interface. The
/// phandle must lead back to this node: in a broken tree that gives one
/// phandle to several nodes, a specifier carrying it may be another
/// node's, read with that node's `#interrupt-cells`.
fn gic_at(tree: &DeviceTree<'_>, path: &str) -> Option<Gic> {
    if !usable(tree, path, &GICV2) || !tree.is_interrupt_controller(path) {
        return None;
    }
    let phandle = tree.phandle(path).filter(|&ph| tree.by_phandle(ph) == Some(path))?;
    let reg = tree.reg(path)?;
    Some(Gic { path: path.to_string(), phandle, dist: *reg.first()?, cpu: *reg.get(1)? })
}

/// The GIC: the root node's interrupt parent if that is a usable GICv2
/// (see [`gic_at`]), otherwise the first usable GICv2 node in tree order.
fn gic(tree: &DeviceTree<'_>) -> Option<Gic> {
    tree.interrupt_parent("/").and_then(|path| gic_at(tree, path)).or_else(|| tree.paths().find_map(|path| gic_at(tree, path)))
}

/// The virtual timer's interrupt: the third `interrupts` entry of the
/// first enabled node compatible with `arm,armv8-timer` or
/// `arm,armv7-timer`, which must be addressed to `gic`.
fn timer(tree: &DeviceTree<'_>, gic: &Gic) -> Option<IrqSpec> {
    let path = tree.paths().find(|path| usable(tree, path, &TIMER))?;
    tree.interrupts(path).ok()?.get(VIRTUAL_TIMER).copied().filter(|irq| irq.parent == gic.phandle)
}

/// The console: the node `/chosen`'s `stdout-path` names if that is an
/// enabled PL011, otherwise the first enabled PL011 in tree order. Its
/// registers are its first `reg` entry (without a usable `reg` there is no
/// console); its interrupt is its first `interrupts` entry if that is
/// addressed to `gic`.
fn console(tree: &DeviceTree<'_>, gic: &Gic) -> Option<Uart> {
    let pl011 = |path: &&str| usable(tree, path, &[PL011]);
    let path = tree.stdout_path().filter(pl011).or_else(|| tree.paths().find(pl011))?;
    let regs = *tree.reg(path)?.first()?;
    let irq = tree.interrupts(path).ok().and_then(|irqs| irqs.first().copied()).filter(|irq| irq.parent == gic.phandle);
    Some(Uart { path: path.to_string(), regs, irq })
}

/// The real-time clock: the first `reg` entry of the first enabled PL031.
fn rtc(tree: &DeviceTree<'_>) -> Option<(u64, u64)> {
    tree.reg(tree.find_compatible(PL031)?)?.first().copied()
}

/// Find them. Errors are static strings for the boot log.
///
/// - The GIC is the root node's interrupt parent. It must be enabled, be an
///   `interrupt-controller`, have a phandle (that no earlier node shares),
///   be compatible with `arm,cortex-a15-gic` or `arm,gic-400` and have a
///   usable `reg` of at least two entries (the distributor, then the CPU
///   interface). If it is not all of that, the first node in tree order
///   that is takes its place. Without one: "no GICv2 interrupt controller
///   in the device tree".
/// - The timer interrupt is the third `interrupts` entry (the virtual
///   timer) of the first enabled node compatible with `arm,armv8-timer` or
///   `arm,armv7-timer`, and it must be addressed to that GIC. Otherwise:
///   "no virtual timer interrupt in the device tree".
/// - The console is the node `/chosen`'s `stdout-path` names if it is an
///   enabled `arm,pl011`, otherwise the first enabled `arm,pl011`; `None`
///   if there is none or its `reg` is unusable. Its interrupt is its first
///   `interrupts` entry if that is addressed to the GIC.
/// - The real-time clock is the first enabled `arm,pl031` node's first
///   `reg` entry.
pub fn describe(tree: &DeviceTree<'_>) -> Result<Platform, &'static str> {
    let gic = gic(tree).ok_or("no GICv2 interrupt controller in the device tree")?;
    let timer = timer(tree, &gic).ok_or("no virtual timer interrupt in the device tree")?;
    let console = console(tree, &gic);
    Ok(Platform { gic, timer, console, rtc: rtc(tree) })
}
