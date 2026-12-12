//! Path-based filesystem calls.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::abi::{self, Packer, S_IFCHR, S_IFIFO, S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK, Stat, Timespec};
use crate::errno::{Errno, KResult};
use crate::fs::{Ctx, Dev, Ino, Kind, ProcNode};
use crate::hal::Hal;
use crate::kernel::{Kernel, Mount, SysErr, SysResult};
use crate::mm::PAGE;
use crate::pipe::Pipe;
use crate::task::{FileKind, Pid, ProcState, Process, State};

const UTIME_NOW: i64 = 0x3fff_ffff;
const UTIME_OMIT: i64 = 0x3fff_fffe;

impl<H: Hal> Kernel<H> {
    /// The directory a relative path starts at for `dirfd`.
    fn start_dir(&self, tid: Pid, dirfd: i32) -> KResult<Ino> {
        if dirfd == abi::AT_FDCWD {
            return Ok(self.proc_of(tid)?.cwd);
        }
        match self.ofds.get(self.ofd_of(tid, dirfd)?).map(|f| &f.kind) {
            Some(FileKind::Dir(i) | FileKind::Path(i)) => Ok(*i),
            Some(_) => Err(Errno::ENOTDIR),
            None => Err(Errno::EBADF),
        }
    }

    /// The inode an open file refers to, if it has one.
    fn ofd_inode(&self, tid: Pid, fd: i32) -> KResult<Ino> {
        match self.ofds.get(self.ofd_of(tid, fd)?).map(|f| &f.kind) {
            Some(FileKind::File(i) | FileKind::Dir(i) | FileKind::Path(i)) => Ok(*i),
            _ => Err(Errno::EINVAL),
        }
    }

    /// Resolve `path` relative to `dirfd`.
    pub(crate) fn resolve_at(&mut self, tid: Pid, dirfd: i32, path: &[u8], follow: bool) -> KResult<Ino> {
        let start = if path.first() == Some(&b'/') { crate::fs::ROOT } else { self.start_dir(tid, dirfd)? };
        self.ctx_resolve(tid, start, path, follow)
    }

    /// Resolve the parent directory of `path` and its last component.
    pub(crate) fn parent_at(&mut self, tid: Pid, dirfd: i32, path: &[u8]) -> KResult<(Ino, Vec<u8>, bool)> {
        let start = if path.first() == Some(&b'/') { crate::fs::ROOT } else { self.start_dir(tid, dirfd)? };
        let p = self.proc_of(tid)?;
        let files = p.files;
        let fd_path = |fd: u32| {
            let ofd = self.fdtables.get(files)?.fds.get(&(fd as i32))?.0;
            self.ofd_path(ofd)
        };
        let ctx = Ctx { cwd: p.cwd, exe: &p.exe, fd_path: &fd_path };
        self.fs.resolve_parent(&ctx, start, path)
    }

    fn absolute(&self, tid: Pid, dirfd: i32, path: &[u8]) -> Vec<u8> {
        if path.first() == Some(&b'/') {
            return path.to_vec();
        }
        let mut out = self.start_dir(tid, dirfd).and_then(|d| self.fs.dir_path(d)).unwrap_or_else(|_| b"/".to_vec());
        if out.last() != Some(&b'/') {
            out.push(b'/');
        }
        out.extend_from_slice(path);
        out
    }

    /// The command name of process `p` (`Name:` in `/proc/self/status`): the
    /// name of its first thread, which is the name the program was run by
    /// until `PR_SET_NAME` changes it.
    fn comm(&self, p: &Process) -> String {
        let leader = self.threads.get(&p.pid).or_else(|| p.threads.first().and_then(|t| self.threads.get(t)));
        String::from_utf8_lossy(leader.map_or(&[][..], |t| &t.name)).into_owned()
    }

    /// The mount table: the root, `/proc` and `/dev`, which are there from
    /// boot, then what `mount` added. Each entry is the mount point, the
    /// filesystem type and the source.
    fn mount_table(&self) -> Vec<[Vec<u8>; 3]> {
        let boot = [[&b"/"[..], b"tmpfs", b"rootfs"], [b"/proc", b"proc", b"proc"], [b"/dev", b"devtmpfs", b"devtmpfs"]];
        let mut table: Vec<[Vec<u8>; 3]> = boot.iter().map(|e| e.map(<[u8]>::to_vec)).collect();
        // a mount point cannot be removed, so each has a path
        table.extend(self.mounts.iter().filter_map(|m| Some([self.fs.dir_path(m.dir).ok()?, m.fstype.clone(), m.source.clone()])));
        table
    }

