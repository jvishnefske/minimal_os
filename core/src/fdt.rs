//! A reader for flattened device trees (the DTB QEMU hands an aarch64 kernel).
//!
//! Only what the boot path needs: walk the structure block and report
//! properties with their node path, plus helpers for the memory node and
//! `/chosen`.

use alloc::string::String;
use alloc::vec::Vec;

const MAGIC: u32 = 0xd00d_feed;
const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROP: u32 = 3;
const NOP: u32 = 4;
const END: u32 = 9;

fn be32(d: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_be_bytes(d.get(o..o + 4)?.try_into().ok()?))
}

/// The total size of the device tree blob starting at `d`, from its header.
pub fn total_size(d: &[u8]) -> Option<usize> {
    (be32(d, 0)? == MAGIC).then(|| be32(d, 4).map(|n| n as usize))?
}

/// What the kernel wants from a device tree.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BootInfo {
    /// `(base, size)` of each `/memory` range
    pub memory: Vec<(u64, u64)>,
    /// `/chosen/linux,initrd-start` and `-end`
    pub initrd: Option<(u64, u64)>,
    /// `/chosen/bootargs`
    pub bootargs: String,
}

fn cells(v: &[u8]) -> u64 {
    v.iter().fold(0u64, |acc, &b| (acc << 8) | b as u64)
}

/// Call `f(node path, property name, value)` for every property in the tree.
/// Returns `None` if the blob is malformed.
pub fn walk(d: &[u8], f: &mut dyn FnMut(&str, &str, &[u8])) -> Option<()> {
    if be32(d, 0)? != MAGIC {
        return None;
    }
    let off_struct = be32(d, 8)? as usize;
    let off_strings = be32(d, 12)? as usize;
    let mut path = String::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut p = off_struct;
    loop {
        let tok = be32(d, p)?;
        p += 4;
        match tok {
            BEGIN_NODE => {
                let end = p + d.get(p..)?.iter().position(|&b| b == 0)?;
                let name = core::str::from_utf8(&d[p..end]).ok()?;
                stack.push(path.len());
                if !name.is_empty() {
                    path.push('/');
                    path.push_str(name);
                }
                p = (end + 4) & !3;
            }
            END_NODE => path.truncate(stack.pop()?),
            PROP => {
                let len = be32(d, p)? as usize;
                let nameoff = be32(d, p + 4)? as usize;
                let value = d.get(p + 8..p + 8 + len)?;
                let ns = off_strings.checked_add(nameoff)?;
                let ne = ns + d.get(ns..)?.iter().position(|&b| b == 0)?;
                let name = core::str::from_utf8(&d[ns..ne]).ok()?;
                f(if path.is_empty() { "/" } else { &path }, name, value);
                p = (p + 8 + len + 3) & !3;
            }
            NOP => {}
            END => return Some(()),
            _ => return None,
        }
    }
}

/// Extract memory ranges, the initrd and the boot arguments. Assumes two
/// address and two size cells at the root, as QEMU's `virt` machine uses.
pub fn boot_info(d: &[u8]) -> Option<BootInfo> {
    let mut info = BootInfo::default();
    let (mut start, mut end) = (None, None);
    walk(d, &mut |path, name, value| {
        let node = path.rsplit('/').next().unwrap_or("");
        if (node == "memory" || node.starts_with("memory@")) && name == "reg" {
            for c in value.chunks_exact(16) {
                info.memory.push((cells(&c[..8]), cells(&c[8..])));
            }
        } else if path == "/chosen" {
            match name {
                "linux,initrd-start" => start = Some(cells(value)),
                "linux,initrd-end" => end = Some(cells(value)),
                "bootargs" => {
                    let v = value.strip_suffix(&[0]).unwrap_or(value);
                    info.bootargs = String::from_utf8_lossy(v).into_owned();
                }
                _ => {}
            }
        }
    })?;
    if let (Some(s), Some(e)) = (start, end) {
        info.initrd = Some((s, e));
    }
    Some(info)
}

/// Builds device tree blobs for tests.
#[cfg(test)]
pub mod build {
    use super::*;

    /// A node: name, properties, children.
    pub struct Node<'a> {
        /// node name (empty for the root)
        pub name: &'a str,
        /// `(name, value)` properties
        pub props: Vec<(&'a str, Vec<u8>)>,
        /// child nodes
        pub children: Vec<Node<'a>>,
    }

