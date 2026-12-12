//! Reading, writing and managing file descriptors.

use alloc::vec;
use alloc::vec::Vec;

use super::IO_MAX;
use crate::abi::{self, Packer};
use crate::block::BlockId;
use crate::errno::{Errno, KResult};
use crate::fs::Dev;
use crate::hal::Hal;
use crate::kernel::{Kernel, SysErr, SysResult};
use crate::pipe::Pipe;
use crate::task::{FileKind, Pid, SigInfo};
use crate::tty::Termios;

impl<H: Hal> Kernel<H> {
    /// Read up to `max` bytes from open file `ofd`, at `offset` or at (and
    /// advancing) the file position.
    pub(crate) fn do_read(&mut self, tid: Pid, ofd: usize, max: usize, offset: Option<u64>) -> Result<Vec<u8>, SysErr> {
        let max = max.min(IO_MAX);
        let f = self.ofds.get(ofd).ok_or(Errno::EBADF)?;
        if !f.can_read() {
            return Err(Errno::EBADF.into());
        }
        let (nonblock, pos) = (f.nonblock(), offset.unwrap_or(f.pos));
        let wait = |k: &Self| if nonblock { Err(Errno::EAGAIN.into()) } else { k.block(None) };
        let data = match &f.kind {
            FileKind::File(ino) => {
                let mut buf = vec![0u8; max];
                let n = self.fs.read(*ino, pos, &mut buf)?;
                buf.truncate(n);
                buf
            }
            FileKind::Snapshot(s) => {
                let start = (pos as usize).min(s.len());
                s[start..(start + max).min(s.len())].to_vec()
            }
            FileKind::Dir(_) => return Err(Errno::EISDIR.into()),
            FileKind::Dev(Dev::Block(n)) => {
                let id = BlockId(*n as usize);
                self.blk_read(tid, id, pos, max)?
            }
            FileKind::Dev(Dev::Null) => Vec::new(),
            FileKind::Dev(Dev::Zero | Dev::Full) => vec![0u8; max],
            FileKind::Dev(Dev::Random) => {
                let mut buf = vec![0u8; max];
                for c in buf.chunks_mut(8) {
                    let r = self.random().to_le_bytes();
                    c.copy_from_slice(&r[..c.len()]);
                }
                buf
            }
            FileKind::Dev(Dev::Console) => match self.tty.read(max) {
                Some(d) => {
                    // the read made room: let input held in the ring through
                    self.feed_tty();
                    d
                }
                None => return wait(self),
            },
            FileKind::PipeR(p) => {
                if offset.is_some() {
                    return Err(Errno::ESPIPE.into());
                }
                let p = *p;
                match self.pipes.get_mut(p).ok_or(Errno::EBADF)?.read(max) {
                    Some(d) => {
                        self.generation += 1;
                        d
                    }
                    None => return wait(self),
                }
            }
            FileKind::EventFd(count, semaphore) => {
                if max < 8 {
                    return Err(Errno::EINVAL.into());
                }
                if *count == 0 {
                    return wait(self);
                }
                let (v, left) = if *semaphore { (1, *count - 1) } else { (*count, 0) };
                if let Some(FileKind::EventFd(c, _)) = self.ofds.get_mut(ofd).map(|f| &mut f.kind) {
                    *c = left;
                }
                self.generation += 1;
                return Ok(v.to_le_bytes().to_vec());
            }
            FileKind::Socket(s) => {
                let s = *s;
                let got = if self.socks.get(s)?.ty == crate::sock::Ty::Stream {
                    self.socks.recv_stream(s, max, false, false)?
                } else {
                    self.socks.recv_dgram(s, max, false)?.map(|d| d.data)
                };
                match got {
                    Some(d) => {
                        self.generation += 1;
                        d
                    }
                    None => return wait(self),
                }
            }
            FileKind::PipeW(_) | FileKind::Path(_) | FileKind::Epoll(_) => return Err(Errno::EBADF.into()),
        };
        if offset.is_none()
            && let Some(f) = self.ofds.get_mut(ofd)
            && matches!(f.kind, FileKind::File(_) | FileKind::Snapshot(_) | FileKind::Dev(Dev::Block(_)))
        {
            f.pos += data.len() as u64;
        }
        Ok(data)
    }