    /// The contents of a `/proc` file for the calling process.
    fn proc_snapshot(&mut self, tid: Pid, node: ProcNode) -> KResult<Vec<u8>> {
        let p = self.proc_of(tid)?;
        let text = match node {
            ProcNode::Maps => self.spaces.get(p.space).map(|s| s.maps()).unwrap_or_default(),
            ProcNode::Cmdline => {
                let mut v = Vec::new();
                for a in &p.cmdline {
                    v.extend_from_slice(a);
                    v.push(0);
                }
                return Ok(v);
            }
            ProcNode::Auxv => return Ok(p.auxv.clone()),
            ProcNode::Status => {
                let name = self.comm(p);
                format!(
                    "Name:\t{name}\nState:\tR (running)\nTgid:\t{}\nPid:\t{}\nPPid:\t{}\nUid:\t{u}\t{u}\t{u}\t{u}\nGid:\t{g}\t{g}\t{g}\t{g}\nThreads:\t{}\n",
                    p.pid,
                    p.pid,
                    p.ppid,
                    p.threads.len(),
                    u = p.uid,
                    g = p.gid
                )
            }
            ProcNode::Stat => {
                let name = self.comm(p);
                format!("{} ({name}) R {} {} {} 0 0 0 0 0 0 0 0 0 0 0 20 0 {} 0 0 0 0\n", p.pid, p.ppid, p.pgid, p.sid, p.threads.len())
            }
            ProcNode::Mounts | ProcNode::Mountinfo => {
                let mut text = String::new();
                for (i, [dir, fstype, source]) in self.mount_table().iter().enumerate() {
                    let (dir, fstype, source) = (String::from_utf8_lossy(dir), String::from_utf8_lossy(fstype), String::from_utf8_lossy(source));
                    if node == ProcNode::Mounts {
                        text.push_str(&format!("{source} {dir} {fstype} rw 0 0\n"));
                    } else {
                        // mount id, parent id, device (the one `stat` reports for every
                        // file), root, mount point, options, "-", type, source, super options
                        text.push_str(&format!("{} {} 0:1 / {dir} rw - {fstype} {source} rw\n", i + 1, i.min(1)));
                    }
                }
                text
            }
            ProcNode::Meminfo => {
                let (total, free) = (self.frames.total_frames() * 4, self.frames.free_frames() * 4);
                format!(
                    "MemTotal: {total:>14} kB\nMemFree: {free:>15} kB\nMemAvailable: {free:>10} kB\nBuffers: {:>15} kB\nCached: {:>16} kB\nSwapTotal: {:>13} kB\nSwapFree: {:>14} kB\n",
                    0, 0, 0, 0
                )
            }
            ProcNode::Uptime => {
                let ns = self.hal.now_ns();
                format!("{}.{:02} {}.{:02}\n", ns / 1_000_000_000, ns / 10_000_000 % 100, ns / 1_000_000_000, ns / 10_000_000 % 100)
            }
            ProcNode::Interrupts => self.irqs.report(&self.console_rx),
            ProcNode::Exe | ProcNode::FdDir => return Err(Errno::EINVAL),
        };
        Ok(text.into_bytes())
    }

