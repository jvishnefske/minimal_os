//! The initramfs (`newc` cpio) reader: members borrow from the archive and
//! the iteration ends; members that parse are written back by
//! `cpio::append` and read again unchanged.
#![no_main]
#![forbid(unsafe_code)]

use libfuzzer_sys::fuzz_target;
use mos_core::cpio::{self, Archive};

/// The header before each member's name.
const HEADER: usize = 110;

fn inside(outer: &[u8], inner: &[u8]) -> bool {
    let (o, i) = (outer.as_ptr() as usize, inner.as_ptr() as usize);
    inner.is_empty() || (i >= o && i + inner.len() <= o + outer.len())
}

fuzz_target!(|data: &[u8]| {
    let mut kept = Vec::new();
    let mut count = 0;
    for entry in Archive::new(data) {
        count += 1;
        assert!(count <= data.len() / HEADER + 1, "each member takes a header");
        let Ok(e) = entry else { break };
        assert!(inside(data, e.name) && inside(data, e.data));
        // what `append` can write back and the reader returns as is
        if let Ok(name) = core::str::from_utf8(e.name)
            && !name.starts_with('/')
            && !name.starts_with("./")
            && name != "TRAILER!!!"
        {
            kept.push((name, e.mode, e.data));
        }
    }

    let mut out = Vec::new();
    for (ino, &(name, mode, data)) in kept.iter().enumerate() {
        cpio::append(&mut out, ino as u32 + 1, name, mode, data);
    }
    cpio::finish(&mut out);
    let back: Vec<_> = Archive::new(&out).map(|e| e.map(|e| (core::str::from_utf8(e.name).unwrap(), e.mode, e.data))).collect::<Result<_, _>>().unwrap();
    assert_eq!(back, kept);
});
