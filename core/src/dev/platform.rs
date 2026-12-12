// SPDX-License-Identifier: MIT
//! The platform bus: device records from the boot-time device tree (DM-4,
//! DM-7), following the Devicetree Specification's rules for
//! compatibility lists, `reg`, `#address-cells`, `#size-cells`, `ranges`,
//! `status`, `interrupts`, `interrupt-parent` and `#interrupt-cells`.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use super::{DevId, DeviceModel, Env, Identity, Resource};
use crate::fdt;
use crate::hal::{DevIo, IrqSpec};

/// A device node that becomes a platform record.
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    /// the node's path
    pub path: String,
    /// compatibility strings, most specific first
    pub compatible: Vec<String>,
    /// register windows (CPU physical addresses) then interrupt lines
    pub resources: Vec<Resource>,
}

#[derive(Default)]
struct Props<'a> {
    compatible: Option<&'a [u8]>,
    reg: Option<&'a [u8]>,
    interrupts: Option<&'a [u8]>,
    status: Option<&'a [u8]>,
    ranges: Option<&'a [u8]>,
    address_cells: Option<u32>,
    size_cells: Option<u32>,
    interrupt_cells: Option<u32>,
    interrupt_parent: Option<u32>,
    phandle: Option<u32>,
}

fn be32(v: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(v.try_into().ok()?))
}

/// A big-endian number of `cells` 32-bit cells (at most two).
fn number(v: &[u8], cells: u32) -> Option<u64> {
    if cells > 2 || v.len() != cells as usize * 4 {
        return None;
    }
    Some(v.iter().fold(0u64, |acc, &b| (acc << 8) | b as u64))
}

fn parent_of(path: &str) -> Option<&str> {
    if path == "/" {
        return None;
    }
    match path.rfind('/') {
        Some(0) => Some("/"),
        Some(i) => Some(&path[..i]),
        None => None,
    }
}

struct Tree<'a> {
    nodes: BTreeMap<String, Props<'a>>,
    order: Vec<String>,
}

impl<'a> Tree<'a> {
    fn props(&self, path: &str) -> Option<&Props<'a>> {
        self.nodes.get(path)
    }

    /// `(#address-cells, #size-cells)` a node gives its children
    /// (defaults 2 and 1).
    fn cells(&self, path: &str) -> (u32, u32) {
        let p = self.props(path);
        (p.and_then(|p| p.address_cells).unwrap_or(2), p.and_then(|p| p.size_cells).unwrap_or(1))
    }

    /// Translate a bus address of a child of `bus` up to a CPU physical
    /// address through each ancestor's `ranges`. `None` when some ancestor
    /// has no `ranges` (its children are not memory-mapped) or no range
    /// covers the address.
    fn translate(&self, mut bus: &str, mut addr: u64, size: u64) -> Option<u64> {
        while bus != "/" {
            let ranges = self.props(bus)?.ranges?;
            let parent = parent_of(bus)?;
            if !ranges.is_empty() {
                let (ca, cs) = self.cells(bus);
                let (pa, _) = self.cells(parent);
                let entry = ((ca + pa + cs) * 4) as usize;
                if entry == 0 || !ranges.len().is_multiple_of(entry) {
                    return None;
                }
                let mut hit = None;
                for e in ranges.chunks_exact(entry) {
                    let child = number(&e[..ca as usize * 4], ca)?;
                    let up = number(&e[ca as usize * 4..(ca + pa) as usize * 4], pa)?;
                    let len = number(&e[(ca + pa) as usize * 4..], cs)?;
                    if addr >= child && addr.checked_add(size)? <= child.checked_add(len)? {
                        hit = Some(up.checked_add(addr - child)?);
                        break;
                    }
                }
                addr = hit?;
            }
            bus = parent;
        }
        Some(addr)
    }

    /// The `#interrupt-cells` of the interrupt parent of `path`.
    fn interrupt_cells(&self, path: &str) -> Option<u32> {
        let mut at = Some(path);
        let mut parent = None;
        while let Some(p) = at {
            if let Some(ph) = self.props(p).and_then(|x| x.interrupt_parent) {
                parent = Some(ph);
                break;
            }
            at = parent_of(p);
        }
        let ph = parent?;
        self.nodes.values().find(|n| n.phandle == Some(ph))?.interrupt_cells
    }
}