    pub(crate) fn sys_openat(&mut self, tid: Pid, dirfd: i32, path: u64, flags: u32, mode: u32) -> SysResult {
        let path = self.ustr(tid, path)?;
        let follow = flags & abi::o_nofollow(self.arch) == 0;
        let wants_dir = flags & abi::o_directory(self.arch) != 0;
        let acc = flags & abi::O_ACCMODE;
        let mut created = false;
        let ino = match self.resolve_at(tid, dirfd, &path, follow) {
            Ok(_) if flags & (abi::O_CREAT | abi::O_EXCL) == abi::O_CREAT | abi::O_EXCL => return Err(Errno::EEXIST.into()),
            Ok(i) => i,
            Err(Errno::ENOENT) if flags & abi::O_CREAT != 0 => {
                let (parent, name, trailing) = self.parent_at(tid, dirfd, &path)?;
                if trailing {
                    return Err(Errno::EISDIR.into());
                }
                if self.fs.lookup(parent, &name).is_ok() {
                    // a dangling symlink: creating through it is not supported
                    return Err(Errno::ENOENT.into());
                }
                let umask = self.proc_of(tid)?.umask;
                created = true;
                self.fs.create(parent, &name, mode & !umask)?
            }
            Err(e) => return Err(e.into()),
        };
        let abs = self.absolute(tid, dirfd, &path);
        let inode = self.fs.get(ino)?;
        let kind = if flags & abi::O_PATH != 0 {
            FileKind::Path(ino)
        } else {
            match &inode.kind {
                Kind::Symlink(_) | Kind::Proc(ProcNode::Exe) => return Err(Errno::ELOOP.into()),
                Kind::Dir { .. } | Kind::Proc(ProcNode::FdDir) => {
                    if acc != 0 || flags & abi::O_CREAT != 0 {
                        return Err(Errno::EISDIR.into());
                    }
                    FileKind::Dir(ino)
                }
                _ if wants_dir => return Err(Errno::ENOTDIR.into()),
                Kind::File(_) => {
                    if flags & abi::O_TRUNC != 0 && acc != 0 && !created {
                        self.fs.truncate(ino, 0)?;
                    }
                    FileKind::File(ino)
                }
                Kind::Dev(d) => FileKind::Dev(*d),
                Kind::Proc(node) => {
                    let node = *node;
                    FileKind::Snapshot(self.proc_snapshot(tid, node)?)
                }
                Kind::Fifo(pipe) => {
                    let pipe = match pipe {
                        Some(p) if self.pipes.get(*p).is_some() => *p,
                        _ => {
                            let p = self.pipes.insert(Pipe::default());
                            // the inode keeps the pipe alive between opens
                            self.pipes.retain(p);
                            if let Kind::Fifo(slot) = &mut self.fs.get_mut(ino)?.kind {
                                *slot = Some(p);
                            }
                            p
                        }
                    };
                    if acc == abi::O_RDWR {
                        return Err(self.unsupported("opening a FIFO read-write", 0x3000, Errno::EINVAL));
                    }
                    self.fifo_rendezvous(tid, pipe, acc == 0, flags & abi::O_NONBLOCK != 0)?;
                    // wake the opener waiting at the other end
                    self.generation += 1;
                    if acc == 0 { FileKind::PipeR(pipe) } else { FileKind::PipeW(pipe) }
                }
                Kind::Socket(_) => return Err(Errno::ENXIO.into()),
            }
        };
        let status = flags & (abi::O_ACCMODE | abi::O_APPEND | abi::O_NONBLOCK | abi::O_PATH);
        let ofd = self.new_ofd(kind, status, abs);
        match self.install_fd(tid, ofd, flags & abi::O_CLOEXEC != 0, 0) {
            Ok(fd) => Ok(fd as u64),
            Err(e) => {
                self.release_ofd(ofd);
                Err(e.into())
            }
        }
    }

    /// Opening a FIFO waits for the other end, as on Linux: a reader for a
    /// writer and a writer for a reader. Two openers waiting for each other
    /// both proceed, and so does one whose peer came and went meanwhile.
    /// Non-blocking: a reader never waits, a writer without a reader gets
    /// `ENXIO`.
    fn fifo_rendezvous(&mut self, tid: Pid, pipe: usize, reading: bool, nonblock: bool) -> Result<(), SysErr> {
        let p = self.pipes.get(pipe).ok_or(Errno::ENXIO)?;
        let (peers, peer_opens) = if reading { (p.writers, p.w_opens) } else { (p.readers, p.r_opens) };
        let mine = self.fifo_wait.get(&tid).filter(|w| w.0 == pipe && w.1 == reading).map(|w| w.2);
        let peer_waiting = self
            .fifo_wait
            .iter()
            .any(|(t, w)| *t != tid && w.0 == pipe && w.1 != reading && self.threads.get(t).is_some_and(|t| matches!(t.state, State::Blocked(_))));
        if peers > 0 || peer_waiting || mine.is_some_and(|seen| seen != peer_opens) || (nonblock && reading) {
            self.fifo_wait.remove(&tid);
            return Ok(());
        }
        if nonblock {
            return Err(Errno::ENXIO.into());
        }
        self.fifo_wait.entry(tid).or_insert((pipe, reading, peer_opens));
        self.block(None)
    }

    /// Metadata of an open file.
    pub(crate) fn stat_ofd(&self, ofd: usize) -> KResult<Stat> {
        let f = self.ofds.get(ofd).ok_or(Errno::EBADF)?;
        let now = self.fs.now;
        let anon =
            |mode: u32, size: u64, rdev: u32| Stat { ino: 0x1000 + ofd as u64, mode, nlink: 1, uid: 0, gid: 0, rdev, size, atime: now, mtime: now, ctime: now };
        Ok(match &f.kind {
            FileKind::File(i) | FileKind::Dir(i) | FileKind::Path(i) => self.fs.stat(*i)?,
            FileKind::Dev(d @ Dev::Block(_)) => anon(abi::S_IFBLK | 0o600, 0, d.rdev()),
            FileKind::Dev(d) => anon(S_IFCHR | 0o666, 0, d.rdev()),
            FileKind::PipeR(_) | FileKind::PipeW(_) => anon(S_IFIFO | 0o600, 0, 0),
            FileKind::Snapshot(s) => anon(S_IFREG | 0o444, s.len() as u64, 0),
            FileKind::Socket(_) => anon(S_IFSOCK | 0o777, 0, 0),
            FileKind::EventFd(..) | FileKind::Epoll(_) => anon(0o600, 0, 0),
        })
    }

