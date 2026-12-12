//! The root filesystem: an in-memory tree (tmpfs) populated from the
//! initramfs, with device nodes under `/dev` and synthetic files under
//! `/proc` living in the same tree.
//!
//! The kernel runs everything as root and does not enforce permission bits
//! (they are stored and reported); see the limitations in `design.md`.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use crate::abi::{self, S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK, Stat, Timespec};
use crate::cpio;
use crate::errno::{Errno, KResult};
use crate::mm::Blob;

/// An inode number.
pub type Ino = u64;

/// The root directory.
pub const ROOT: Ino = 1;

/// Longest path component.
pub const NAME_MAX: usize = 255;
/// Longest path.
pub const PATH_MAX: usize = 4096;
/// Symbolic links followed before giving up with `ELOOP`.
const MAX_LINKS: u32 = 40;

/// Devices: the character devices, and the block devices of the block
/// registry.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dev {
    /// `/dev/blkN`: the block device with index N in the registry
    Block(u32),
    /// `/dev/null`
    Null,
    /// `/dev/zero`
    Zero,
    /// `/dev/full`
    Full,
    /// `/dev/random` and `/dev/urandom`
    Random,
    /// `/dev/console` and `/dev/tty`: the serial console
    Console,
}

impl Dev {
    /// `major << 8 | minor`, as Linux numbers these devices.
    pub fn rdev(self) -> u32 {
        match self {
            // major 254: the top of the range Linux leaves for local use
            Dev::Block(n) => 0xfe00 | (n & 0xff),
            Dev::Null => 0x0103,
            Dev::Zero => 0x0105,
            Dev::Full => 0x0107,
            Dev::Random => 0x0109,
            Dev::Console => 0x0501,
        }
    }
}

/// Files under `/proc` whose contents the kernel generates when opened.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProcNode {
    /// `/proc/self/maps`
    Maps,
    /// `/proc/self/exe` (a symlink to the executable)
    Exe,
    /// `/proc/self/cmdline`
    Cmdline,
    /// `/proc/self/auxv`
    Auxv,
    /// `/proc/self/status`
    Status,
    /// `/proc/self/stat`
    Stat,
    /// `/proc/self/mounts`
    Mounts,
    /// `/proc/self/mountinfo`
    Mountinfo,
    /// `/proc/self/fd` (a directory of symlinks to open files)
    FdDir,
    /// `/proc/meminfo`
    Meminfo,
    /// `/proc/uptime`
    Uptime,
    /// `/proc/interrupts`
    Interrupts,
}

/// What an inode is.
pub enum Kind {
    /// regular file
    File(Blob),
    /// directory
    Dir {
        /// names in this directory
        entries: BTreeMap<Vec<u8>, Ino>,
        /// the directory containing this one (itself for the root)
        parent: Ino,
    },
    /// symbolic link and its target
    Symlink(Vec<u8>),
    /// character device
    Dev(Dev),
    /// named pipe; the kernel attaches a pipe when it is opened
    Fifo(Option<usize>),
    /// kernel-generated file
    Proc(ProcNode),
    /// a bound Unix-domain socket (the kernel's socket id)
    Socket(usize),
}

/// A file, directory or other object in the tree.
pub struct Inode {
    /// type and permission bits
    pub mode: u32,
    /// owner
    pub uid: u32,
    /// group
    pub gid: u32,
    /// number of directory entries naming this inode
    pub nlink: u32,
    /// open file descriptions referring to it
    pub opens: u32,
    /// last access
    pub atime: Timespec,
    /// last modification
    pub mtime: Timespec,
    /// last status change
    pub ctime: Timespec,
    /// contents
    pub kind: Kind,
}

impl Inode {
    /// True for a directory.
    pub fn is_dir(&self) -> bool {
        matches!(self.kind, Kind::Dir { .. })
    }
}

/// Per-process context of a path lookup.
pub struct Ctx<'a> {
    /// current working directory
    pub cwd: Ino,
    /// the process's executable (target of `/proc/self/exe`)
    pub exe: &'a [u8],
    /// path of an open file descriptor (targets under `/proc/self/fd`)
    pub fd_path: &'a dyn Fn(u32) -> Option<Vec<u8>>,
}

impl Ctx<'_> {
    /// A context with no process behind it (boot-time setup, tests).
    pub fn kernel() -> Ctx<'static> {
        Ctx { cwd: ROOT, exe: b"", fd_path: &|_| None }
    }
}

/// The filesystem.
pub struct Tmpfs {
    inodes: BTreeMap<Ino, Inode>,
    next: Ino,
    /// The current time, stamped on inodes as they change. The kernel
    /// refreshes it before each syscall.
    pub now: Timespec,
}

impl Default for Tmpfs {
    fn default() -> Self {
        Self::new()
    }
}

fn split_last(path: &[u8]) -> (&[u8], &[u8], bool) {
    let trimmed_len = path.iter().rposition(|&b| b != b'/').map_or(0, |i| i + 1);
    let trailing = trimmed_len < path.len();
    let trimmed = &path[..trimmed_len];
    match trimmed.iter().rposition(|&b| b == b'/') {
        Some(i) => (&path[..i + 1], &trimmed[i + 1..], trailing),
        None => (b".", trimmed, trailing),
    }
}

impl Tmpfs {
    /// An empty filesystem: just the root directory.
    pub fn new() -> Self {
        let mut fs = Tmpfs { inodes: BTreeMap::new(), next: ROOT + 1, now: Timespec::default() };
        fs.inodes.insert(ROOT, fs.inode(S_IFDIR | 0o755, 2, Kind::Dir { entries: BTreeMap::new(), parent: ROOT }));
        fs
    }

    fn inode(&self, mode: u32, nlink: u32, kind: Kind) -> Inode {
        Inode { mode, uid: 0, gid: 0, nlink, opens: 0, atime: self.now, mtime: self.now, ctime: self.now, kind }
    }

