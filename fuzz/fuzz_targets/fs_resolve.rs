//! Path resolution in the tmpfs, over trees with directories, files, hard
//! links and symlinks built from the input: it terminates (symlink loops
//! end in ELOOP), never panics, returns live inodes, follows a final
//! symlink when asked, and the canonical path of what it finds resolves
//! back to it.
#![no_main]
#![forbid(unsafe_code)]

use libfuzzer_sys::arbitrary::{self, Arbitrary};
use libfuzzer_sys::fuzz_target;
use mos_core::fs::{Ctx, Ino, Kind, PATH_MAX, ROOT, Tmpfs};

#[derive(Arbitrary, Debug)]
enum Op {
    Mkdir(u8, Vec<u8>),
    Create(u8, Vec<u8>),
    Symlink(u8, Vec<u8>, Vec<u8>),
    Link(u8, Vec<u8>, u8),
    Unlink(u8, Vec<u8>),
    Rmdir(u8, Vec<u8>),
    Rename(u8, Vec<u8>, u8, Vec<u8>),
    Resolve(u8, Vec<u8>, bool),
    ResolveParent(u8, Vec<u8>),
}

/// A directory entry name: no `/` or NUL, 1 to 32 bytes.
fn name(raw: &[u8]) -> Vec<u8> {
    let n: Vec<u8> = raw.iter().copied().filter(|&b| b != b'/' && b != 0).take(32).collect();
    if n.is_empty() { b"x".to_vec() } else { n }
}

fn pick(known: &[Ino], i: u8) -> Ino {
    known[i as usize % known.len()]
}

fn check_resolved(fs: &Tmpfs, ctx: &Ctx, ino: Ino, follow: bool) {
    let node = fs.get(ino).expect("resolve returned a live inode");
    if follow {
        assert!(!matches!(node.kind, Kind::Symlink(_)), "a final symlink is followed");
    }
    if let Some(path) = fs.path_of(ino)
        && path.len() < PATH_MAX
    {
        assert_eq!(fs.resolve(ctx, ROOT, &path, false), Ok(ino), "canonical path {:?}", path.escape_ascii().to_string());
    }
}

fuzz_target!(|ops: Vec<Op>| {
    let mut fs = Tmpfs::new();
    let ctx = Ctx::kernel();
    let mut known = vec![ROOT];
    for op in ops.into_iter().take(64) {
        match op {
            Op::Mkdir(d, n) => {
                if let Ok(i) = fs.mkdir(pick(&known, d), &name(&n), 0o755) {
                    known.push(i);
                }
            }
            Op::Create(d, n) => {
                if let Ok(i) = fs.create(pick(&known, d), &name(&n), 0o644) {
                    known.push(i);
                }
            }
            Op::Symlink(d, n, target) => {
                let target: Vec<u8> = target.into_iter().take(256).collect();
                if let Ok(i) = fs.symlink(pick(&known, d), &name(&n), &target) {
                    known.push(i);
                }
            }
            Op::Link(d, n, t) => {
                let _ = fs.link(pick(&known, d), &name(&n), pick(&known, t));
            }
            Op::Unlink(d, n) => {
                let _ = fs.unlink(pick(&known, d), &name(&n));
            }
            Op::Rmdir(d, n) => {
                let _ = fs.rmdir(pick(&known, d), &name(&n));
            }
            Op::Rename(d, n, e, m) => {
                let _ = fs.rename(pick(&known, d), &name(&n), pick(&known, e), &name(&m), false);
            }
            Op::Resolve(start, path, follow) => {
                if let Ok(ino) = fs.resolve(&ctx, pick(&known, start), &path, follow) {
                    check_resolved(&fs, &ctx, ino, follow);
                }
            }
            Op::ResolveParent(start, path) => {
                if let Ok((dir, last, _)) = fs.resolve_parent(&ctx, pick(&known, start), &path) {
                    assert!(fs.get(dir).is_ok());
                    assert!(!last.is_empty() && !last.contains(&b'/'));
                }
            }
        }
    }
});