    fn stat_at(&mut self, tid: Pid, dirfd: i32, path: u64, flags: u32) -> KResult<Stat> {
        let path = self.ustr(tid, path)?;
        if path.is_empty() {
            if flags & abi::AT_EMPTY_PATH == 0 {
                return Err(Errno::ENOENT);
            }
            if dirfd == abi::AT_FDCWD {
                let cwd = self.proc_of(tid)?.cwd;
                return self.fs.stat(cwd);
            }
            return self.stat_ofd(self.ofd_of(tid, dirfd)?);
        }
        if flags & abi::AT_SYMLINK_NOFOLLOW != 0
            && let Some((link, _)) = self.fd_link(tid, dirfd, &path)
        {
            return Ok(link);
        }
        let ino = self.resolve_at(tid, dirfd, &path, flags & abi::AT_SYMLINK_NOFOLLOW == 0)?;
        self.fs.stat(ino)
    }

    /// If `path` names an entry of `/proc/self/fd`: what that entry is when
    /// it is not followed (a symlink, as old as its directory), and the path
    /// of the open file it links to.
    fn fd_link(&mut self, tid: Pid, dirfd: i32, path: &[u8]) -> Option<(Stat, Vec<u8>)> {
        let (parent, name, _) = self.parent_at(tid, dirfd, path).ok()?;
        if !matches!(self.fs.get(parent).ok()?.kind, Kind::Proc(ProcNode::FdDir)) {
            return None;
        }
        let fd: i32 = core::str::from_utf8(&name).ok()?.parse().ok()?;
        let target = self.ofd_path(self.ofd_of(tid, fd).ok()?)?;
        let dir = self.fs.stat(parent).ok()?;
        Some((Stat { ino: 0x2000 + fd as u64, mode: S_IFLNK | 0o700, nlink: 1, rdev: 0, size: target.len() as u64, ..dir }, target))
    }

    pub(crate) fn sys_fstat(&mut self, tid: Pid, fd: i32, buf: u64) -> SysResult {
        let st = self.stat_ofd(self.ofd_of(tid, fd)?)?;
        self.uwrite(tid, buf, &st.to_stat(self.arch))?;
        Ok(0)
    }

    pub(crate) fn sys_fstatat(&mut self, tid: Pid, dirfd: i32, path: u64, buf: u64, flags: u32) -> SysResult {
        let st = self.stat_at(tid, dirfd, path, flags)?;
        self.uwrite(tid, buf, &st.to_stat(self.arch))?;
        Ok(0)
    }

    pub(crate) fn sys_statx(&mut self, tid: Pid, dirfd: i32, path: u64, flags: u32, buf: u64) -> SysResult {
        let st = self.stat_at(tid, dirfd, path, flags)?;
        self.uwrite(tid, buf, &st.to_statx())?;
        Ok(0)
    }

    pub(crate) fn sys_readlinkat(&mut self, tid: Pid, dirfd: i32, path: u64, buf: u64, len: u64) -> SysResult {
        let path = self.ustr(tid, path)?;
        if len == 0 {
            return Err(Errno::EINVAL.into());
        }
        // entries of /proc/self/fd are links to the open files' paths
        let target = match self.fd_link(tid, dirfd, &path) {
            Some((_, t)) => t,
            None => {
                let ino = self.resolve_at(tid, dirfd, &path, false)?;
                match &self.fs.get(ino)?.kind {
                    Kind::Symlink(t) => t.clone(),
                    Kind::Proc(ProcNode::Exe) => self.proc_of(tid)?.exe.clone(),
                    _ => return Err(Errno::EINVAL.into()),
                }
            }
        };
        let n = target.len().min(len as usize);
        self.uwrite(tid, buf, &target[..n])?;
        Ok(n as u64)
    }

    pub(crate) fn sys_faccessat(&mut self, tid: Pid, dirfd: i32, path: u64, mode: u64, flags: u32) -> SysResult {
        let path = self.ustr(tid, path)?;
        let ino = self.resolve_at(tid, dirfd, &path, flags & abi::AT_SYMLINK_NOFOLLOW == 0)?;
        // root may read and write anything, but execute only what has an x bit
        let inode = self.fs.get(ino)?;
        if mode & 1 != 0 && !inode.is_dir() && inode.mode & 0o111 == 0 {
            return Err(Errno::EACCES.into());
        }
        Ok(0)
    }