    /// The inode numbered `ino`.
    pub fn get(&self, ino: Ino) -> KResult<&Inode> {
        self.inodes.get(&ino).ok_or(Errno::ENOENT)
    }

    /// The inode numbered `ino`, mutably.
    pub fn get_mut(&mut self, ino: Ino) -> KResult<&mut Inode> {
        self.inodes.get_mut(&ino).ok_or(Errno::ENOENT)
    }

    /// Number of inodes (for `statfs`).
    pub fn inode_count(&self) -> usize {
        self.inodes.len()
    }

    fn dir(&self, ino: Ino) -> KResult<(&BTreeMap<Vec<u8>, Ino>, Ino)> {
        match &self.get(ino)?.kind {
            Kind::Dir { entries, parent } => Ok((entries, *parent)),
            _ => Err(Errno::ENOTDIR),
        }
    }

    fn dir_mut(&mut self, ino: Ino) -> KResult<&mut BTreeMap<Vec<u8>, Ino>> {
        match &mut self.get_mut(ino)?.kind {
            Kind::Dir { entries, .. } => Ok(entries),
            _ => Err(Errno::ENOTDIR),
        }
    }

    /// The entry `name` of directory `dir` (`.` and `..` included).
    pub fn lookup(&self, dir: Ino, name: &[u8]) -> KResult<Ino> {
        let (entries, parent) = self.dir(dir)?;
        match name {
            b"." => Ok(dir),
            b".." => Ok(parent),
            _ if name.len() > NAME_MAX => Err(Errno::ENAMETOOLONG),
            _ => entries.get(name).copied().ok_or(Errno::ENOENT),
        }
    }

    /// The target of `ino` if following it means jumping elsewhere: a
    /// symlink, `/proc/self/exe`, or an entry of `/proc/self/fd`.
    fn link_target(&self, ctx: &Ctx, dir: Ino, name: &[u8], ino: Option<Ino>) -> Option<Vec<u8>> {
        if let Some(ino) = ino {
            return match &self.get(ino).ok()?.kind {
                Kind::Symlink(t) => Some(t.clone()),
                Kind::Proc(ProcNode::Exe) => Some(ctx.exe.to_vec()),
                _ => None,
            };
        }
        if matches!(self.get(dir).ok()?.kind, Kind::Proc(ProcNode::FdDir)) {
            let fd: u32 = core::str::from_utf8(name).ok()?.parse().ok()?;
            return (ctx.fd_path)(fd);
        }
        None
    }

    /// Resolve `path` relative to `start` (or the root, if absolute).
    /// `follow` says whether a symlink in the last component is followed.
    pub fn resolve(&self, ctx: &Ctx, start: Ino, path: &[u8], follow: bool) -> KResult<Ino> {
        if path.is_empty() {
            return Err(Errno::ENOENT);
        }
        if path.len() >= PATH_MAX {
            return Err(Errno::ENAMETOOLONG);
        }
        let mut cur = if path[0] == b'/' { ROOT } else { start };
        let mut rest: Vec<u8> = path.to_vec();
        let mut links = 0;
        loop {
            let skip = rest.iter().position(|&b| b != b'/').unwrap_or(rest.len());
            let end = rest[skip..].iter().position(|&b| b == b'/').map_or(rest.len(), |i| skip + i);
            let comp = rest[skip..end].to_vec();
            let after = rest[end..].to_vec();
            if comp.is_empty() {
                return Ok(cur);
            }
            let last = after.iter().all(|&b| b == b'/');
            let must_dir = !after.is_empty();
            let is_fd_dir = matches!(self.get(cur)?.kind, Kind::Proc(ProcNode::FdDir));
            let next = if !is_fd_dir {
                Some(self.lookup(cur, &comp)?)
            } else if comp == b"." {
                // the directory itself: what a path relative to it starts with
                Some(cur)
            } else {
                None
            };
            let target = if !last || follow || must_dir || is_fd_dir { self.link_target(ctx, cur, &comp, next) } else { None };
            if let Some(target) = target {
                links += 1;
                if links > MAX_LINKS {
                    return Err(Errno::ELOOP);
                }
                if target.is_empty() {
                    return Err(Errno::ENOENT);
                }
                if target[0] == b'/' {
                    cur = ROOT;
                }
                rest = target;
                rest.extend_from_slice(&after);
                if rest.len() >= PATH_MAX {
                    return Err(Errno::ENAMETOOLONG);
                }
                continue;
            }
            let next = next.ok_or(Errno::ENOENT)?;
            if last {
                let n = self.get(next)?;
                // /proc/self/fd is a directory whose entries exist only per process
                if must_dir && !n.is_dir() && !matches!(n.kind, Kind::Proc(ProcNode::FdDir)) {
                    return Err(Errno::ENOTDIR);
                }
                return Ok(next);
            }
            cur = next;
            rest = after;
        }
    }

    /// Resolve all but the last component of `path`: the directory, the
    /// final name, and whether the path ended in a slash.
    pub fn resolve_parent(&self, ctx: &Ctx, start: Ino, path: &[u8]) -> KResult<(Ino, Vec<u8>, bool)> {
        if path.is_empty() {
            return Err(Errno::ENOENT);
        }
        let (dir, name, trailing) = split_last(path);
        if name.is_empty() {
            // "/" itself has no parent entry to operate on
            return Err(Errno::EBUSY);
        }
        if name.len() > NAME_MAX {
            return Err(Errno::ENAMETOOLONG);
        }
        let parent = self.resolve(ctx, start, dir, true)?;
        let p = self.get(parent)?;
        // /proc/self/fd is a directory whose entries exist only per process
        if !p.is_dir() && !matches!(p.kind, Kind::Proc(ProcNode::FdDir)) {
            return Err(Errno::ENOTDIR);
        }
        Ok((parent, name.to_vec(), trailing))
    }

