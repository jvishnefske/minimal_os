// SPDX-License-Identifier: MIT
//! The platform bus: device records from the boot-time device tree (DM-4,
//! DM-7), following the Devicetree Specification's rules for
//! compatibility lists, `reg`, `#address-cells`, `#size-cells`, `ranges`,
//! `status`, `phandle`, `interrupts`, `interrupt-parent`,
//! `#interrupt-cells`, `/aliases` and `/chosen`'s `stdout-path`.
//!
//! [`DeviceTree`] answers questions about single nodes (the machine layer
//! asks it where its interrupt controller, timer and console are, see
//! [`super::arm`]); [`discover`] turns every device node into a record for
//! the driver model.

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

/// The properties of one node that the kernel reads.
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
    /// the raw value: a malformed one names no node, it is not ignored
    interrupt_parent: Option<&'a [u8]>,
    interrupt_controller: bool,
    phandle: Option<u32>,
}

fn be32(v: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(v.try_into().ok()?))
}

/// A big-endian number of 32-bit cells. The callers pass at most two
/// cells, having checked the cell count; of more, the low 64 bits are kept.
fn number(v: &[u8]) -> u64 {
    v.iter().fold(0u64, |acc, &b| (acc << 8) | b as u64)
}

/// The path of a node's parent: the text before the last '/'. `None` for
/// the root, and for text without a '/'. The result is always shorter than
/// `path`, so walking up ends.
fn parent_of(path: &str) -> Option<&str> {
    let (parent, _name) = path.rsplit_once('/').filter(|_| path != "/")?;
    Some(if parent.is_empty() { "/" } else { parent })
}

fn status_okay(status: Option<&[u8]>) -> bool {
    match status {
        None => true,
        Some(s) => matches!(s.strip_suffix(&[0]).unwrap_or(s), b"okay" | b"ok"),
    }
}

fn strings(v: &[u8]) -> Option<Vec<String>> {
    let v = v.strip_suffix(&[0]).unwrap_or(v);
    v.split(|&b| b == 0).map(|s| core::str::from_utf8(s).ok().filter(|s| !s.is_empty()).map(String::from)).collect()
}

/// The text of a string property: the bytes before its first NUL.
fn text(v: &[u8]) -> Option<&str> {
    v.split(|&b| b == 0).next().and_then(|s| core::str::from_utf8(s).ok())
}

/// Why a node's `reg` gives no register ranges.
enum RegError {
    /// there is no `reg`, or it names something other than memory (a CPU,
    /// a bus slot: the parent has no size cells)
    NotMemory,
    /// its length does not match the parent's `#address-cells` and
    /// `#size-cells`, or those are larger than two
    Mismatch,
    /// an entry is not reachable from the CPU through the ancestors'
    /// `ranges`
    Unmapped,
    /// an entry has size 0 or runs past the end of the address space
    EmptyOrWraps,
}

/// A parsed device tree: its nodes in tree order, each with the properties
/// the kernel reads, borrowed from the blob.
///
/// The underlying walker ([`fdt::walk`]) reports properties, not nodes, so
/// a node is known here when it or one of its descendants has a property;
/// the root is always present. Paths are the full paths the Devicetree
/// Specification uses (`/soc/uart@1000`), and a path that names no known
/// node makes every query answer "no" (`None`, `false` or empty).
pub struct DeviceTree<'a> {
    nodes: BTreeMap<String, Props<'a>>,
    /// the paths in tree order
    order: Vec<String>,
    /// the properties of `/aliases`: alias name and value
    aliases: Vec<(String, &'a [u8])>,
    /// `/chosen`'s `stdout-path`
    stdout: Option<&'a [u8]>,
}