    pub(crate) fn sys_getdents64(&mut self, tid: Pid, fd: i32, buf: u64, len: u64) -> SysResult {
        let ofd = self.ofd_of(tid, fd)?;
        let f = self.ofds.get(ofd).ok_or(Errno::EBADF)?;
        let FileKind::Dir(ino) = f.kind else { return Err(Errno::ENOTDIR.into()) };
        let pos = f.pos as usize;
        let entries = if matches!(self.fs.get(ino)?.kind, Kind::Proc(ProcNode::FdDir)) {
            let files = self.proc_of(tid)?.files;
            let mut v = alloc::vec![(b".".to_vec(), ino, abi::DT_DIR), (b"..".to_vec(), ino, abi::DT_DIR)];
            if let Some(t) = self.fdtables.get(files) {
                v.extend(t.fds.keys().map(|fd| (format!("{fd}").into_bytes(), 0x2000 + *fd as u64, abi::DT_LNK)));
            }
            v
        } else {
            self.fs.readdir(ino)?
        };
        let mut out = Vec::new();
        let mut next = pos;
        for (i, (name, ino, dtype)) in entries.iter().enumerate().skip(pos) {
            let rec = abi::dirent64(*ino, i as i64 + 1, *dtype, name);
            if out.len() + rec.len() > len as usize {
                if out.is_empty() {
                    return Err(Errno::EINVAL.into());
                }
                break;
            }
            out.extend(rec);
            next = i + 1;
        }
        self.uwrite(tid, buf, &out)?;
        if let Some(f) = self.ofds.get_mut(ofd) {
            f.pos = next as u64;
        }
        Ok(out.len() as u64)
    }

    pub(crate) fn sys_getcwd(&mut self, tid: Pid, buf: u64, len: u64) -> SysResult {
        let cwd = self.proc_of(tid)?.cwd;
        let mut path = self.fs.dir_path(cwd)?;
        path.push(0);
        if path.len() as u64 > len {
            return Err(Errno::ERANGE.into());
        }
        self.uwrite(tid, buf, &path)?;
        Ok(path.len() as u64)
    }

    pub(crate) fn sys_chdir(&mut self, tid: Pid, path: u64) -> SysResult {
        let path = self.ustr(tid, path)?;
        let ino = self.resolve_at(tid, abi::AT_FDCWD, &path, true)?;
        if !self.fs.get(ino)?.is_dir() {
            return Err(Errno::ENOTDIR.into());
        }
        self.proc_of_mut(tid)?.cwd = ino;
        Ok(0)
    }

    pub(crate) fn sys_fchdir(&mut self, tid: Pid, fd: i32) -> SysResult {
        let ino = self.ofd_inode(tid, fd)?;
        if !self.fs.get(ino)?.is_dir() {
            return Err(Errno::ENOTDIR.into());
        }
        self.proc_of_mut(tid)?.cwd = ino;
        Ok(0)
    }

    pub(crate) fn sys_mkdirat(&mut self, tid: Pid, dirfd: i32, path: u64, mode: u32) -> SysResult {
        let path = self.ustr(tid, path)?;
        let (parent, name, _) = match self.parent_at(tid, dirfd, &path) {
            // mkdir("/") and friends: the directory exists
            Err(Errno::EBUSY) => return Err(Errno::EEXIST.into()),
            r => r?,
        };
        let umask = self.proc_of(tid)?.umask;
        self.fs.mkdir(parent, &name, mode & !umask)?;
        Ok(0)
    }

    pub(crate) fn sys_mknodat(&mut self, tid: Pid, dirfd: i32, path: u64, mode: u32) -> SysResult {
        let path = self.ustr(tid, path)?;
        let (parent, name, _) = self.parent_at(tid, dirfd, &path)?;
        let umask = self.proc_of(tid)?.umask;
        match mode & S_IFMT {
            0 | S_IFREG => self.fs.create(parent, &name, mode & !umask)?,
            S_IFIFO => self.fs.mknod(parent, &name, mode & !umask, Kind::Fifo(None))?,
            _ => return Err(self.unsupported("mknod of a device node", 0x3001, Errno::EPERM)),
        };
        Ok(0)
    }

    /// Whether entry `name` of `dir` has a filesystem mounted on it: such a
    /// directory stays where it is until it is unmounted.
    fn is_mount_point(&self, dir: Ino, name: &[u8]) -> bool {
        self.fs.lookup(dir, name).is_ok_and(|i| self.mounts.iter().any(|m| m.dir == i))
    }

    pub(crate) fn sys_unlinkat(&mut self, tid: Pid, dirfd: i32, path: u64, flags: u32) -> SysResult {
        let path = self.ustr(tid, path)?;
        let (parent, name, trailing) = self.parent_at(tid, dirfd, &path)?;
        if flags & abi::AT_REMOVEDIR != 0 {
            if self.is_mount_point(parent, &name) {
                return Err(Errno::EBUSY.into());
            }
            self.fs.rmdir(parent, &name)?;
        } else {
            if trailing {
                return Err(Errno::ENOTDIR.into());
            }
            if name == b"." || name == b".." {
                return Err(Errno::EISDIR.into());
            }
            self.fs.unlink(parent, &name)?;
        }
        Ok(0)
    }