    /// Write `data` to open file `ofd`; returns how much was taken.
    pub(crate) fn do_write(&mut self, tid: Pid, ofd: usize, data: &[u8], offset: Option<u64>) -> Result<usize, SysErr> {
        let f = self.ofds.get(ofd).ok_or(Errno::EBADF)?;
        if !f.can_write() {
            return Err(Errno::EBADF.into());
        }
        let nonblock = f.nonblock();
        match &f.kind {
            FileKind::File(ino) => {
                let ino = *ino;
                let append = f.flags & abi::O_APPEND != 0;
                let pos = match offset {
                    Some(o) => o,
                    None if append => self.fs.stat(ino)?.size,
                    None => f.pos,
                };
                let n = self.fs.write(ino, pos, data)?;
                if offset.is_none()
                    && let Some(f) = self.ofds.get_mut(ofd)
                {
                    f.pos = pos + n as u64;
                }
                Ok(n)
            }
            FileKind::Dev(Dev::Block(n)) => {
                let (id, pos) = (BlockId(*n as usize), offset.unwrap_or(f.pos));
                let n = self.blk_write(tid, id, pos, data)?;
                if offset.is_none()
                    && let Some(f) = self.ofds.get_mut(ofd)
                {
                    f.pos = pos + n as u64;
                }
                Ok(n)
            }
            FileKind::Dev(Dev::Null | Dev::Zero | Dev::Random) => Ok(data.len()),
            FileKind::Dev(Dev::Full) => Err(Errno::ENOSPC.into()),
            FileKind::Dev(Dev::Console) => {
                let out = self.tty.output(data);
                self.hal.console_write(&out);
                Ok(data.len())
            }
            FileKind::PipeW(p) => {
                let p = *p;
                match self.pipes.get_mut(p).ok_or(Errno::EBADF)?.write(data) {
                    Ok(Some(n)) => {
                        self.generation += 1;
                        Ok(n)
                    }
                    Ok(None) if nonblock => Err(Errno::EAGAIN.into()),
                    Ok(None) => self.block(None),
                    Err(e) => {
                        self.send_thread_signal(tid, abi::SIGPIPE, SigInfo::default());
                        Err(e.into())
                    }
                }
            }
            FileKind::EventFd(count, _) => {
                let add = u64::from_le_bytes(data.get(..8).ok_or(Errno::EINVAL)?.try_into().map_err(|_| Errno::EINVAL)?);
                let sum = count.checked_add(add).filter(|&s| s < u64::MAX).ok_or(Errno::EAGAIN)?;
                if let Some(FileKind::EventFd(c, _)) = self.ofds.get_mut(ofd).map(|f| &mut f.kind) {
                    *c = sum;
                }
                self.generation += 1;
                Ok(8)
            }
            FileKind::Socket(s) => {
                let s = *s;
                self.sock_send(tid, ofd, s, data, None, 0)
            }
            FileKind::Snapshot(_) => Err(Errno::EACCES.into()),
            FileKind::Dir(_) | FileKind::PipeR(_) | FileKind::Path(_) | FileKind::Epoll(_) => Err(Errno::EBADF.into()),
        }
    }

    pub(crate) fn sys_read(&mut self, tid: Pid, fd: i32, buf: u64, len: u64, off: Option<u64>) -> SysResult {
        let ofd = self.ofd_of(tid, fd)?;
        // fail on a bad buffer before any data is consumed
        if len > 0 {
            let probe = self.uread(tid, buf, 1)?;
            self.uwrite(tid, buf, &probe)?;
        }
        let data = match self.ofds.get(ofd).map(|f| &f.kind) {
            // through the socket path, so that SO_RCVTIMEO applies
            Some(FileKind::Socket(s)) if off.is_none() => {
                let s = *s;
                self.sock_recv(tid, ofd, s, (len as usize).min(IO_MAX), 0)?.data
            }
            Some(FileKind::Socket(_)) => return Err(Errno::ESPIPE.into()),
            _ => self.do_read(tid, ofd, len as usize, off)?,
        };
        self.uwrite(tid, buf, &data)?;
        Ok(data.len() as u64)
    }