impl<'a> DeviceTree<'a> {
    /// Parse a blob; `None` if it is malformed.
    pub fn parse(dtb: &'a [u8]) -> Option<Self> {
        let mut tree = DeviceTree { nodes: BTreeMap::new(), order: Vec::new(), aliases: Vec::new(), stdout: None };
        tree.node("/");
        fdt::walk(dtb, &mut |path, name, value| {
            match (path, name) {
                ("/aliases", _) => tree.aliases.push((name.to_string(), value)),
                ("/chosen", "stdout-path") => tree.stdout = Some(value),
                _ => {}
            }
            let p = tree.node(path);
            match name {
                "compatible" => p.compatible = Some(value),
                "reg" => p.reg = Some(value),
                "interrupts" => p.interrupts = Some(value),
                "status" => p.status = Some(value),
                "ranges" => p.ranges = Some(value),
                "#address-cells" => p.address_cells = be32(value),
                "#size-cells" => p.size_cells = be32(value),
                "#interrupt-cells" => p.interrupt_cells = be32(value),
                "interrupt-parent" => p.interrupt_parent = Some(value),
                "interrupt-controller" => p.interrupt_controller = true,
                // 0 and 0xffffffff are not valid phandles
                "phandle" => p.phandle = be32(value).filter(|&ph| ph != 0 && ph != u32::MAX),
                _ => {}
            }
        })?;
        Some(tree)
    }