    pub(crate) fn sys_renameat(&mut self, tid: Pid, olddir: i32, old: u64, newdir: i32, new: u64, flags: u64) -> SysResult {
        if flags & !abi::RENAME_NOREPLACE != 0 {
            return Err(self.unsupported("renameat2 flags other than RENAME_NOREPLACE", 0x3002, Errno::EINVAL));
        }
        let (old, new) = (self.ustr(tid, old)?, self.ustr(tid, new)?);
        let (op, on, _) = self.parent_at(tid, olddir, &old)?;
        let (np, nn, _) = self.parent_at(tid, newdir, &new)?;
        if self.is_mount_point(op, &on) || self.is_mount_point(np, &nn) {
            return Err(Errno::EBUSY.into());
        }
        self.fs.rename(op, &on, np, &nn, flags & abi::RENAME_NOREPLACE != 0)?;
        Ok(0)
    }

    pub(crate) fn sys_linkat(&mut self, tid: Pid, olddir: i32, old: u64, newdir: i32, new: u64, flags: u32) -> SysResult {
        let (old, new) = (self.ustr(tid, old)?, self.ustr(tid, new)?);
        let target = self.resolve_at(tid, olddir, &old, flags & abi::AT_SYMLINK_FOLLOW != 0)?;
        let (parent, name, _) = self.parent_at(tid, newdir, &new)?;
        self.fs.link(parent, &name, target)?;
        Ok(0)
    }

    pub(crate) fn sys_symlinkat(&mut self, tid: Pid, target: u64, dirfd: i32, path: u64) -> SysResult {
        let (target, path) = (self.ustr(tid, target)?, self.ustr(tid, path)?);
        let (parent, name, _) = self.parent_at(tid, dirfd, &path)?;
        self.fs.symlink(parent, &name, &target)?;
        Ok(0)
    }

    fn chmod_ino(&mut self, ino: Ino, mode: u32) -> KResult<()> {
        let now = self.fs.now;
        let i = self.fs.get_mut(ino)?;
        i.mode = (i.mode & S_IFMT) | (mode & 0o7777);
        i.ctime = now;
        Ok(())
    }

    pub(crate) fn sys_fchmod(&mut self, tid: Pid, fd: i32, mode: u32) -> SysResult {
        let ino = self.ofd_inode(tid, fd)?;
        self.chmod_ino(ino, mode)?;
        Ok(0)
    }

    pub(crate) fn sys_fchmodat(&mut self, tid: Pid, dirfd: i32, path: u64, mode: u32, flags: u32) -> SysResult {
        let path = self.ustr(tid, path)?;
        let ino = self.resolve_at(tid, dirfd, &path, flags & abi::AT_SYMLINK_NOFOLLOW == 0)?;
        self.chmod_ino(ino, mode)?;
        Ok(0)
    }

    fn chown_ino(&mut self, ino: Ino, uid: u32, gid: u32) -> KResult<()> {
        let now = self.fs.now;
        let i = self.fs.get_mut(ino)?;
        if uid != u32::MAX {
            i.uid = uid;
        }
        if gid != u32::MAX {
            i.gid = gid;
        }
        i.ctime = now;
        Ok(())
    }

    pub(crate) fn sys_fchown(&mut self, tid: Pid, fd: i32, uid: u32, gid: u32) -> SysResult {
        let ino = self.ofd_inode(tid, fd)?;
        self.chown_ino(ino, uid, gid)?;
        Ok(0)
    }

    pub(crate) fn sys_fchownat(&mut self, tid: Pid, dirfd: i32, path: u64, uid: u32, gid: u32, flags: u32) -> SysResult {
        let path = self.ustr(tid, path)?;
        let ino = if path.is_empty() && flags & abi::AT_EMPTY_PATH != 0 {
            self.ofd_inode(tid, dirfd)?
        } else {
            self.resolve_at(tid, dirfd, &path, flags & abi::AT_SYMLINK_NOFOLLOW == 0)?
        };
        self.chown_ino(ino, uid, gid)?;
        Ok(0)
    }