    fn emit(n: &Node, st: &mut Vec<u8>, strings: &mut Vec<u8>) {
        st.extend_from_slice(&BEGIN_NODE.to_be_bytes());
        st.extend_from_slice(n.name.as_bytes());
        st.push(0);
        while st.len() % 4 != 0 {
            st.push(0);
        }
        for (name, value) in &n.props {
            st.extend_from_slice(&PROP.to_be_bytes());
            st.extend_from_slice(&(value.len() as u32).to_be_bytes());
            st.extend_from_slice(&(strings.len() as u32).to_be_bytes());
            strings.extend_from_slice(name.as_bytes());
            strings.push(0);
            st.extend_from_slice(value);
            while st.len() % 4 != 0 {
                st.push(0);
            }
        }
        for c in &n.children {
            emit(c, st, strings);
        }
        st.extend_from_slice(&END_NODE.to_be_bytes());
    }

    /// Serialize a tree.
    pub fn blob(root: &Node) -> Vec<u8> {
        let (mut st, mut strings) = (Vec::new(), Vec::new());
        st.extend_from_slice(&NOP.to_be_bytes());
        emit(root, &mut st, &mut strings);
        st.extend_from_slice(&END.to_be_bytes());
        let mut out = Vec::new();
        let off_struct = 40u32;
        let off_strings = off_struct + st.len() as u32;
        let total = off_strings + strings.len() as u32;
        for v in [MAGIC, total, off_struct, off_strings, 0, 17, 16, 0, strings.len() as u32, st.len() as u32] {
            out.extend_from_slice(&v.to_be_bytes());
        }
        out.extend_from_slice(&st);
        out.extend_from_slice(&strings);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::build::{Node, blob};
    use super::*;

    fn sample() -> Vec<u8> {
        let mut reg = Vec::new();
        reg.extend_from_slice(&0x4000_0000u64.to_be_bytes());
        reg.extend_from_slice(&0x2000_0000u64.to_be_bytes());
        blob(&Node {
            name: "",
            props: alloc::vec![("compatible", b"linux,dummy-virt\0".to_vec())],
            children: alloc::vec![
                Node { name: "memory@40000000", props: alloc::vec![("device_type", b"memory\0".to_vec()), ("reg", reg)], children: Vec::new() },
                Node {
                    name: "chosen",
                    props: alloc::vec![
                        ("bootargs", b"init=/bin/hello -- a\0".to_vec()),
                        ("linux,initrd-start", 0x4800_0000u32.to_be_bytes().to_vec()),
                        ("linux,initrd-end", 0x4812_3456u64.to_be_bytes().to_vec()),
                    ],
                    children: alloc::vec![Node { name: "deep", props: alloc::vec![("x", alloc::vec![1])], children: Vec::new() }],
                },
            ],
        })
    }

    #[test]
    fn memory_initrd_and_bootargs_are_found() {
        let d = sample();
        assert_eq!(total_size(&d), Some(d.len()));
        let info = boot_info(&d).unwrap();
        assert_eq!(info.memory, [(0x4000_0000, 0x2000_0000)]);
        assert_eq!(info.initrd, Some((0x4800_0000, 0x4812_3456)));
        assert_eq!(info.bootargs, "init=/bin/hello -- a");
    }

    #[test]
    fn properties_are_reported_with_their_path() {
        let d = sample();
        let mut seen = Vec::new();
        walk(&d, &mut |path, name, _| seen.push(alloc::format!("{path}:{name}"))).unwrap();
        assert_eq!(seen[0], "/:compatible");
        assert!(seen.contains(&"/chosen/deep:x".into()));
        assert!(seen.contains(&"/memory@40000000:reg".into()));
    }

    #[test]
    fn malformed_blobs_are_rejected() {
        let d = sample();
        assert_eq!(boot_info(&d[..60]), None);
        assert_eq!(boot_info(b"not a device tree"), None);
        assert_eq!(total_size(b"nope"), None);
        let mut bad = d.clone();
        bad[40..44].copy_from_slice(&7u32.to_be_bytes()); // unknown token
        assert_eq!(boot_info(&bad), None);
        // a tree without /chosen is fine
        let d = blob(&Node { name: "", props: Vec::new(), children: Vec::new() });
        assert_eq!(boot_info(&d), Some(BootInfo::default()));
    }
}
