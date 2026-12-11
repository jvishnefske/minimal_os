//! Readiness: `poll`, `select` and `epoll`.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::abi::{self, POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, Packer, Timespec, Unpacker};
use crate::arch::Arch;
use crate::errno::{Errno, KResult};
use crate::fs::Dev;
use crate::hal::Hal;
use crate::kernel::{Kernel, SysResult};
use crate::task::{EpollEntry, FileKind, Pid, UNBLOCKABLE};

impl<H: Hal> Kernel<H> {
    /// The `POLL*` events currently true for an open file.
    pub(crate) fn poll_ofd(&self, ofd: usize) -> u16 {
        let Some(f) = self.ofds.get(ofd) else { return POLLNVAL };
        match &f.kind {
            FileKind::Dev(Dev::Console) => POLLOUT | if self.tty.readable() { POLLIN } else { 0 },
            FileKind::PipeR(p) => match self.pipes.get(*p) {
                Some(p) => (if !p.is_empty() { POLLIN } else { 0 }) | (if p.writers == 0 { POLLHUP } else { 0 }),
                None => POLLERR,
            },
            FileKind::PipeW(p) => match self.pipes.get(*p) {
                Some(p) if p.readers == 0 => POLLOUT | POLLERR,
                Some(p) => {
                    if p.writable() {
                        POLLOUT
                    } else {
                        0
                    }
                }
                None => POLLERR,
            },
            FileKind::EventFd(count, _) => POLLOUT | if *count > 0 { POLLIN } else { 0 },
            FileKind::Epoll(set) => {
                if set.values().any(|e| self.poll_ofd(e.ofd) as u32 & (e.events | (POLLERR | POLLHUP) as u32) != 0) {
                    POLLIN
                } else {
                    0
                }
            }
            FileKind::Socket(s) => self.socks.poll(*s),
            // regular files, directories and the other devices never block
            _ => POLLIN | POLLOUT,
        }
    }

    /// Swap in the temporary signal mask of `ppoll`/`pselect6`/`epoll_pwait`
    /// (once per call; it is restored when the call returns).
    fn swap_sigmask(&mut self, tid: Pid, mask_ptr: u64) -> KResult<()> {
        if mask_ptr == 0 || self.threads.get(&tid).is_none_or(|t| t.retrying) {
            return Ok(());
        }
        let mask = self.uread_u64(tid, mask_ptr)? & !UNBLOCKABLE;
        if let Some(t) = self.threads.get_mut(&tid) {
            t.saved_mask = Some(t.sigmask);
            t.sigmask = mask;
        }
        Ok(())
    }

    /// A relative timeout argument: a `timespec`, or (legacy calls)
    /// milliseconds / a `timeval`.
    fn timeout_arg(&mut self, tid: Pid, ptr: u64, timeval: bool) -> KResult<Option<u64>> {
        if ptr == 0 {
            return Ok(None);
        }
        let b = self.uread(tid, ptr, 16)?;
        let mut t = Timespec::from_bytes(b.as_slice().try_into().unwrap_or(&[0; 16]));
        if timeval {
            t.nsec = t.nsec.saturating_mul(1000);
        }
        t.to_ns().map(Some).ok_or(Errno::EINVAL)
    }

    pub(crate) fn sys_ppoll(&mut self, tid: Pid, fds: u64, nfds: u64, timeout: u64, sigmask: u64, legacy_ms: bool) -> SysResult {
        if nfds > 4096 {
            return Err(Errno::EINVAL.into());
        }
        let timeout_ns = if legacy_ms {
            // poll(2): milliseconds, negative for no timeout
            let ms = timeout as i32;
            (ms >= 0).then_some(ms as u64 * 1_000_000)
        } else {
            self.timeout_arg(tid, timeout, false)?
        };
        self.swap_sigmask(tid, sigmask)?;
        let deadline = self.deadline(tid, timeout_ns);
        let raw = self.uread(tid, fds, nfds as usize * 8)?;
        let mut out = Vec::with_capacity(raw.len());
        let mut ready = 0u64;
        for c in raw.chunks_exact(8) {
            let mut u = Unpacker(c);
            let (fd, events) = (u.u32() as i32, u.u16());
            let revents = if fd < 0 {
                0
            } else {
                match self.ofd_of(tid, fd) {
                    Ok(ofd) => self.poll_ofd(ofd) & (events | POLLERR | POLLHUP | POLLNVAL),
                    Err(_) => POLLNVAL,
                }
            };
            ready += (revents != 0) as u64;
            out = Packer(out).u32(fd as u32).u16(events).u16(revents).done();
        }
        if ready == 0 && !self.expired(deadline) && timeout_ns != Some(0) {
            return self.block(deadline);
        }
        self.uwrite(tid, fds, &out)?;
        Ok(ready)
    }

    pub(crate) fn sys_pselect6(&mut self, tid: Pid, nfds: u64, sets: [u64; 3], timeout: u64, sig: u64, timeval: bool) -> SysResult {
        if nfds > 1024 {
            return Err(Errno::EINVAL.into());
        }
        let timeout_ns = self.timeout_arg(tid, timeout, timeval)?;
        if sig != 0 {
            // { const sigset_t *ss; size_t ss_len; }
            let mask_ptr = self.uread_u64(tid, sig)?;
            self.swap_sigmask(tid, mask_ptr)?;
        }
        let deadline = self.deadline(tid, timeout_ns);
        let bytes = (nfds as usize).div_ceil(64) * 8;
        let want = [POLLIN | POLLHUP | POLLERR, POLLOUT | POLLERR, abi::POLLPRI];
        let mut results: [Vec<u8>; 3] = Default::default();
        let mut ready = 0u64;
        for (i, &ptr) in sets.iter().enumerate() {
            if ptr == 0 {
                continue;
            }
            let input = self.uread(tid, ptr, bytes)?;
            let mut out = alloc::vec![0u8; bytes];
            for fd in 0..nfds as usize {
                if input[fd / 8] & (1 << (fd % 8)) == 0 {
                    continue;
                }
                let ofd = self.ofd_of(tid, fd as i32)?;
                if self.poll_ofd(ofd) & want[i] != 0 {
                    out[fd / 8] |= 1 << (fd % 8);
                    ready += 1;
                }
            }
            results[i] = out;
        }
        if ready == 0 && !self.expired(deadline) && timeout_ns != Some(0) {
            return self.block(deadline);
        }
        for (i, &ptr) in sets.iter().enumerate() {
            if ptr != 0 {
                self.uwrite(tid, ptr, &results[i])?;
            }
        }
        Ok(ready)
    }