    pub(crate) fn sys_utimensat(&mut self, tid: Pid, dirfd: i32, path: u64, times: u64, flags: u32) -> SysResult {
        let ino = if path == 0 {
            self.ofd_inode(tid, dirfd)?
        } else {
            let path = self.ustr(tid, path)?;
            self.resolve_at(tid, dirfd, &path, flags & abi::AT_SYMLINK_NOFOLLOW == 0)?
        };
        let now = self.fs.now;
        let (atime, mtime) = if times == 0 {
            (Some(now), Some(now))
        } else {
            let b = self.uread(tid, times, 32)?;
            let pick = |raw: &[u8]| {
                let t = Timespec::from_bytes(raw.try_into().unwrap_or(&[0; 16]));
                match t.nsec {
                    UTIME_NOW => Some(now),
                    UTIME_OMIT => None,
                    _ => Some(t),
                }
            };
            (pick(&b[..16]), pick(&b[16..]))
        };
        let i = self.fs.get_mut(ino)?;
        if let Some(t) = atime {
            i.atime = t;
        }
        if let Some(t) = mtime {
            i.mtime = t;
        }
        i.ctime = now;
        Ok(0)
    }

    pub(crate) fn sys_ftruncate(&mut self, tid: Pid, fd: i32, len: u64) -> SysResult {
        let ofd = self.ofd_of(tid, fd)?;
        let f = self.ofds.get(ofd).ok_or(Errno::EBADF)?;
        let FileKind::File(ino) = f.kind else { return Err(Errno::EINVAL.into()) };
        if !f.can_write() || len > i64::MAX as u64 {
            return Err(Errno::EINVAL.into());
        }
        self.fs.truncate(ino, len)?;
        Ok(0)
    }

    pub(crate) fn sys_truncate(&mut self, tid: Pid, path: u64, len: u64) -> SysResult {
        let path = self.ustr(tid, path)?;
        let ino = self.resolve_at(tid, abi::AT_FDCWD, &path, true)?;
        if len > i64::MAX as u64 {
            return Err(Errno::EINVAL.into());
        }
        self.fs.truncate(ino, len)?;
        Ok(0)
    }

    pub(crate) fn sys_fallocate(&mut self, tid: Pid, fd: i32, mode: u64, off: u64, len: u64) -> SysResult {
        let FileKind::File(ino) = self.ofds.get(self.ofd_of(tid, fd)?).ok_or(Errno::EBADF)?.kind else { return Err(Errno::ENODEV.into()) };
        if mode != 0 {
            return Err(self.unsupported("fallocate modes other than 0", 0x3003, Errno::EOPNOTSUPP));
        }
        let end = off.checked_add(len).ok_or(Errno::EFBIG)?;
        if end > self.fs.stat(ino)?.size {
            self.fs.truncate(ino, end)?;
        }
        Ok(0)
    }

    pub(crate) fn sys_statfs(&mut self, tid: Pid, path: Option<u64>, fd: i32, buf: u64) -> SysResult {
        match path {
            Some(p) => {
                let p = self.ustr(tid, p)?;
                self.resolve_at(tid, abi::AT_FDCWD, &p, true)?;
            }
            None => {
                self.ofd_of(tid, fd)?;
            }
        }
        let (total, free) = (self.frames.total_frames() as u64, self.frames.free_frames() as u64);
        // TMPFS_MAGIC
        let p = Packer::default().u64(0x0102_1994).u64(PAGE).u64(total).u64(free).u64(free);
        let p = p.u64(self.fs.inode_count() as u64 + free).u64(free).u64(0).u64(crate::fs::NAME_MAX as u64).u64(PAGE).u64(0);
        self.uwrite(tid, buf, &p.pad_to(120).done())?;
        Ok(0)
    }

    pub(crate) fn sys_umask(&mut self, tid: Pid, mask: u32) -> SysResult {
        let p = self.proc_of_mut(tid)?;
        Ok(core::mem::replace(&mut p.umask, mask & 0o777) as u64)
    }

    pub(crate) fn sys_flock(&mut self, tid: Pid, fd: i32, op: u64) -> SysResult {
        const LOCK_SH: u64 = 1;
        const LOCK_EX: u64 = 2;
        const LOCK_NB: u64 = 4;
        const LOCK_UN: u64 = 8;
        let ofd = self.ofd_of(tid, fd)?;
        let ino = match self.ofds.get(ofd).map(|f| &f.kind) {
            Some(FileKind::File(i) | FileKind::Dir(i)) => *i,
            // locks on other objects (pipes, devices) cannot conflict with
            // anything visible; Linux accepts them too
            Some(_) => return Ok(0),
            None => return Err(Errno::EBADF.into()),
        };
        let entry = self.flocks.entry(ino).or_default();
        entry.0.retain(|&h| h != ofd);
        let granted = match op & !LOCK_NB {
            LOCK_UN => true,
            LOCK_SH if entry.0.is_empty() || !entry.1 => {
                entry.0.push(ofd);
                entry.1 = false;
                true
            }
            LOCK_EX if entry.0.is_empty() => {
                entry.0.push(ofd);
                entry.1 = true;
                true
            }
            LOCK_SH | LOCK_EX => false,
            _ => return Err(Errno::EINVAL.into()),
        };
        if entry.0.is_empty() {
            self.flocks.remove(&ino);
        }
        if granted {
            self.generation += 1;
            Ok(0)
        } else if op & LOCK_NB != 0 {
            Err(Errno::EAGAIN.into())
        } else {
            self.block(None)
        }
    }