    fn insert(&mut self, dir: Ino, name: &[u8], mode: u32, kind: Kind) -> KResult<Ino> {
        if name == b"." || name == b".." || self.dir(dir)?.0.contains_key(name) {
            return Err(Errno::EEXIST);
        }
        if name.is_empty() || name.contains(&b'/') {
            return Err(Errno::EINVAL);
        }
        let ino = self.next;
        self.next += 1;
        let is_dir = matches!(kind, Kind::Dir { .. });
        let inode = self.inode(mode, if is_dir { 2 } else { 1 }, kind);
        self.inodes.insert(ino, inode);
        self.dir_mut(dir)?.insert(name.to_vec(), ino);
        let now = self.now;
        let d = self.get_mut(dir)?;
        d.mtime = now;
        d.ctime = now;
        if is_dir {
            d.nlink += 1;
        }
        Ok(ino)
    }

    /// Create an empty regular file.
    pub fn create(&mut self, dir: Ino, name: &[u8], mode: u32) -> KResult<Ino> {
        self.insert(dir, name, S_IFREG | (mode & 0o7777), Kind::File(Blob::default()))
    }

    /// Create a directory.
    pub fn mkdir(&mut self, dir: Ino, name: &[u8], mode: u32) -> KResult<Ino> {
        self.insert(dir, name, S_IFDIR | (mode & 0o7777), Kind::Dir { entries: BTreeMap::new(), parent: dir })
    }

    /// Create a symbolic link.
    pub fn symlink(&mut self, dir: Ino, name: &[u8], target: &[u8]) -> KResult<Ino> {
        if target.is_empty() {
            return Err(Errno::ENOENT);
        }
        self.insert(dir, name, S_IFLNK | 0o777, Kind::Symlink(target.to_vec()))
    }

    /// Create a special file: device, FIFO, socket or `/proc` node.
    pub fn mknod(&mut self, dir: Ino, name: &[u8], mode: u32, kind: Kind) -> KResult<Ino> {
        let ty = match &kind {
            Kind::Dev(Dev::Block(_)) => S_IFBLK,
            Kind::Dev(_) => S_IFCHR,
            Kind::Fifo(_) => S_IFIFO,
            Kind::Socket(_) => S_IFSOCK,
            Kind::Proc(ProcNode::Exe) => S_IFLNK,
            Kind::Proc(ProcNode::FdDir) => S_IFDIR,
            Kind::Proc(_) => S_IFREG,
            _ => return Err(Errno::EINVAL),
        };
        self.insert(dir, name, ty | (mode & 0o7777), kind)
    }

    /// Add a hard link `name` in `dir` to `target`.
    pub fn link(&mut self, dir: Ino, name: &[u8], target: Ino) -> KResult<()> {
        if self.get(target)?.is_dir() {
            return Err(Errno::EPERM);
        }
        if self.dir(dir)?.0.contains_key(name) {
            return Err(Errno::EEXIST);
        }
        self.dir_mut(dir)?.insert(name.to_vec(), target);
        let now = self.now;
        let t = self.get_mut(target)?;
        t.nlink += 1;
        t.ctime = now;
        Ok(())
    }

    fn drop_link(&mut self, ino: Ino) {
        let now = self.now;
        if let Some(i) = self.inodes.get_mut(&ino) {
            i.nlink = i.nlink.saturating_sub(1);
            i.ctime = now;
            if i.nlink == 0 && i.opens == 0 {
                self.inodes.remove(&ino);
            }
        }
    }

    /// Note that an open file description refers to `ino`.
    pub fn open_ref(&mut self, ino: Ino) {
        if let Some(i) = self.inodes.get_mut(&ino) {
            i.opens += 1;
        }
    }

    /// Drop a reference taken with [`Tmpfs::open_ref`]; an unlinked file is
    /// freed with its last reference.
    pub fn close_ref(&mut self, ino: Ino) {
        if let Some(i) = self.inodes.get_mut(&ino) {
            i.opens = i.opens.saturating_sub(1);
            if i.nlink == 0 && i.opens == 0 {
                self.inodes.remove(&ino);
            }
        }
    }

    /// Remove the non-directory entry `name` from `dir`.
    pub fn unlink(&mut self, dir: Ino, name: &[u8]) -> KResult<()> {
        let ino = self.lookup(dir, name)?;
        if self.get(ino)?.is_dir() {
            return Err(Errno::EISDIR);
        }
        self.dir_mut(dir)?.remove(name);
        let now = self.now;
        self.get_mut(dir)?.mtime = now;
        self.drop_link(ino);
        Ok(())
    }

    /// Remove the empty directory `name` from `dir`.
    pub fn rmdir(&mut self, dir: Ino, name: &[u8]) -> KResult<()> {
        if name == b"." {
            return Err(Errno::EINVAL);
        }
        if name == b".." {
            return Err(Errno::ENOTEMPTY);
        }
        let ino = self.lookup(dir, name)?;
        if !self.dir(ino)?.0.is_empty() {
            return Err(Errno::ENOTEMPTY);
        }
        self.dir_mut(dir)?.remove(name);
        let now = self.now;
        let d = self.get_mut(dir)?;
        d.nlink = d.nlink.saturating_sub(1);
        d.mtime = now;
        if let Some(i) = self.inodes.get_mut(&ino) {
            i.nlink = 0;
            if i.opens == 0 {
                self.inodes.remove(&ino);
            }
        }
        Ok(())
    }

    /// Every inode below directory `dir` (not `dir` itself).
    pub fn descendants(&self, dir: Ino) -> Vec<Ino> {
        let (mut out, mut todo) = (Vec::new(), vec![dir]);
        while let Some(d) = todo.pop() {
            // only a directory has entries to add
            if let Ok((entries, _)) = self.dir(d) {
                out.extend(entries.values());
                todo.extend(entries.values());
            }
        }
        out
    }