    pub(crate) fn sys_write(&mut self, tid: Pid, fd: i32, buf: u64, len: u64, off: Option<u64>) -> SysResult {
        let ofd = self.ofd_of(tid, fd)?;
        let data = self.uread(tid, buf, (len as usize).min(IO_MAX))?;
        Ok(self.do_write(tid, ofd, &data, off)? as u64)
    }

    pub(crate) fn iovecs(&mut self, tid: Pid, iov: u64, cnt: u64) -> KResult<Vec<(u64, usize)>> {
        if cnt > 1024 {
            return Err(Errno::EINVAL);
        }
        let raw = self.uread(tid, iov, cnt as usize * 16)?;
        Ok(raw
            .chunks_exact(16)
            .map(|c| {
                let mut u = abi::Unpacker(c);
                (u.u64(), u.u64() as usize)
            })
            .collect())
    }

    pub(crate) fn sys_readv(&mut self, tid: Pid, fd: i32, iov: u64, cnt: u64, off: Option<u64>) -> SysResult {
        let ofd = self.ofd_of(tid, fd)?;
        let vecs = self.iovecs(tid, iov, cnt)?;
        let total: usize = vecs.iter().map(|v| v.1).fold(0, usize::saturating_add);
        let data = self.do_read(tid, ofd, total, off)?;
        let mut done = 0;
        for (ptr, len) in vecs {
            let n = len.min(data.len() - done);
            self.uwrite(tid, ptr, &data[done..done + n])?;
            done += n;
        }
        Ok(done as u64)
    }

    pub(crate) fn sys_writev(&mut self, tid: Pid, fd: i32, iov: u64, cnt: u64, off: Option<u64>) -> SysResult {
        let ofd = self.ofd_of(tid, fd)?;
        let mut data = Vec::new();
        for (ptr, len) in self.iovecs(tid, iov, cnt)? {
            let n = len.min(IO_MAX - data.len());
            data.extend(self.uread(tid, ptr, n)?);
            if data.len() >= IO_MAX {
                break;
            }
        }
        Ok(self.do_write(tid, ofd, &data, off)? as u64)
    }

    pub(crate) fn sys_lseek(&mut self, tid: Pid, fd: i32, off: i64, whence: u64) -> SysResult {
        let ofd = self.ofd_of(tid, fd)?;
        let f = self.ofds.get(ofd).ok_or(Errno::EBADF)?;
        let size = match &f.kind {
            FileKind::File(ino) => self.fs.stat(*ino)?.size as i64,
            FileKind::Snapshot(s) => s.len() as i64,
            FileKind::Dir(_) => 0,
            FileKind::Dev(Dev::Block(n)) => {
                let id = BlockId(*n as usize);
                self.blk_geometry(id)?.bytes().unwrap_or(u64::MAX).min(i64::MAX as u64) as i64
            }
            FileKind::Dev(Dev::Null | Dev::Zero | Dev::Full | Dev::Random) => return Ok(0),
            _ => return Err(Errno::ESPIPE.into()),
        };
        let new = match whence {
            0 => Some(off),
            1 => (f.pos as i64).checked_add(off),
            2 => size.checked_add(off),
            // SEEK_DATA / SEEK_HOLE: files have no holes
            3 if off < size => Some(off),
            4 if off < size => Some(size),
            3 | 4 => return Err(Errno::ENXIO.into()),
            _ => None,
        };
        let new = new.filter(|&n| n >= 0).ok_or(Errno::EINVAL)?;
        if let Some(f) = self.ofds.get_mut(ofd) {
            f.pos = new as u64;
        }
        Ok(new as u64)
    }

    /// `fsync` and `fdatasync`.
    pub(crate) fn sys_fsync(&mut self, tid: Pid, fd: i32) -> SysResult {
        let ofd = self.ofd_of(tid, fd)?;
        match self.ofds.get(ofd).map(|f| &f.kind) {
            Some(FileKind::Dev(Dev::Block(n))) => {
                let id = BlockId(*n as usize);
                self.blk_flush(tid, id)
            }
            _ => Ok(0),
        }
    }