    /// `mount(2)`. The tree is one tmpfs with `/proc` and `/dev` built in,
    /// so only requests that describe that state can be answered: `proc` on
    /// `/proc` and `devtmpfs` on `/dev` are already mounted (`EBUSY`, which
    /// init programs treat as success), and a `tmpfs` on an empty directory
    /// is that directory, entered in the mount table until `umount` empties
    /// it again. Everything else is `ENODEV`.
    pub(crate) fn sys_mount(&mut self, tid: Pid, source: u64, target: u64, fstype: u64, flags: u64) -> SysResult {
        let target = self.ustr(tid, target)?;
        let fstype = if fstype == 0 { Vec::new() } else { self.ustr(tid, fstype)? };
        let source = if source == 0 { b"none".to_vec() } else { self.ustr(tid, source)? };
        let ino = self.resolve_at(tid, abi::AT_FDCWD, &target, true)?;
        if !self.fs.get(ino)?.is_dir() {
            return Err(Errno::ENOTDIR.into());
        }
        let builtin = |k: &Self, path: &[u8]| k.fs.resolve(&Ctx::kernel(), crate::fs::ROOT, path, true) == Ok(ino);
        match fstype.as_slice() {
            b"proc" if builtin(self, b"/proc") => Err(Errno::EBUSY.into()),
            b"devtmpfs" if builtin(self, b"/dev") => Err(Errno::EBUSY.into()),
            // an empty directory only (a mount would hide what is in it), and
            // one mount per directory (Linux would stack a second one)
            b"tmpfs" | b"ramfs" if flags & 0x1020 == 0 => {
                if self.fs.readdir(ino)?.len() > 2 || self.mounts.iter().any(|m| m.dir == ino) {
                    Err(Errno::EBUSY.into())
                } else {
                    self.mounts.push(Mount { dir: ino, fstype, source });
                    Ok(0)
                }
            }
            _ => {
                let what = format!("mount of type {:?} (flags {flags:#x})", String::from_utf8_lossy(&fstype));
                let key = fstype.iter().fold(0x4000u64, |h, &b| h.wrapping_mul(31).wrapping_add(b as u64)) & 0xffff_ffff;
                Err(self.unsupported(&what, key, Errno::ENODEV))
            }
        }
    }

    /// `umount2`: take the tmpfs that `mount` put on a directory away again.
    /// What was created there since is the mounted filesystem's contents and
    /// goes with it, which leaves the empty directory it was mounted on.
    pub(crate) fn sys_umount2(&mut self, tid: Pid, target: u64, flags: u64) -> SysResult {
        const MNT_DETACH: u64 = 2;
        let target = self.ustr(tid, target)?;
        let ino = self.resolve_at(tid, abi::AT_FDCWD, &target, true)?;
        if !self.mounts.iter().any(|m| m.dir == ino) {
            // the root, /proc and /dev are always in use; anything else is
            // not a mount point
            let builtin = [&b"/"[..], b"/proc", b"/dev"].iter().any(|p| self.fs.resolve(&Ctx::kernel(), crate::fs::ROOT, p, true) == Ok(ino));
            return Err(if builtin { Errno::EBUSY } else { Errno::EINVAL }.into());
        }
        let below = self.fs.descendants(ino);
        // busy: something in it is open, is a working directory or is a mount point itself
        let held = |i: Ino| self.fs.get(i).is_ok_and(|n| n.opens > 0) || self.procs.values().any(|p| p.state == ProcState::Alive && p.cwd == i);
        let busy = held(ino) || below.iter().any(|&i| held(i) || self.mounts.iter().any(|m| m.dir == i));
        // a lazy unmount detaches a busy filesystem; open files keep their inodes
        if busy && flags & MNT_DETACH == 0 {
            return Err(Errno::EBUSY.into());
        }
        self.mounts.retain(|m| m.dir != ino && !below.contains(&m.dir));
        self.fs.clear_dir(ino)?;
        Ok(0)
    }

    /// Children of the caller matching a `wait4`-style selector.
    pub(crate) fn zombie_status(&self, pid: Pid) -> Option<i32> {
        match self.procs.get(&pid)?.state {
            ProcState::Zombie(s) => Some(s),
            ProcState::Alive => None,
        }
    }
}