    /// Remove everything below directory `dir`, which stays.
    pub fn clear_dir(&mut self, dir: Ino) -> KResult<()> {
        let mut path = vec![dir];
        while let Some(&d) = path.last() {
            let entries: Vec<(Vec<u8>, Ino)> = self.dir(d)?.0.iter().map(|(n, &i)| (n.clone(), i)).collect();
            let mut emptied = true;
            for (name, i) in entries {
                if !self.get(i)?.is_dir() {
                    self.unlink(d, &name)?;
                } else if self.dir(i)?.0.is_empty() {
                    self.rmdir(d, &name)?;
                } else {
                    // empty it first, then come back for it
                    path.push(i);
                    emptied = false;
                    break;
                }
            }
            if emptied {
                path.pop();
            }
        }
        Ok(())
    }

    fn is_ancestor(&self, ancestor: Ino, mut of: Ino) -> bool {
        loop {
            if of == ancestor {
                return true;
            }
            match self.dir(of) {
                Ok((_, parent)) if parent != of => of = parent,
                _ => return false,
            }
        }
    }

    /// Move `old_name` in `old_dir` to `new_name` in `new_dir`, replacing a
    /// compatible existing target unless `noreplace`.
    pub fn rename(&mut self, old_dir: Ino, old_name: &[u8], new_dir: Ino, new_name: &[u8], noreplace: bool) -> KResult<()> {
        for n in [old_name, new_name] {
            if n == b"." || n == b".." {
                return Err(Errno::EBUSY);
            }
        }
        let ino = self.lookup(old_dir, old_name)?;
        let moving_dir = self.get(ino)?.is_dir();
        if moving_dir && self.is_ancestor(ino, new_dir) {
            return Err(Errno::EINVAL);
        }
        match self.lookup(new_dir, new_name) {
            Ok(_) if noreplace => return Err(Errno::EEXIST),
            // two names of one file: nothing to do, both stay
            Ok(existing) if existing == ino => return Ok(()),
            Ok(existing) => {
                let target_dir = self.get(existing)?.is_dir();
                match (moving_dir, target_dir) {
                    (true, true) => self.rmdir(new_dir, new_name)?,
                    (false, false) => self.unlink(new_dir, new_name)?,
                    (true, false) => return Err(Errno::ENOTDIR),
                    (false, true) => return Err(Errno::EISDIR),
                }
            }
            Err(Errno::ENOENT) => {}
            Err(e) => return Err(e),
        }
        self.dir_mut(old_dir)?.remove(old_name);
        self.dir_mut(new_dir)?.insert(new_name.to_vec(), ino);
        let now = self.now;
        if moving_dir {
            if let Kind::Dir { parent, .. } = &mut self.get_mut(ino)?.kind {
                *parent = new_dir;
            }
            let o = self.get_mut(old_dir)?;
            o.nlink = o.nlink.saturating_sub(1);
            self.get_mut(new_dir)?.nlink += 1;
        }
        for d in [old_dir, new_dir] {
            let d = self.get_mut(d)?;
            d.mtime = now;
            d.ctime = now;
        }
        self.get_mut(ino)?.ctime = now;
        Ok(())
    }

    /// Read from a regular file at `off`.
    pub fn read(&self, ino: Ino, off: u64, buf: &mut [u8]) -> KResult<usize> {
        match &self.get(ino)?.kind {
            Kind::File(b) => {
                let data = b.as_slice();
                let start = (off.min(data.len() as u64)) as usize;
                let n = buf.len().min(data.len() - start);
                buf[..n].copy_from_slice(&data[start..start + n]);
                Ok(n)
            }
            Kind::Dir { .. } => Err(Errno::EISDIR),
            _ => Err(Errno::EINVAL),
        }
    }

    /// Write to a regular file at `off`, extending it (with zeros) as needed.
    pub fn write(&mut self, ino: Ino, off: u64, data: &[u8]) -> KResult<usize> {
        let now = self.now;
        let i = self.get_mut(ino)?;
        let Kind::File(b) = &mut i.kind else { return Err(Errno::EINVAL) };
        let end = off.checked_add(data.len() as u64).filter(|&e| e <= i64::MAX as u64).ok_or(Errno::EFBIG)? as usize;
        let v = b.make_mut();
        if v.len() < end {
            v.try_reserve(end - v.len()).map_err(|_| Errno::ENOSPC)?;
            v.resize(end, 0);
        }
        v[off as usize..end].copy_from_slice(data);
        i.mtime = now;
        i.ctime = now;
        Ok(data.len())
    }

    /// Set a regular file's length.
    pub fn truncate(&mut self, ino: Ino, len: u64) -> KResult<()> {
        let now = self.now;
        let i = self.get_mut(ino)?;
        match &mut i.kind {
            Kind::File(b) => {
                let len = usize::try_from(len).map_err(|_| Errno::EFBIG)?;
                if len != b.len() {
                    let v = b.make_mut();
                    if len > v.len() {
                        v.try_reserve(len - v.len()).map_err(|_| Errno::ENOSPC)?;
                    }
                    v.resize(len, 0);
                }
                i.mtime = now;
                i.ctime = now;
                Ok(())
            }
            Kind::Dir { .. } => Err(Errno::EISDIR),
            _ => Err(Errno::EINVAL),
        }
    }

    /// Metadata of `ino`.
    pub fn stat(&self, ino: Ino) -> KResult<Stat> {
        let i = self.get(ino)?;
        let (size, rdev) = match &i.kind {
            Kind::File(b) => (b.len() as u64, 0),
            Kind::Symlink(t) => (t.len() as u64, 0),
            Kind::Dir { entries, .. } => (entries.len() as u64 * 32 + 64, 0),
            Kind::Dev(d) => (0, d.rdev()),
            _ => (0, 0),
        };
        Ok(Stat { ino, mode: i.mode, nlink: i.nlink, uid: i.uid, gid: i.gid, rdev, size, atime: i.atime, mtime: i.mtime, ctime: i.ctime })
    }

    /// The entries of a directory, `.` and `..` first: name, inode, `d_type`.
    pub fn readdir(&self, ino: Ino) -> KResult<Vec<(Vec<u8>, Ino, u8)>> {
        let (entries, parent) = self.dir(ino)?;
        let mut out = vec![(b".".to_vec(), ino, abi::DT_DIR), (b"..".to_vec(), parent, abi::DT_DIR)];
        for (name, &i) in entries {
            let mode = self.get(i).map_or(S_IFREG, |n| n.mode);
            out.push((name.clone(), i, abi::dtype(mode)));
        }
        Ok(out)
    }