    pub(crate) fn sys_close(&mut self, tid: Pid, fd: i32) -> SysResult {
        let files = self.proc_of(tid)?.files;
        let (ofd, _) = self.fdtables.get_mut(files).and_then(|t| t.fds.remove(&fd)).ok_or(Errno::EBADF)?;
        self.release_ofd(ofd);
        Ok(0)
    }

    /// `close_range(first, last, flags)`: close, or with `CLOSE_RANGE_CLOEXEC`
    /// mark close-on-exec, every open descriptor in the range.
    pub(crate) fn sys_close_range(&mut self, tid: Pid, first: u64, last: u64, flags: u64) -> SysResult {
        const CLOSE_RANGE_CLOEXEC: u64 = 4;
        // CLOSE_RANGE_UNSHARE (2) would need a private descriptor table first
        if first > last || flags & !CLOSE_RANGE_CLOEXEC != 0 {
            return Err(Errno::EINVAL.into());
        }
        let files = self.proc_of(tid)?.files;
        let table = self.fdtables.get_mut(files).ok_or(Errno::EBADF)?;
        let in_range = |fd: &i32| (*fd as u64) >= first && (*fd as u64) <= last;
        if flags & CLOSE_RANGE_CLOEXEC != 0 {
            for (_, e) in table.fds.iter_mut().filter(|(fd, _)| in_range(fd)) {
                e.1 = true;
            }
            return Ok(0);
        }
        let fds: Vec<i32> = table.fds.keys().copied().filter(in_range).collect();
        let closed: Vec<usize> = fds.iter().filter_map(|fd| table.fds.remove(fd)).map(|e| e.0).collect();
        for ofd in closed {
            self.release_ofd(ofd);
        }
        Ok(0)
    }

    /// `dup` (no target), `dup2` (`same_ok`) and `dup3`.
    pub(crate) fn sys_dup(&mut self, tid: Pid, fd: i32, target: Option<(i32, bool)>, cloexec: bool) -> SysResult {
        let ofd = self.ofd_of(tid, fd)?;
        let Some((new, same_ok)) = target else {
            self.ofds.retain(ofd);
            return match self.install_fd(tid, ofd, false, 0) {
                Ok(n) => Ok(n as u64),
                Err(e) => {
                    self.release_ofd(ofd);
                    Err(e.into())
                }
            };
        };
        if new == fd {
            return if same_ok { Ok(new as u64) } else { Err(Errno::EINVAL.into()) };
        }
        if !(0..1024).contains(&new) {
            return Err(Errno::EBADF.into());
        }
        let files = self.proc_of(tid)?.files;
        self.ofds.retain(ofd);
        let old = self.fdtables.get_mut(files).ok_or(Errno::EBADF)?.fds.insert(new, (ofd, cloexec));
        if let Some((old, _)) = old {
            self.release_ofd(old);
        }
        Ok(new as u64)
    }