    /// The node at `path`, created (after its ancestors, so that `order`
    /// stays in tree order) when it is first seen.
    fn node(&mut self, path: &str) -> &mut Props<'a> {
        // the node and its ancestors that are not known yet, nearest first
        // (a loop, not recursion: a node name may itself contain any
        // number of '/')
        let mut missing = Vec::new();
        let mut at = Some(path);
        while let Some(p) = at.filter(|p| !self.nodes.contains_key(*p)) {
            missing.push(p);
            at = parent_of(p);
        }
        for p in missing.into_iter().rev() {
            self.order.push(p.to_string());
            self.nodes.insert(p.to_string(), Props::default());
        }
        self.nodes.entry(path.to_string()).or_default()
    }

    fn props(&self, path: &str) -> Option<&Props<'a>> {
        self.nodes.get(path)
    }

    /// The tree's own copy of a node's path.
    fn key(&self, path: &str) -> Option<&str> {
        self.nodes.get_key_value(path).map(|(k, _)| k.as_str())
    }

    /// Node paths in tree order (`/` first).
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.order.iter().map(String::as_str)
    }

    /// The node's compatibility strings, most specific first (empty if it
    /// has none or the property is malformed).
    pub fn compatible(&self, path: &str) -> Vec<String> {
        self.props(path).and_then(|p| p.compatible).and_then(strings).unwrap_or_default()
    }

    /// The first enabled node, in tree order, whose compatibility list
    /// contains `compat`.
    pub fn find_compatible(&self, compat: &str) -> Option<&str> {
        self.paths().find(|p| self.enabled(p) && self.compatible(p).iter().any(|c| c == compat))
    }

    /// Whether the node exists and its `status` does not disable it. Only
    /// the node's own `status` counts, not its ancestors'.
    pub fn enabled(&self, path: &str) -> bool {
        self.props(path).is_some_and(|p| status_okay(p.status))
    }

    /// `(#address-cells, #size-cells)` a node gives its children
    /// (defaults 2 and 1).
    fn cells(&self, path: &str) -> (u32, u32) {
        let p = self.props(path);
        (p.and_then(|p| p.address_cells).unwrap_or(2), p.and_then(|p| p.size_cells).unwrap_or(1))
    }

    /// Translate a bus address of a child of `bus` up to a CPU physical
    /// address through each ancestor's `ranges`. `None` when some ancestor
    /// has no `ranges` (its children are not memory-mapped), no range
    /// covers the address, or a `ranges` does not match the cell counts.
    fn translate(&self, mut bus: &str, mut addr: u64, size: u64) -> Option<u64> {
        while bus != "/" {
            let ranges = self.props(bus)?.ranges?;
            let parent = parent_of(bus)?;
            if !ranges.is_empty() {
                let (ca, cs) = self.cells(bus);
                let (pa, _) = self.cells(parent);
                // checked before the entry size is computed: the counts
                // come from the firmware and may be anything
                if ca > 2 || pa > 2 || cs > 2 {
                    return None;
                }
                let entry = ((ca + pa + cs) * 4) as usize;
                if entry == 0 || !ranges.len().is_multiple_of(entry) {
                    return None;
                }
                let mut hit = None;
                for e in ranges.chunks_exact(entry) {
                    let (child, rest) = e.split_at(ca as usize * 4);
                    let (up, len) = rest.split_at(pa as usize * 4);
                    let (child, up, len) = (number(child), number(up), number(len));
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

    /// The node's `reg` entries, each translated to a CPU physical
    /// `(base, size)`. The outer error is [`RegError::NotMemory`] or
    /// [`RegError::Mismatch`], an entry's is [`RegError::Unmapped`] or
    /// [`RegError::EmptyOrWraps`].
    fn reg_entries<'t>(&'t self, path: &'t str) -> Result<impl Iterator<Item = Result<(u64, u64), RegError>> + 't, RegError> {
        let reg = self.props(path).and_then(|p| p.reg).ok_or(RegError::NotMemory)?;
        let bus = parent_of(path).ok_or(RegError::NotMemory)?;
        let (ac, sc) = self.cells(bus);
        if sc == 0 {
            return Err(RegError::NotMemory);
        }
        // checked before the entry size is computed: the counts come from
        // the firmware and may be anything
        if ac > 2 || sc > 2 {
            return Err(RegError::Mismatch);
        }
        let entry = ((ac + sc) * 4) as usize;
        if reg.is_empty() || !reg.len().is_multiple_of(entry) {
            return Err(RegError::Mismatch);
        }
        Ok(reg.chunks_exact(entry).map(move |e| {
            let (addr, size) = e.split_at(ac as usize * 4);
            let (addr, size) = (number(addr), number(size));
            let base = self.translate(bus, addr, size).ok_or(RegError::Unmapped)?;
            base.checked_add(size).filter(|_| size > 0).map(|_| (base, size)).ok_or(RegError::EmptyOrWraps)
        }))
    }

    /// The node's `reg` entries as CPU physical `(base, size)` ranges,
    /// translated through the ancestors' `ranges`; `None` if the node has
    /// no `reg`, it does not match the cell counts, a size is 0 or a range
    /// wraps, or it is not memory-mapped.
    pub fn reg(&self, path: &str) -> Option<Vec<(u64, u64)>> {
        self.reg_entries(path).ok()?.collect::<Result<_, _>>().ok()
    }

    /// The node's `phandle` (`None` also for the reserved values 0 and
    /// 0xffffffff).
    pub fn phandle(&self, path: &str) -> Option<u32> {
        self.props(path)?.phandle
    }

    /// The path of the node with this phandle (the first in tree order if
    /// a broken tree gives it to several).
    pub fn by_phandle(&self, phandle: u32) -> Option<&str> {
        self.paths().find(|p| self.phandle(p) == Some(phandle))
    }

    /// Whether the node has the (empty) `interrupt-controller` property.
    pub fn is_interrupt_controller(&self, path: &str) -> bool {
        self.props(path).is_some_and(|p| p.interrupt_controller)
    }

    /// The node's interrupt parent: the node named by the nearest
    /// `interrupt-parent` property, looking at the node itself and then up
    /// its ancestors (Devicetree Specification, "interrupt-parent"). `None`
    /// if there is none or the phandle names no node.
    ///
    /// The parent is reported as the tree names it, whether or not it is an
    /// `interrupt-controller`: a nexus node that forwards interrupts through
    /// an `interrupt-map` is not followed to the controllers behind it, and
    /// `interrupts-extended` is not read.
    pub fn interrupt_parent(&self, path: &str) -> Option<&str> {
        self.props(path)?;
        let mut at = Some(path);
        while let Some(p) = at {
            if let Some(v) = self.props(p).and_then(|x| x.interrupt_parent) {
                return self.by_phandle(be32(v)?);
            }
            at = parent_of(p);
        }
        None
    }

    /// The node's `interrupts` entries, each addressed to its interrupt
    /// parent ([`IrqSpec::parent`] is that node's phandle). `Ok` and empty
    /// if the node has no `interrupts` property. The errors are texts for
    /// the boot log: "interrupts without a usable interrupt parent" (no
    /// parent, or its `#interrupt-cells` is missing, 0 or more than 4) and
    /// "interrupts does not match #interrupt-cells".
    pub fn interrupts(&self, path: &str) -> Result<Vec<IrqSpec>, &'static str> {
        const NO_PARENT: &str = "interrupts without a usable interrupt parent";
        let Some(raw) = self.props(path).and_then(|p| p.interrupts) else { return Ok(Vec::new()) };
        // found by its phandle, so it has one
        let (parent, phandle) = self.interrupt_parent(path).and_then(|p| Some((p, self.phandle(p)?))).ok_or(NO_PARENT)?;
        let cells = self.props(parent).and_then(|p| p.interrupt_cells).filter(|n| (1..=4).contains(n)).ok_or(NO_PARENT)?;
        let entry = cells as usize * 4;
        if raw.is_empty() || !raw.len().is_multiple_of(entry) {
            return Err("interrupts does not match #interrupt-cells");
        }
        let spec = |e: &[u8]| {
            let cells: Vec<u32> = e.chunks_exact(4).filter_map(be32).collect();
            IrqSpec::new(&cells).map(|s| s.with_parent(phandle))
        };
        Ok(raw.chunks_exact(entry).filter_map(spec).collect())
    }

    /// The node `/chosen` names as the console in `stdout-path`: the text
    /// up to the first ':' (options such as ":115200n8" are dropped); a
    /// value that does not start with '/' is an alias and is looked up in
    /// `/aliases`. `None` if absent or if the result is not a node of the
    /// tree.
    pub fn stdout_path(&self) -> Option<&str> {
        let name = text(self.stdout?)?;
        let name = name.split_once(':').map_or(name, |(path, _options)| path);
        let path = if name.starts_with('/') { name } else { text(self.aliases.iter().find(|(alias, _)| alias == name)?.1)? };
        self.key(path)
    }
}

/// Find every enabled device-tree node with a compatibility list and a
/// memory-mapped register range (DM-4). Malformed nodes are reported
/// through `warn` and skipped (DM-7): a `reg` whose length does not match
/// the cell counts, a range that wraps around, or one that overlaps RAM or
/// an earlier device. Returns `None` only when the blob itself is unusable.
pub fn discover(dtb: &[u8], ram: &[(u64, u64)], warn: &mut dyn FnMut(&str, &str)) -> Option<Vec<Node>> {
    DeviceTree::parse(dtb).map(|tree| discover_in(&tree, ram, warn))
}

/// [`discover`] on a tree that is already parsed. Each interrupt resource
/// is addressed to the node's interrupt parent (see
/// [`DeviceTree::interrupts`]).
pub fn discover_in(tree: &DeviceTree<'_>, ram: &[(u64, u64)], warn: &mut dyn FnMut(&str, &str)) -> Vec<Node> {
    let mut out: Vec<Node> = Vec::new();
    let mut taken: Vec<(u64, u64)> = Vec::new();
    'nodes: for path in tree.paths() {
        let Some(compat) = tree.props(path).and_then(|p| p.compatible) else { continue };
        if !tree.enabled(path) {
            continue;
        }
        let entries = match tree.reg_entries(path) {
            // no `reg`, or it names something other than memory
            Err(RegError::NotMemory) => continue,
            other => other,
        };
        let Some(compatible) = strings(compat) else {
            warn(path, "bad compatible property");
            continue;
        };
        let Ok(entries) = entries else {
            warn(path, "reg does not match #address-cells and #size-cells");
            continue;
        };
        let mut resources = Vec::new();
        let mut ranges = Vec::new();
        for entry in entries {
            let (base, size) = match entry {
                Ok(range) => range,
                Err(RegError::EmptyOrWraps) => {
                    warn(path, "register range is empty or wraps around");
                    continue 'nodes;
                }
                // not reachable from the CPU through the parents' ranges
                Err(_) => continue 'nodes,
            };
            // `reg_entries` has checked that the range does not wrap
            let end = base.saturating_add(size);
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
        match tree.interrupts(path) {
            Ok(irqs) => resources.extend(irqs.into_iter().map(Resource::Irq)),
            Err(why) => {
                warn(path, why);
                continue;
            }
        }
        taken.extend(ranges);
        out.push(Node { path: path.to_string(), compatible, resources });
    }
    out
}

/// Create a platform record for each node, offering each to the
/// registered drivers.
pub fn add_records<H: DevIo, S>(model: &mut DeviceModel<H, S>, env: &mut Env<'_, H, S>, nodes: Vec<Node>) -> Vec<DevId> {
    nodes.into_iter().map(|n| model.add_record(env, n.path, Identity::Compatible(n.compatible), n.resources)).collect()
}