fn parse(dtb: &[u8]) -> Option<Tree<'_>> {
    let mut tree = Tree { nodes: BTreeMap::new(), order: Vec::new() };
    fdt::walk(dtb, &mut |path, name, value| {
        if !tree.nodes.contains_key(path) {
            tree.order.push(path.to_string());
        }
        let p = tree.nodes.entry(path.to_string()).or_default();
        match name {
            "compatible" => p.compatible = Some(value),
            "reg" => p.reg = Some(value),
            "interrupts" => p.interrupts = Some(value),
            "status" => p.status = Some(value),
            "ranges" => p.ranges = Some(value),
            "#address-cells" => p.address_cells = be32(value),
            "#size-cells" => p.size_cells = be32(value),
            "#interrupt-cells" => p.interrupt_cells = be32(value),
            "interrupt-parent" => p.interrupt_parent = be32(value),
            "phandle" => p.phandle = be32(value),
            _ => {}
        }
    })?;
    Some(tree)
}

fn enabled(status: Option<&[u8]>) -> bool {
    match status {
        None => true,
        Some(s) => matches!(s.strip_suffix(&[0]).unwrap_or(s), b"okay" | b"ok"),
    }
}

fn strings(v: &[u8]) -> Option<Vec<String>> {
    let v = v.strip_suffix(&[0]).unwrap_or(v);
    v.split(|&b| b == 0).map(|s| core::str::from_utf8(s).ok().filter(|s| !s.is_empty()).map(String::from)).collect()
}

/// Find every enabled device-tree node with a compatibility list and a
/// memory-mapped register range (DM-4). Malformed nodes are reported
/// through `warn` and skipped (DM-7): a `reg` whose length does not match
/// the cell counts, a range that wraps around, or one that overlaps RAM or
/// an earlier device. Returns `None` only when the blob itself is unusable.
pub fn discover(dtb: &[u8], ram: &[(u64, u64)], warn: &mut dyn FnMut(&str, &str)) -> Option<Vec<Node>> {
    let tree = parse(dtb)?;
    let mut out: Vec<Node> = Vec::new();
    let mut taken: Vec<(u64, u64)> = Vec::new();
    'nodes: for path in &tree.order {
        let p = &tree.nodes[path];
        let (Some(compat), Some(reg)) = (p.compatible, p.reg) else { continue };
        if !enabled(p.status) {
            continue;
        }
        let Some(bus) = parent_of(path) else { continue };
        let (ac, sc) = tree.cells(bus);
        if sc == 0 {
            // `reg` names something other than memory (a CPU, a bus slot)
            continue;
        }
        let Some(compatible) = strings(compat) else {
            warn(path, "bad compatible property");
            continue;
        };
        let entry = ((ac + sc) * 4) as usize;
        if ac > 2 || sc > 2 || reg.is_empty() || !reg.len().is_multiple_of(entry) {
            warn(path, "reg does not match #address-cells and #size-cells");
            continue;
        }
        let mut resources = Vec::new();
        let mut ranges = Vec::new();
        for e in reg.chunks_exact(entry) {
            let (Some(addr), Some(size)) = (number(&e[..ac as usize * 4], ac), number(&e[ac as usize * 4..], sc)) else { continue 'nodes };
            let Some(base) = tree.translate(bus, addr, size) else {
                // not reachable from the CPU through the parents' ranges
                continue 'nodes;
            };
            let Some(end) = base.checked_add(size).filter(|_| size > 0) else {
                warn(path, "register range is empty or wraps around");
                continue 'nodes;
            };
            if ram.iter().any(|&(s, e)| base < e && s < end) {
                warn(path, "register range overlaps RAM");
                continue 'nodes;
            }
            if taken.iter().chain(ranges.iter()).any(|&(s, e)| base < e && s < end) {
                warn(path, "register range overlaps another device");
                continue 'nodes;
            }
            ranges.push((base, end));
            resources.push(Resource::Window(base, size));
        }
        if let Some(irqs) = p.interrupts {
            let Some(n) = tree.interrupt_cells(path).filter(|&n| n > 0 && n <= 4) else {
                warn(path, "interrupts without a usable interrupt parent");
                continue;
            };
            if irqs.is_empty() || !irqs.len().is_multiple_of(n as usize * 4) {
                warn(path, "interrupts does not match #interrupt-cells");
                continue;
            }
            for spec in irqs.chunks_exact(n as usize * 4) {
                let cells: Vec<u32> = spec.chunks_exact(4).filter_map(be32).collect();
                resources.extend(IrqSpec::new(&cells).map(Resource::Irq));
            }
        }
        taken.extend(ranges);
        out.push(Node { path: path.clone(), compatible, resources });
    }
    Some(out)
}

/// Create a platform record for each node, offering each to the
/// registered drivers.
pub fn add_records<H: DevIo, S>(model: &mut DeviceModel<H, S>, env: &mut Env<'_, H, S>, nodes: Vec<Node>) -> Vec<DevId> {
    nodes.into_iter().map(|n| model.add_record(env, n.path, Identity::Compatible(n.compatible), n.resources)).collect()
}