    pub(crate) fn sys_fcntl(&mut self, tid: Pid, fd: i32, cmd: u64, arg: u64) -> SysResult {
        let ofd = self.ofd_of(tid, fd)?;
        let files = self.proc_of(tid)?.files;
        match cmd {
            abi::F_DUPFD | abi::F_DUPFD_CLOEXEC => {
                self.ofds.retain(ofd);
                match self.install_fd(tid, ofd, cmd == abi::F_DUPFD_CLOEXEC, arg as i32) {
                    Ok(n) => Ok(n as u64),
                    Err(e) => {
                        self.release_ofd(ofd);
                        Err(e.into())
                    }
                }
            }
            abi::F_GETFD => Ok(self.fdtables.get(files).and_then(|t| t.fds.get(&fd)).is_some_and(|e| e.1) as u64),
            abi::F_SETFD => {
                if let Some(e) = self.fdtables.get_mut(files).and_then(|t| t.fds.get_mut(&fd)) {
                    e.1 = arg & abi::FD_CLOEXEC != 0;
                }
                Ok(0)
            }
            abi::F_GETFL => Ok((self.ofds.get(ofd).ok_or(Errno::EBADF)?.flags | abi::o_largefile(self.arch)) as u64),
            abi::F_SETFL => {
                let settable = abi::O_APPEND | abi::O_NONBLOCK;
                let f = self.ofds.get_mut(ofd).ok_or(Errno::EBADF)?;
                f.flags = (f.flags & !settable) | (arg as u32 & settable);
                Ok(0)
            }
            // F_SETPIPE_SZ and F_GETPIPE_SZ. The capacity is fixed: Linux
            // rounds a request up and answers with the real capacity, which
            // here is always the same. Not a pipe: EBADF, as on Linux.
            1031 | 1032 => {
                if !matches!(self.ofds.get(ofd).map(|f| &f.kind), Some(FileKind::PipeR(_) | FileKind::PipeW(_))) {
                    return Err(Errno::EBADF.into());
                }
                if cmd == 1031 && arg as usize > crate::pipe::PIPE_CAP {
                    return Err(Errno::ENOMEM.into());
                }
                Ok(crate::pipe::PIPE_CAP as u64)
            }
            _ => Err(self.unsupported("fcntl command", 0x1000 + cmd, Errno::EINVAL)),
        }
    }

    pub(crate) fn sys_pipe2(&mut self, tid: Pid, out: u64, flags: u32) -> SysResult {
        if flags & !(abi::O_CLOEXEC | abi::O_NONBLOCK) != 0 {
            return Err(Errno::EINVAL.into());
        }
        let pipe = self.pipes.insert(Pipe::default());
        let st = flags & abi::O_NONBLOCK;
        let r = self.new_ofd(FileKind::PipeR(pipe), st, b"pipe:".to_vec());
        let w = self.new_ofd(FileKind::PipeW(pipe), st | abi::O_WRONLY, b"pipe:".to_vec());
        let cloexec = flags & abi::O_CLOEXEC != 0;
        let fds = self.install_fd(tid, r, cloexec, 0).and_then(|rfd| self.install_fd(tid, w, cloexec, 0).map(|wfd| (rfd, wfd)));
        let written = fds.and_then(|(rfd, wfd)| {
            let bytes = Packer::default().u32(rfd as u32).u32(wfd as u32).done();
            self.uwrite(tid, out, &bytes).map(|_| (rfd, wfd))
        });
        if let Err(e) = written {
            let files = self.proc_of(tid)?.files;
            if let Some(t) = self.fdtables.get_mut(files) {
                t.fds.retain(|_, v| v.0 != r && v.0 != w);
            }
            self.release_ofd(r);
            self.release_ofd(w);
            return Err(e.into());
        }
        Ok(0)
    }

    pub(crate) fn sys_eventfd(&mut self, tid: Pid, init: u64, flags: u32) -> SysResult {
        if flags & !(1 | abi::O_CLOEXEC | abi::O_NONBLOCK) != 0 {
            return Err(Errno::EINVAL.into());
        }
        let ofd =
            self.new_ofd(FileKind::EventFd(init & 0xffff_ffff, flags & 1 != 0), abi::O_RDWR | (flags & abi::O_NONBLOCK), b"anon_inode:[eventfd]".to_vec());
        match self.install_fd(tid, ofd, flags & abi::O_CLOEXEC != 0, 0) {
            Ok(fd) => Ok(fd as u64),
            Err(e) => {
                self.release_ofd(ofd);
                Err(e.into())
            }
        }
    }