    /// The absolute path of a directory.
    pub fn dir_path(&self, mut ino: Ino) -> KResult<Vec<u8>> {
        let mut parts: Vec<Vec<u8>> = Vec::new();
        while ino != ROOT {
            let (_, parent) = self.dir(ino)?;
            let (entries, _) = self.dir(parent)?;
            // an unlinked directory has no path any more
            let name = entries.iter().find(|&(_, &i)| i == ino).map(|(n, _)| n.clone()).ok_or(Errno::ENOENT)?;
            parts.push(name);
            ino = parent;
        }
        let mut out = Vec::new();
        for p in parts.iter().rev() {
            out.push(b'/');
            out.extend_from_slice(p);
        }
        if out.is_empty() {
            out.push(b'/');
        }
        Ok(out)
    }

    /// A canonical path of inode `ino`: for a file with several hard links,
    /// the first one found. `None` once it is unlinked.
    pub fn path_of(&self, ino: Ino) -> Option<Vec<u8>> {
        if self.get(ino).ok()?.is_dir() {
            return self.dir_path(ino).ok();
        }
        let (dir, name) = self.inodes.iter().find_map(|(&d, i)| match &i.kind {
            Kind::Dir { entries, .. } => entries.iter().find(|&(_, &e)| e == ino).map(|(n, _)| (d, n.clone())),
            _ => None,
        })?;
        let mut path = self.dir_path(dir).ok()?;
        if path.last() != Some(&b'/') {
            path.push(b'/');
        }
        path.extend_from_slice(&name);
        Some(path)
    }

    /// Create every missing directory of `path` (absolute or relative to
    /// the root) and return the last one.
    pub fn mkdir_all(&mut self, path: &[u8]) -> KResult<Ino> {
        let mut cur = ROOT;
        for comp in path.split(|&b| b == b'/').filter(|c| !c.is_empty() && *c != b".") {
            cur = match self.lookup(cur, comp) {
                Ok(_) => self.resolve(&Ctx::kernel(), cur, comp, true)?,
                Err(Errno::ENOENT) => self.mkdir(cur, comp, 0o755)?,
                Err(e) => return Err(e),
            };
        }
        Ok(cur)
    }

    /// Unpack an initramfs (`newc` cpio) into the tree. Regular files refer
    /// to the archive's bytes without copying. Returns the number of
    /// entries created.
    pub fn unpack_cpio(&mut self, archive: &'static [u8]) -> KResult<usize> {
        let mut n = 0;
        for entry in cpio::Archive::new(archive) {
            let e = entry?;
            if e.name.is_empty() || e.name == b"." {
                continue;
            }
            let (dir, name, _) = split_last(e.name);
            let parent = self.mkdir_all(dir)?;
            let made = match e.mode & S_IFMT {
                S_IFDIR => match self.mkdir(parent, name, e.mode) {
                    Err(Errno::EEXIST) => self.lookup(parent, name),
                    r => r,
                },
                S_IFLNK => self.symlink(parent, name, e.data),
                S_IFREG => {
                    let ino = self.create(parent, name, e.mode)?;
                    self.get_mut(ino)?.kind = Kind::File(Blob::Static(e.data));
                    Ok(ino)
                }
                S_IFCHR => {
                    let dev = match (e.rdev.0, e.rdev.1) {
                        (1, 3) => Dev::Null,
                        (1, 5) => Dev::Zero,
                        (1, 7) => Dev::Full,
                        (1, 8) | (1, 9) => Dev::Random,
                        _ => Dev::Console,
                    };
                    self.mknod(parent, name, e.mode, Kind::Dev(dev))
                }
                S_IFIFO => self.mknod(parent, name, e.mode, Kind::Fifo(None)),
                _ => continue,
            };
            let ino = made?;
            let i = self.get_mut(ino)?;
            i.uid = e.uid;
            i.gid = e.gid;
            i.mtime = Timespec { sec: e.mtime as i64, nsec: 0 };
            n += 1;
        }
        Ok(n)
    }

    /// Create the device nodes and `/proc` entries every process expects,
    /// leaving alone whatever the initramfs already provided.
    pub fn populate_system(&mut self) -> KResult<()> {
        let dev = self.mkdir_all(b"/dev")?;
        for (name, d) in [
            (&b"null"[..], Dev::Null),
            (b"zero", Dev::Zero),
            (b"full", Dev::Full),
            (b"random", Dev::Random),
            (b"urandom", Dev::Random),
            (b"console", Dev::Console),
            (b"tty", Dev::Console),
        ] {
            match self.mknod(dev, name, 0o666, Kind::Dev(d)) {
                Ok(_) | Err(Errno::EEXIST) => {}
                Err(e) => return Err(e),
            }
        }
        for d in [&b"/dev/pts"[..], b"/dev/shm", b"/tmp", b"/run", b"/sys", b"/etc", b"/proc/sys/kernel"] {
            self.mkdir_all(d)?;
        }
        let me = self.mkdir_all(b"/proc/self")?;
        for (name, node) in [
            (&b"maps"[..], ProcNode::Maps),
            (b"exe", ProcNode::Exe),
            (b"cmdline", ProcNode::Cmdline),
            (b"auxv", ProcNode::Auxv),
            (b"status", ProcNode::Status),
            (b"stat", ProcNode::Stat),
            (b"mounts", ProcNode::Mounts),
            (b"mountinfo", ProcNode::Mountinfo),
            (b"fd", ProcNode::FdDir),
        ] {
            let mode = if node == ProcNode::Exe { 0o777 } else { 0o444 };
            self.mknod(me, name, mode, Kind::Proc(node))?;
        }
        let proc = self.resolve(&Ctx::kernel(), ROOT, b"/proc", true)?;
        self.mknod(proc, b"meminfo", 0o444, Kind::Proc(ProcNode::Meminfo))?;
        self.mknod(proc, b"uptime", 0o444, Kind::Proc(ProcNode::Uptime))?;
        self.mknod(proc, b"interrupts", 0o444, Kind::Proc(ProcNode::Interrupts))?;
        self.symlink(proc, b"mounts", b"self/mounts")?;
        Ok(())
    }

