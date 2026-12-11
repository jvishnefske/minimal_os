//! The `newc` cpio format, as used for a Linux initramfs.

use crate::errno::{Errno, KResult};

/// One archive member.
#[derive(Debug, PartialEq, Eq)]
pub struct Entry<'a> {
    /// path, without a leading `/`
    pub name: &'a [u8],
    /// `st_mode`: file type and permission bits
    pub mode: u32,
    /// owner
    pub uid: u32,
    /// group
    pub gid: u32,
    /// modification time, seconds since the epoch
    pub mtime: u32,
    /// device numbers of a device node
    pub rdev: (u32, u32),
    /// file contents (the target path for a symlink)
    pub data: &'a [u8],
}

fn hex(field: &[u8]) -> KResult<u32> {
    let s = core::str::from_utf8(field).map_err(|_| Errno::EINVAL)?;
    u32::from_str_radix(s, 16).map_err(|_| Errno::EINVAL)
}

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

/// Iterator over the members of an archive, stopping at `TRAILER!!!`.
pub struct Archive<'a> {
    data: &'a [u8],
    pos: usize,
    done: bool,
}

impl<'a> Archive<'a> {
    /// Read the archive in `data`.
    pub fn new(data: &'a [u8]) -> Self {
        Archive { data, pos: 0, done: false }
    }

    fn entry(&mut self) -> KResult<Option<Entry<'a>>> {
        // archives may be padded with zeros (and concatenated)
        while self.data.get(self.pos) == Some(&0) {
            self.pos += 1;
        }
        if self.pos >= self.data.len() {
            return Ok(None);
        }
        let h = self.data.get(self.pos..self.pos + 110).ok_or(Errno::EINVAL)?;
        if &h[..6] != b"070701" && &h[..6] != b"070702" {
            return Err(Errno::EINVAL);
        }
        let f = |i: usize| hex(&h[6 + 8 * i..14 + 8 * i]);
        let (mode, uid, gid, mtime, filesize) = (f(1)?, f(2)?, f(3)?, f(5)?, f(6)? as usize);
        let rdev = (f(9)?, f(10)?);
        let namesize = f(11)? as usize;
        let name_start = self.pos + 110;
        let name = self.data.get(name_start..name_start + namesize).ok_or(Errno::EINVAL)?;
        let name = name.strip_suffix(&[0]).unwrap_or(name);
        let data_start = align4(name_start + namesize);
        let data = self.data.get(data_start..data_start + filesize).ok_or(Errno::EINVAL)?;
        self.pos = align4(data_start + filesize);
        if name == b"TRAILER!!!" {
            return Ok(None);
        }
        let name = name.strip_prefix(b"./").unwrap_or(name);
        let name = name.strip_prefix(b"/").unwrap_or(name);
        Ok(Some(Entry { name, mode, uid, gid, mtime, rdev, data }))
    }
}

impl<'a> Iterator for Archive<'a> {
    type Item = KResult<Entry<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let r = self.entry().transpose();
        if !matches!(r, Some(Ok(_))) {
            self.done = true;
        }
        r
    }
}

/// Append one member to a `newc` archive under construction.
pub fn append(out: &mut alloc::vec::Vec<u8>, ino: u32, name: &str, mode: u32, data: &[u8]) {
    use alloc::format;
    let header = format!(
        "070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
        ino,
        mode,
        0,
        0,
        1,
        0,
        data.len(),
        0,
        0,
        0,
        0,
        name.len() + 1,
        0
    );
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

/// Terminate an archive built with [`append`].
pub fn finish(out: &mut alloc::vec::Vec<u8>) {
    append(out, 0, "TRAILER!!!", 0, &[]);
    while !out.len().is_multiple_of(512) {
        out.push(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    #[test]
    fn written_archives_read_back() {
        let mut a = Vec::new();
        append(&mut a, 1, "bin", 0o040755, &[]);
        append(&mut a, 2, "bin/hello", 0o100755, b"\x7fELF...");
        append(&mut a, 3, "./etc/motd", 0o100644, b"hi\n");
        append(&mut a, 4, "init", 0o120777, b"bin/hello");
        finish(&mut a);
        assert_eq!(a.len() % 512, 0);
        let e: Vec<Entry> = Archive::new(&a).map(Result::unwrap).collect();
        assert_eq!(e.len(), 4);
        assert_eq!((e[0].name, e[0].mode), (&b"bin"[..], 0o040755));
        assert_eq!((e[1].name, e[1].data), (&b"bin/hello"[..], &b"\x7fELF..."[..]));
        assert_eq!(e[2].name, b"etc/motd");
        assert_eq!((e[3].mode & 0o170000, e[3].data), (0o120000, &b"bin/hello"[..]));
    }

    #[test]
    fn concatenated_archives_stop_at_the_first_trailer() {
        let mut a = Vec::new();
        append(&mut a, 1, "a", 0o100644, b"1");
        finish(&mut a);
        let mut b = a.clone();
        append(&mut b, 2, "b", 0o100644, b"2");
        assert_eq!(Archive::new(&b).count(), 1);
        assert_eq!(Archive::new(&[]).count(), 0);
    }

    #[test]
    fn corrupt_archives_are_errors_not_panics() {
        let mut a = Vec::new();
        append(&mut a, 1, "file", 0o100644, b"contents");
        assert!(matches!(Archive::new(&a[..50]).next(), Some(Err(Errno::EINVAL))));
        assert!(matches!(Archive::new(&a[..115]).next(), Some(Err(Errno::EINVAL))));
        assert!(matches!(Archive::new(&a[..a.len() - 4]).next(), Some(Err(Errno::EINVAL))));
        assert!(matches!(Archive::new(b"0707079999").next(), Some(Err(Errno::EINVAL))));
        let mut bad = a.clone();
        bad[17] = b'z';
        let mut it = Archive::new(&bad);
        assert!(matches!(it.next(), Some(Err(Errno::EINVAL))));
        assert!(it.next().is_none());
        bad = a.clone();
        bad[20] = 0xff;
        assert!(matches!(Archive::new(&bad).next(), Some(Err(Errno::EINVAL))));
    }
}
