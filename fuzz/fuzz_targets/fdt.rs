//! The device tree reader, on raw blobs and on blobs built from a tree:
//! raw blobs never panic and results borrow from the blob; a built blob's
//! properties are all found, under the right node paths.
#![no_main]
#![forbid(unsafe_code)]

use libfuzzer_sys::arbitrary::{self, Arbitrary};
use libfuzzer_sys::fuzz_target;
use mos_core::fdt;

#[derive(Arbitrary, Debug)]
struct Node {
    name: Vec<u8>,
    props: Vec<(Vec<u8>, Vec<u8>)>,
    children: Vec<Node>,
}

#[derive(Arbitrary, Debug)]
enum Input<'a> {
    Raw(&'a [u8]),
    Built(Node),
}

/// Characters device tree node and property names use.
fn clean(name: &[u8], max: usize) -> String {
    name.iter().filter(|b| b.is_ascii_alphanumeric() || b",.-_@#+".contains(b)).take(max).map(|&b| b as char).collect()
}

/// A property as the walker reports it: node path, name, value.
type Found = (String, String, Vec<u8>);

const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROP: u32 = 3;
const END: u32 = 9;

fn pad(v: &mut Vec<u8>) {
    while v.len() % 4 != 0 {
        v.push(0);
    }
}

/// Emits `n` (at nesting `depth`), recording each property with its node
/// path; children beyond what the reader follows are left out.
fn emit(n: &Node, path: &str, depth: usize, root: bool, st: &mut Vec<u8>, strings: &mut Vec<u8>, want: &mut Vec<Found>) {
    let name = if root { String::new() } else { clean(&n.name, 16) };
    let path = if root { String::new() } else { format!("{path}/{name}") };
    st.extend_from_slice(&BEGIN_NODE.to_be_bytes());
    st.extend_from_slice(name.as_bytes());
    st.push(0);
    pad(st);
    for (pname, value) in n.props.iter().take(8) {
        let pname = clean(pname, 31);
        st.extend_from_slice(&PROP.to_be_bytes());
        st.extend_from_slice(&(value.len() as u32).to_be_bytes());
        st.extend_from_slice(&(strings.len() as u32).to_be_bytes());
        strings.extend_from_slice(pname.as_bytes());
        strings.push(0);
        st.extend_from_slice(value);
        pad(st);
        let node = if path.is_empty() { "/".to_string() } else { path.clone() };
        want.push((node, pname, value.clone()));
    }
    if depth < 6 {
        for c in n.children.iter().take(4) {
            if !clean(&c.name, 16).is_empty() {
                emit(c, &path, depth + 1, false, st, strings, want);
            }
        }
    }
    st.extend_from_slice(&END_NODE.to_be_bytes());
}

fn blob(root: &Node) -> (Vec<u8>, Vec<Found>) {
    let (mut st, mut strings, mut want) = (Vec::new(), Vec::new(), Vec::new());
    emit(root, "", 0, true, &mut st, &mut strings, &mut want);
    st.extend_from_slice(&END.to_be_bytes());
    let off_struct = 40u32;
    let off_strings = off_struct + st.len() as u32;
    let total = off_strings + strings.len() as u32;
    let mut d = Vec::new();
    for v in [0xd00d_feed, total, off_struct, off_strings, 0, 17, 16, 0, strings.len() as u32, st.len() as u32] {
        d.extend_from_slice(&u32::to_be_bytes(v));
    }
    d.extend_from_slice(&st);
    d.extend_from_slice(&strings);
    (d, want)
}

fn check_raw(d: &[u8]) {
    let _ = fdt::total_size(d);
    let (lo, hi) = (d.as_ptr() as usize, d.as_ptr() as usize + d.len());
    let mut props = 0usize;
    let walked = fdt::walk(d, &mut |path, _name, value| {
        assert!(path.starts_with('/'));
        let v = value.as_ptr() as usize;
        assert!(value.is_empty() || (v >= lo && v + value.len() <= hi));
        props += 1;
    });
    let info = fdt::boot_info(d);
    assert_eq!(walked.is_some(), info.is_some());
    if let Some(info) = info {
        assert!(info.memory_count <= fdt::MAX_MEMORY);
    }
}

fuzz_target!(|input: Input| match input {
    Input::Raw(d) => check_raw(d),
    Input::Built(root) => {
        let (d, want) = blob(&root);
        assert_eq!(fdt::total_size(&d), Some(d.len()));
        let mut got = Vec::new();
        fdt::walk(&d, &mut |path, name, value| got.push((path.to_string(), name.to_string(), value.to_vec()))).expect("a well-formed blob walks");
        assert_eq!(got, want);
        assert!(fdt::boot_info(&d).is_some());
    }
});