    pub(crate) fn sys_ioctl(&mut self, tid: Pid, fd: i32, req: u64, arg: u64) -> SysResult {
        // the request is 32 bits, as on Linux: a C library that declares it
        // `int` passes one with the top bit set sign-extended
        let req = req & 0xffff_ffff;
        let ofd = self.ofd_of(tid, fd)?;
        let files = self.proc_of(tid)?.files;
        match req {
            abi::FIONBIO => {
                let on = self.uread_u32(tid, arg)? != 0;
                let f = self.ofds.get_mut(ofd).ok_or(Errno::EBADF)?;
                f.flags = (f.flags & !abi::O_NONBLOCK) | if on { abi::O_NONBLOCK } else { 0 };
                return Ok(0);
            }
            abi::FIOCLEX | abi::FIONCLEX => {
                if let Some(e) = self.fdtables.get_mut(files).and_then(|t| t.fds.get_mut(&fd)) {
                    e.1 = req == abi::FIOCLEX;
                }
                return Ok(0);
            }
            _ => {}
        }
        let kind = &self.ofds.get(ofd).ok_or(Errno::EBADF)?.kind;
        if let FileKind::Socket(s) = kind {
            let s = *s;
            return self.sock_ioctl(tid, s, req, arg);
        }
        if let (abi::FIONREAD, FileKind::PipeR(p)) = (req, kind) {
            let n = self.pipes.get(*p).map_or(0, |p| p.len()) as u32;
            self.uwrite(tid, arg, &n.to_le_bytes())?;
            return Ok(0);
        }
        if let FileKind::Dev(Dev::Block(n)) = kind {
            let id = BlockId(*n as usize);
            return self.blk_ioctl(tid, id, req, arg);
        }
        if !matches!(kind, FileKind::Dev(Dev::Console)) {
            return Err(Errno::ENOTTY.into());
        }
        match req {
            abi::TCGETS => self.uwrite(tid, arg, &self.tty.termios.to_bytes())?,
            abi::TCSETS | abi::TCSETSW | abi::TCSETSF => {
                let b = self.uread(tid, arg, 36)?;
                let flush = req == abi::TCSETSF;
                if flush {
                    // unread input goes, the part still in the ring included
                    self.console_rx.clear();
                }
                self.tty.set_termios(Termios::from_bytes(&b), flush);
                self.generation += 1;
            }
            abi::TIOCGWINSZ => {
                let (rows, cols) = self.tty.winsize;
                self.uwrite(tid, arg, &Packer::default().u16(rows).u16(cols).u16(0).u16(0).done())?;
            }
            abi::TIOCSWINSZ => {
                let b = self.uread(tid, arg, 8)?;
                let mut u = abi::Unpacker(&b);
                self.tty.winsize = (u.u16(), u.u16());
            }
            // nobody's controlling terminal yet: what Linux answers a caller
            // whose controlling terminal this is not
            abi::TIOCGPGRP if self.tty.pgrp == 0 => return Err(Errno::ENOTTY.into()),
            abi::TIOCGPGRP => self.uwrite(tid, arg, &self.tty.pgrp.to_le_bytes())?,
            abi::TIOCSPGRP => self.tty.pgrp = self.uread_u32(tid, arg)? as i32,
            // A session leader takes the terminal: its group becomes the
            // foreground group. Sessions are not tracked beyond that; the
            // one terminal serves whoever claimed it last.
            abi::TIOCSCTTY => {
                let p = self.proc_of(tid)?;
                if p.sid != p.pid {
                    return Err(Errno::EPERM.into());
                }
                self.tty.pgrp = p.pgid;
            }
            abi::FIONREAD => self.uwrite(tid, arg, &(self.tty.pending() as u32).to_le_bytes())?,
            _ => return Err(self.unsupported("tty ioctl", 0x2000 + req, Errno::ENOTTY)),
        }
        Ok(0)
    }