    pub(crate) fn sys_epoll_create(&mut self, tid: Pid, flags: u32) -> SysResult {
        if flags & !abi::O_CLOEXEC != 0 {
            return Err(Errno::EINVAL.into());
        }
        let ofd = self.new_ofd(FileKind::Epoll(BTreeMap::new()), abi::O_RDWR, b"anon_inode:[eventpoll]".to_vec());
        match self.install_fd(tid, ofd, flags & abi::O_CLOEXEC != 0, 0) {
            Ok(fd) => Ok(fd as u64),
            Err(e) => {
                self.release_ofd(ofd);
                Err(e.into())
            }
        }
    }

    /// `struct epoll_event` is packed on x86_64 (12 bytes) and naturally
    /// aligned on aarch64 (16 bytes).
    fn epoll_event_size(&self) -> usize {
        if self.arch == Arch::X86_64 { 12 } else { 16 }
    }

    pub(crate) fn sys_epoll_ctl(&mut self, tid: Pid, epfd: i32, op: u64, fd: i32, event: u64) -> SysResult {
        let ep = self.ofd_of(tid, epfd)?;
        let target = self.ofd_of(tid, fd)?;
        if ep == target {
            return Err(Errno::EINVAL.into());
        }
        let (events, data) = if op == abi::EPOLL_CTL_DEL {
            (0, 0)
        } else {
            let size = self.epoll_event_size();
            let b = self.uread(tid, event, size)?;
            let mut u = Unpacker(&b);
            let events = u.u32();
            if size == 16 {
                u.u32();
            }
            (events, u.u64())
        };
        let Some(FileKind::Epoll(set)) = self.ofds.get_mut(ep).map(|f| &mut f.kind) else { return Err(Errno::EINVAL.into()) };
        let entry = EpollEntry { ofd: target, events, data, seen_gen: 0, seen: 0 };
        match op {
            abi::EPOLL_CTL_ADD if set.contains_key(&fd) => return Err(Errno::EEXIST.into()),
            abi::EPOLL_CTL_ADD => {
                set.insert(fd, entry);
            }
            abi::EPOLL_CTL_MOD => *set.get_mut(&fd).ok_or(Errno::ENOENT)? = entry,
            abi::EPOLL_CTL_DEL => {
                set.remove(&fd).ok_or(Errno::ENOENT)?;
            }
            _ => return Err(Errno::EINVAL.into()),
        }
        self.generation += 1;
        Ok(0)
    }

    pub(crate) fn sys_epoll_wait(&mut self, tid: Pid, epfd: i32, events: u64, max: u64, timeout_ms: i32, sigmask: u64) -> SysResult {
        if max == 0 || max > 4096 {
            return Err(Errno::EINVAL.into());
        }
        let ep = self.ofd_of(tid, epfd)?;
        self.swap_sigmask(tid, sigmask)?;
        let timeout_ns = (timeout_ms >= 0).then(|| timeout_ms as u64 * 1_000_000);
        let deadline = self.deadline(tid, timeout_ns);
        let Some(FileKind::Epoll(set)) = self.ofds.get(ep).map(|f| &f.kind) else { return Err(Errno::EINVAL.into()) };
        let generation = self.generation;
        let always = (POLLERR | POLLHUP) as u32;
        let mut fired: Vec<(i32, u32, u64)> = Vec::new();
        for (&fd, e) in set {
            let now = self.poll_ofd(e.ofd) as u32 & ((e.events & 0xffff) | always);
            // Edge-triggered: report again only after something happened
            // anywhere in the system since the last report. That can be
            // spurious, which edge-triggered users must tolerate, but it
            // never misses an edge.
            let edge_quiet = e.events & abi::EPOLLET != 0 && e.seen_gen == generation && now & !e.seen == 0;
            if now != 0 && !edge_quiet && fired.len() < max as usize {
                fired.push((fd, now, e.data));
            }
        }
        if fired.is_empty() && !self.expired(deadline) && timeout_ns != Some(0) {
            return self.block(deadline);
        }
        let size = self.epoll_event_size();
        let mut out = Vec::new();
        for (_, ev, data) in &fired {
            let p = Packer(out).u32(*ev);
            out = if size == 16 { p.u32(0) } else { p }.u64(*data).done();
        }
        self.uwrite(tid, events, &out)?;
        if let Some(FileKind::Epoll(set)) = self.ofds.get_mut(ep).map(|f| &mut f.kind) {
            for (fd, ev, _) in &fired {
                if let Some(e) = set.get_mut(fd) {
                    e.seen_gen = generation;
                    e.seen = *ev;
                    if e.events & abi::EPOLLONESHOT != 0 {
                        e.events &= abi::EPOLLET | abi::EPOLLONESHOT;
                    }
                }
            }
        }
        Ok(fired.len() as u64)
    }
}