    /// Create or replace a small regular file at an absolute path (boot-time
    /// files such as `/proc/version`).
    pub fn write_file(&mut self, path: &[u8], data: &[u8]) -> KResult<()> {
        let (dir, name, _) = split_last(path);
        let parent = self.mkdir_all(dir)?;
        let ino = match self.create(parent, name, 0o644) {
            Err(Errno::EEXIST) => self.lookup(parent, name)?,
            r => r?,
        };
        self.truncate(ino, 0)?;
        self.write(ino, 0, data).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fs() -> Tmpfs {
        let mut fs = Tmpfs::new();
        fs.now = Timespec { sec: 100, nsec: 0 };
        fs
    }

    fn r(fs: &Tmpfs, path: &str) -> KResult<Ino> {
        fs.resolve(&Ctx::kernel(), ROOT, path.as_bytes(), true)
    }

    /// The tree rust-std's `fs` example builds to exercise `canonicalize`.
    fn tree() -> Tmpfs {
        let mut fs = fs();
        let a = fs.mkdir(ROOT, b"a", 0o755).unwrap();
        let hello = fs.create(a, b"hello.txt", 0o644).unwrap();
        fs.write(hello, 0, b"hi").unwrap();
        let b = fs.mkdir(a, b"b", 0o755).unwrap();
        let c = fs.mkdir(b, b"c", 0o755).unwrap();
        fs.create(c, b"moved.txt", 0o644).unwrap();
        fs.symlink(a, b"chain1", b"hello.txt").unwrap();
        fs.symlink(a, b"chain2", b"chain1").unwrap();
        fs.symlink(a, b"dirlink", b"b/c").unwrap();
        fs.symlink(a, b"abs", b"/a/b").unwrap();
        fs.symlink(a, b"dangling", b"nowhere").unwrap();
        fs.symlink(a, b"loop1", b"loop2").unwrap();
        fs.symlink(a, b"loop2", b"loop1").unwrap();
        fs
    }

    #[test]
    fn path_resolution_matches_linux() {
        let fs = tree();
        let hello = r(&fs, "/a/hello.txt").unwrap();
        assert_eq!(r(&fs, "a/chain2"), Ok(hello));
        assert_eq!(r(&fs, "/a/./b/../chain2"), Ok(hello));
        let c = r(&fs, "/a/b/c").unwrap();
        assert_eq!(r(&fs, "/a/dirlink/"), Ok(c));
        assert_eq!(r(&fs, "/a/dirlink/.."), r(&fs, "/a/b"));
        assert_eq!(r(&fs, "/a/dirlink/../../a//b/c/"), Err(Errno::ENOENT), "/a/a does not exist");
        assert_eq!(r(&fs, "/a/dirlink/../..//b/c/"), Ok(c));
        assert_eq!(r(&fs, "/a/abs/c/moved.txt"), r(&fs, "/a/b/c/moved.txt"));
        assert_eq!(r(&fs, "/a/hello.txt/"), Err(Errno::ENOTDIR));
        assert_eq!(r(&fs, "/a/hello.txt/.."), Err(Errno::ENOTDIR));
        assert_eq!(r(&fs, "/a/chain2/"), Err(Errno::ENOTDIR));
        assert_eq!(r(&fs, "/a/dangling"), Err(Errno::ENOENT));
        assert_eq!(r(&fs, "/a/loop1"), Err(Errno::ELOOP));
        assert_eq!(r(&fs, "/a/missing/.."), Err(Errno::ENOENT));
        assert_eq!(r(&fs, "/"), Ok(ROOT));
        assert_eq!(r(&fs, "//"), Ok(ROOT));
        assert_eq!(r(&fs, "/.."), Ok(ROOT));
        assert_eq!(r(&fs, ""), Err(Errno::ENOENT));
        // without following, the link itself is found
        let link = fs.resolve(&Ctx::kernel(), ROOT, b"/a/chain2", false).unwrap();
        assert_ne!(link, hello);
        assert!(matches!(fs.get(link).unwrap().kind, Kind::Symlink(_)));
        // ... unless a slash follows it
        assert_eq!(fs.resolve(&Ctx::kernel(), ROOT, b"/a/dirlink/", false), Ok(c));
        let long = alloc::vec![b'x'; 300];
        assert_eq!(fs.lookup(ROOT, &long), Err(Errno::ENAMETOOLONG));
        assert_eq!(fs.resolve(&Ctx::kernel(), ROOT, &alloc::vec![b'a'; 5000], true), Err(Errno::ENAMETOOLONG));
    }

    #[test]
    fn relative_paths_start_at_the_given_directory() {
        let fs = tree();
        let b = r(&fs, "/a/b").unwrap();
        assert_eq!(fs.resolve(&Ctx::kernel(), b, b"c/moved.txt", true), r(&fs, "/a/b/c/moved.txt"));
        assert_eq!(fs.resolve(&Ctx::kernel(), b, b"../hello.txt", true), r(&fs, "/a/hello.txt"));
        let (parent, name, trailing) = fs.resolve_parent(&Ctx::kernel(), b, b"c/new/").unwrap();
        assert_eq!((parent, name.as_slice(), trailing), (r(&fs, "/a/b/c").unwrap(), &b"new"[..], true));
        let (parent, name, trailing) = fs.resolve_parent(&Ctx::kernel(), b, b"plain").unwrap();
        assert_eq!((parent, name.as_slice(), trailing), (b, &b"plain"[..], false));
        assert_eq!(fs.resolve_parent(&Ctx::kernel(), b, b"/").unwrap_err(), Errno::EBUSY);
        assert_eq!(fs.resolve_parent(&Ctx::kernel(), b, b"").unwrap_err(), Errno::ENOENT);
        assert_eq!(fs.resolve_parent(&Ctx::kernel(), b, b"/a/hello.txt/x").unwrap_err(), Errno::ENOTDIR);
        assert_eq!(fs.resolve_parent(&Ctx::kernel(), b, b"/nope/x").unwrap_err(), Errno::ENOENT);
    }

    #[test]
    fn files_read_write_and_truncate() {
        let mut fs = fs();
        let f = fs.create(ROOT, b"f", 0o600).unwrap();
        assert_eq!(fs.create(ROOT, b"f", 0o600), Err(Errno::EEXIST));
        assert_eq!(fs.write(f, 3, b"abc"), Ok(3));
        let mut buf = [9u8; 10];
        assert_eq!(fs.read(f, 0, &mut buf), Ok(6));
        assert_eq!(&buf[..6], b"\0\0\0abc");
        assert_eq!(fs.read(f, 100, &mut buf), Ok(0));
        fs.truncate(f, 4).unwrap();
        fs.truncate(f, 8).unwrap();
        assert_eq!(fs.read(f, 0, &mut buf), Ok(8));
        assert_eq!(&buf[..8], b"\0\0\0a\0\0\0\0");
        let st = fs.stat(f).unwrap();
        assert_eq!((st.size, st.mode, st.nlink), (8, S_IFREG | 0o600, 1));
        assert_eq!(fs.read(ROOT, 0, &mut buf), Err(Errno::EISDIR));
        assert_eq!(fs.truncate(ROOT, 0), Err(Errno::EISDIR));
        assert_eq!(fs.write(ROOT, 0, b"x"), Err(Errno::EINVAL));
        assert_eq!(fs.write(f, u64::MAX - 1, b"xyz"), Err(Errno::EFBIG));
        let l = fs.symlink(ROOT, b"l", b"f").unwrap();
        assert_eq!(fs.read(l, 0, &mut buf), Err(Errno::EINVAL));
        assert_eq!(fs.truncate(l, 0), Err(Errno::EINVAL));
        assert_eq!(fs.stat(l).unwrap().size, 1);
        assert_eq!(fs.symlink(ROOT, b"e", b""), Err(Errno::ENOENT));
        assert_eq!(fs.create(ROOT, b"a/b", 0), Err(Errno::EINVAL));
        assert_eq!(fs.create(ROOT, b".", 0), Err(Errno::EEXIST));
    }

    #[test]
    fn directories_links_and_removal() {
        let mut fs = fs();
        let d = fs.mkdir(ROOT, b"d", 0o755).unwrap();
        assert_eq!(fs.stat(ROOT).unwrap().nlink, 3);
        let f = fs.create(d, b"f", 0o644).unwrap();
        fs.link(ROOT, b"hard", f).unwrap();
        assert_eq!(fs.stat(f).unwrap().nlink, 2);
        assert_eq!(fs.link(ROOT, b"hard", f), Err(Errno::EEXIST));
        assert_eq!(fs.link(ROOT, b"dd", d), Err(Errno::EPERM));
        assert_eq!(fs.rmdir(ROOT, b"d"), Err(Errno::ENOTEMPTY));
        assert_eq!(fs.unlink(ROOT, b"d"), Err(Errno::EISDIR));
        assert_eq!(fs.rmdir(d, b"f"), Err(Errno::ENOTDIR));
        assert_eq!(fs.rmdir(d, b"."), Err(Errno::EINVAL));
        assert_eq!(fs.rmdir(d, b".."), Err(Errno::ENOTEMPTY));
        fs.unlink(d, b"f").unwrap();
        assert_eq!(fs.stat(f).unwrap().nlink, 1, "still reachable through the hard link");
        // an open file survives its last unlink until it is closed
        fs.open_ref(f);
        fs.unlink(ROOT, b"hard").unwrap();
        assert!(fs.get(f).is_ok());
        fs.close_ref(f);
        assert!(fs.get(f).is_err());
        let names: Vec<_> = fs.readdir(ROOT).unwrap().into_iter().map(|e| e.0).collect();
        assert_eq!(names, [&b"."[..], b"..", b"d"]);
        fs.rmdir(ROOT, b"d").unwrap();
        assert_eq!(fs.stat(ROOT).unwrap().nlink, 2);
        assert_eq!(fs.unlink(ROOT, b"nope"), Err(Errno::ENOENT));
        assert_eq!(fs.readdir(f), Err(Errno::ENOENT));
    }

    #[test]
    fn rename_replaces_and_reparents() {
        let mut fs = tree();
        let a = r(&fs, "/a").unwrap();
        let b = r(&fs, "/a/b").unwrap();
        let hello = r(&fs, "/a/hello.txt").unwrap();
        // onto an existing file: replaced
        let other = fs.create(a, b"other", 0o644).unwrap();
        fs.rename(a, b"hello.txt", a, b"other", false).unwrap();
        assert_eq!(r(&fs, "/a/other"), Ok(hello));
        assert!(fs.get(other).is_err());
        assert_eq!(r(&fs, "/a/hello.txt"), Err(Errno::ENOENT));
        // RENAME_NOREPLACE
        fs.create(a, b"x", 0o644).unwrap();
        assert_eq!(fs.rename(a, b"x", a, b"other", true), Err(Errno::EEXIST));
        // a directory moves with its contents and its `..` follows
        fs.rename(a, b"b", ROOT, b"top", false).unwrap();
        assert!(r(&fs, "/top/c/moved.txt").is_ok());
        assert_eq!(fs.lookup(b, b".."), Ok(ROOT));
        assert_eq!(fs.dir_path(r(&fs, "/top/c").unwrap()).unwrap(), b"/top/c");
        // not into itself, not over a mismatched type
        assert_eq!(fs.rename(ROOT, b"top", r(&fs, "/top/c").unwrap(), b"in", false), Err(Errno::EINVAL));
        assert_eq!(fs.rename(ROOT, b"top", a, b"x", false), Err(Errno::ENOTDIR));
        assert_eq!(fs.rename(a, b"x", ROOT, b"top", false), Err(Errno::EISDIR));
        assert_eq!(fs.rename(a, b"x", a, b"x", false), Ok(()));
        assert_eq!(fs.rename(a, b"missing", a, b"y", false), Err(Errno::ENOENT));
        assert_eq!(fs.rename(a, b".", a, b"y", false), Err(Errno::EBUSY));
        // onto an empty directory
        fs.mkdir(ROOT, b"empty", 0o755).unwrap();
        fs.rename(ROOT, b"top", ROOT, b"empty", false).unwrap();
        assert!(r(&fs, "/empty/c").is_ok());
        assert_eq!(fs.dir_path(ROOT).unwrap(), b"/");
    }

    #[test]
    fn initramfs_unpacks_without_copying_file_data() {
        let mut a = Vec::new();
        cpio::append(&mut a, 1, ".", 0o040755, &[]);
        cpio::append(&mut a, 2, "bin/hello", 0o100755, b"ELF");
        cpio::append(&mut a, 3, "bin", 0o040700, &[]);
        cpio::append(&mut a, 4, "sbin/init", 0o120777, b"../bin/hello");
        cpio::append(&mut a, 5, "dev/console", 0o020600, &[]);
        cpio::append(&mut a, 6, "run/fifo", 0o010644, &[]);
        cpio::append(&mut a, 7, "odd", 0o060644, &[]); // block device: skipped
        cpio::finish(&mut a);
        let archive: &'static [u8] = a.leak();
        let mut fs = fs();
        assert_eq!(fs.unpack_cpio(archive), Ok(5));
        let init = r(&fs, "/sbin/init").unwrap();
        assert_eq!(init, r(&fs, "/bin/hello").unwrap());
        let Kind::File(Blob::Static(data)) = &fs.get(init).unwrap().kind else { panic!("not static") };
        assert_eq!(*data, b"ELF");
        assert_eq!(fs.stat(init).unwrap().mode, S_IFREG | 0o755);
        assert!(matches!(fs.get(r(&fs, "/dev/console").unwrap()).unwrap().kind, Kind::Dev(Dev::Console)));
        assert!(matches!(fs.get(r(&fs, "/run/fifo").unwrap()).unwrap().kind, Kind::Fifo(None)));
        assert_eq!(r(&fs, "/odd"), Err(Errno::ENOENT));
        // the system nodes are added around what the archive had
        fs.populate_system().unwrap();
        assert!(matches!(fs.get(r(&fs, "/dev/null").unwrap()).unwrap().kind, Kind::Dev(Dev::Null)));
        assert_eq!(fs.stat(r(&fs, "/dev/urandom").unwrap()).unwrap().rdev, 0x0109);
        assert!(r(&fs, "/tmp").is_ok() && r(&fs, "/proc/self/maps").is_ok());
        assert_eq!(fs.unpack_cpio(b"garbage"), Err(Errno::EINVAL));
    }

    #[test]
    fn proc_self_links_follow_the_process() {
        let mut fs = tree();
        fs.populate_system().unwrap();
        let fd_path = |fd: u32| (fd == 3).then(|| b"/a/b".to_vec());
        let ctx = Ctx { cwd: ROOT, exe: b"/a/hello.txt", fd_path: &fd_path };
        assert_eq!(fs.resolve(&ctx, ROOT, b"/proc/self/exe", true), r(&fs, "/a/hello.txt"));
        assert_eq!(fs.resolve(&ctx, ROOT, b"/proc/self/fd/3/c", true), r(&fs, "/a/b/c"));
        assert_eq!(fs.resolve(&ctx, ROOT, b"/proc/self/fd/3", false), r(&fs, "/a/b"));
        assert_eq!(fs.resolve(&ctx, ROOT, b"/proc/self/fd/9", true), Err(Errno::ENOENT));
        assert_eq!(fs.resolve(&ctx, ROOT, b"/proc/self/fd/x", true), Err(Errno::ENOENT));
        assert_eq!(fs.resolve(&ctx, ROOT, b"/proc/mounts", true), r(&fs, "/proc/self/mounts"));
        // with no executable recorded the link dangles
        assert_eq!(fs.resolve(&Ctx::kernel(), ROOT, b"/proc/self/exe", true), Err(Errno::ENOENT));
        let exe = fs.resolve(&ctx, ROOT, b"/proc/self/exe", false).unwrap();
        assert_eq!(fs.stat(exe).unwrap().mode & S_IFMT, S_IFLNK);
        fs.write_file(b"/proc/version", b"mos\n").unwrap();
        fs.write_file(b"/proc/version", b"v2\n").unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(fs.read(r(&fs, "/proc/version").unwrap(), 0, &mut buf), Ok(3));
        assert!(fs.inode_count() > 20);
        assert_eq!(fs.mknod(ROOT, b"bad", 0, Kind::Symlink(Vec::new())), Err(Errno::EINVAL));
    }

    #[test]
    fn mkdir_all_follows_existing_symlinks() {
        let mut fs = tree();
        let c = r(&fs, "/a/b/c").unwrap();
        assert_eq!(fs.mkdir_all(b"/a/dirlink/new/deeper").map(|i| fs.dir_path(i).unwrap()), Ok(b"/a/b/c/new/deeper".to_vec()));
        assert!(fs.lookup(c, b"new").is_ok());
        assert_eq!(fs.mkdir_all(b"/a/hello.txt/x"), Err(Errno::ENOTDIR));
        let d = fs.mkdir(ROOT, b"gone", 0o755).unwrap();
        fs.open_ref(d);
        fs.rmdir(ROOT, b"gone").unwrap();
        assert_eq!(fs.dir_path(d), Err(Errno::ENOENT));
        fs.close_ref(d);
        assert!(fs.get(d).is_err());
    }
}