    /// Move up to `len` bytes from `src` to `dst` inside the kernel; the
    /// engine behind `sendfile`, `splice` and `copy_file_range`.
    fn transfer(&mut self, tid: Pid, src: usize, src_off: Option<u64>, dst: usize, dst_off: Option<u64>, len: u64) -> Result<usize, SysErr> {
        let len = (len as usize).min(crate::pipe::PIPE_BUF * 8);
        // A block device transfer parks the thread and the call runs again
        // from the top: it can be one side of a read or a write, not both
        // sides of a copy.
        let is_block = |k: &Self, ofd: usize| matches!(k.ofds.get(ofd).map(|f| &f.kind), Some(FileKind::Dev(Dev::Block(_))));
        if is_block(self, src) || is_block(self, dst) {
            return Err(Errno::EINVAL.into());
        }
        // A pipe destination must have room for what is taken from the
        // source, or bytes would be lost: wait for room first.
        if let Some(FileKind::PipeW(p)) = self.ofds.get(dst).map(|f| &f.kind) {
            let pipe = self.pipes.get(*p).ok_or(Errno::EBADF)?;
            if pipe.readers > 0 && crate::pipe::PIPE_CAP - pipe.len() < len {
                return if self.ofds.get(dst).is_some_and(|f| f.nonblock()) { Err(Errno::EAGAIN.into()) } else { self.block(None) };
            }
        }
        let data = self.do_read(tid, src, len, src_off)?;
        let mut done = 0;
        while done < data.len() {
            match self.do_write(tid, dst, &data[done..], dst_off.map(|o| o + done as u64)) {
                Ok(n) => done += n,
                Err(e) if done == 0 => return Err(e),
                Err(_) => break,
            }
        }
        Ok(done)
    }

    fn user_offset(&mut self, tid: Pid, ptr: u64) -> KResult<Option<u64>> {
        if ptr == 0 { Ok(None) } else { self.uread_u64(tid, ptr).map(Some) }
    }

    fn store_offset(&mut self, tid: Pid, ptr: u64, off: Option<u64>, n: usize) -> KResult<()> {
        match off {
            Some(o) => self.uwrite(tid, ptr, &(o + n as u64).to_le_bytes()),
            None => Ok(()),
        }
    }

    pub(crate) fn sys_sendfile(&mut self, tid: Pid, out_fd: i32, in_fd: i32, off_ptr: u64, len: u64) -> SysResult {
        let (dst, src) = (self.ofd_of(tid, out_fd)?, self.ofd_of(tid, in_fd)?);
        if !matches!(self.ofds.get(src).map(|f| &f.kind), Some(FileKind::File(_) | FileKind::Snapshot(_))) {
            return Err(Errno::EINVAL.into());
        }
        let off = self.user_offset(tid, off_ptr)?;
        let n = self.transfer(tid, src, off, dst, None, len)?;
        self.store_offset(tid, off_ptr, off, n)?;
        Ok(n as u64)
    }

    /// `copy_file_range`: each end is `(fd, pointer to an offset or 0)`.
    pub(crate) fn sys_copy_file_range(&mut self, tid: Pid, (in_fd, in_off): (i32, u64), (out_fd, out_off): (i32, u64), len: u64, flags: u64) -> SysResult {
        let (src, dst) = (self.ofd_of(tid, in_fd)?, self.ofd_of(tid, out_fd)?);
        let is_file = |k: &Self, o: usize| matches!(k.ofds.get(o).map(|f| &f.kind), Some(FileKind::File(_)));
        if flags != 0 || !is_file(self, src) || !is_file(self, dst) {
            return Err(Errno::EINVAL.into());
        }
        let (soff, doff) = (self.user_offset(tid, in_off)?, self.user_offset(tid, out_off)?);
        let n = self.transfer(tid, src, soff, dst, doff, len)?;
        self.store_offset(tid, in_off, soff, n)?;
        self.store_offset(tid, out_off, doff, n)?;
        Ok(n as u64)
    }

    pub(crate) fn sys_splice(&mut self, tid: Pid, in_fd: i32, in_off: u64, out_fd: i32, out_off: u64, len: u64) -> SysResult {
        let (src, dst) = (self.ofd_of(tid, in_fd)?, self.ofd_of(tid, out_fd)?);
        let is_pipe = |k: &Self, o: usize| matches!(k.ofds.get(o).map(|f| &f.kind), Some(FileKind::PipeR(_) | FileKind::PipeW(_)));
        if !is_pipe(self, src) && !is_pipe(self, dst) {
            return Err(Errno::EINVAL.into());
        }
        let (soff, doff) = (self.user_offset(tid, in_off)?, self.user_offset(tid, out_off)?);
        let n = self.transfer(tid, src, soff, dst, doff, len)?;
        self.store_offset(tid, in_off, soff, n)?;
        self.store_offset(tid, out_off, doff, n)?;
        Ok(n as u64)
    }
}
