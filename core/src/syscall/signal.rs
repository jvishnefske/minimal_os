//! Signal calls.

use crate::abi::{self, Packer, Timespec, Unpacker};
use crate::errno::Errno;
use crate::hal::Hal;
use crate::kernel::{Kernel, SysResult};
use crate::task::{Pid, ProcState, SigAction, SigInfo, UNBLOCKABLE, sigbit};

impl<H: Hal> Kernel<H> {
    pub(crate) fn sys_kill(&mut self, tid: Pid, pid: i32, sig: i32) -> SysResult {
        if !(0..=abi::NSIG).contains(&sig) {
            return Err(Errno::EINVAL.into());
        }
        let me = self.proc_of(tid)?;
        let (my_pid, my_pgid) = (me.pid, me.pgid);
        let targets: alloc::vec::Vec<Pid> = self
            .procs
            .values()
            .filter(|p| p.state == ProcState::Alive)
            .filter(|p| match pid {
                0 => p.pgid == my_pgid,
                -1 => p.pid != 1 && p.pid != my_pid,
                n if n > 0 => p.pid == n,
                n => p.pgid == -n,
            })
            .map(|p| p.pid)
            .collect();
        if targets.is_empty() {
            return Err(Errno::ESRCH.into());
        }
        if sig != 0 {
            for t in targets {
                self.send_signal(t, sig, SigInfo { code: 0, value: my_pid as u64, status: 0, forced: false });
            }
        }
        Ok(0)
    }

    pub(crate) fn sys_tgkill(&mut self, tgid: i32, target: i32, sig: i32) -> SysResult {
        if !(0..=abi::NSIG).contains(&sig) {
            return Err(Errno::EINVAL.into());
        }
        let t = self.threads.get(&target).ok_or(Errno::ESRCH)?;
        if tgid > 0 && t.pid != tgid {
            return Err(Errno::ESRCH.into());
        }
        if sig != 0 {
            let pid = t.pid;
            self.send_thread_signal(target, sig, SigInfo { code: -6, value: pid as u64, status: 0, forced: false });
        }
        Ok(0)
    }

    pub(crate) fn sys_sigaction(&mut self, tid: Pid, sig: i32, new: u64, old: u64, size: u64) -> SysResult {
        if size != 8 || !(1..=abi::NSIG).contains(&sig) {
            return Err(Errno::EINVAL.into());
        }
        let cur = self.proc_of(tid)?.actions[sig as usize - 1];
        if new != 0 {
            if sig == abi::SIGKILL || sig == abi::SIGSTOP {
                return Err(Errno::EINVAL.into());
            }
            let b = self.uread(tid, new, 32)?;
            let mut u = Unpacker(&b);
            let act = SigAction { handler: u.u64(), flags: u.u64(), restorer: u.u64(), mask: u.u64() & !UNBLOCKABLE };
            self.proc_of_mut(tid)?.actions[sig as usize - 1] = act;
        }
        if old != 0 {
            let b = Packer::default().u64(cur.handler).u64(cur.flags).u64(cur.restorer).u64(cur.mask).done();
            self.uwrite(tid, old, &b)?;
        }
        Ok(0)
    }

    pub(crate) fn sys_sigprocmask(&mut self, tid: Pid, how: u64, new: u64, old: u64) -> SysResult {
        let cur = self.threads.get(&tid).ok_or(Errno::ESRCH)?.sigmask;
        if new != 0 {
            let set = self.uread_u64(tid, new)?;
            let mask = match how {
                0 => cur | set,  // SIG_BLOCK
                1 => cur & !set, // SIG_UNBLOCK
                2 => set,        // SIG_SETMASK
                _ => return Err(Errno::EINVAL.into()),
            };
            if let Some(t) = self.threads.get_mut(&tid) {
                t.sigmask = mask & !UNBLOCKABLE;
            }
        }
        if old != 0 {
            self.uwrite(tid, old, &cur.to_le_bytes())?;
        }
        Ok(0)
    }

    pub(crate) fn sys_sigpending(&mut self, tid: Pid, out: u64) -> SysResult {
        let t = self.threads.get(&tid).ok_or(Errno::ESRCH)?;
        let pending = (t.pending | self.proc_of(tid)?.pending) & t.sigmask;
        self.uwrite(tid, out, &pending.to_le_bytes())?;
        Ok(0)
    }

    pub(crate) fn sys_sigtimedwait(&mut self, tid: Pid, set: u64, info: u64, timeout: u64) -> SysResult {
        let set = self.uread_u64(tid, set)?;
        let timeout_ns = if timeout == 0 {
            None
        } else {
            let b = self.uread(tid, timeout, 16)?;
            Some(Timespec::from_bytes(b.as_slice().try_into().unwrap_or(&[0; 16])).to_ns().ok_or(Errno::EINVAL)?)
        };
        let deadline = self.deadline(tid, timeout_ns);
        let t = self.threads.get_mut(&tid).ok_or(Errno::ESRCH)?;
        let pid = t.pid;
        let mut found = None;
        let own = t.pending & set;
        if own != 0 {
            let sig = own.trailing_zeros() as i32 + 1;
            t.pending &= !sigbit(sig);
            found = Some((sig, t.info.remove(&sig).unwrap_or_default()));
        } else if let Some(p) = self.procs.get_mut(&pid) {
            let shared = p.pending & set;
            if shared != 0 {
                let sig = shared.trailing_zeros() as i32 + 1;
                p.pending &= !sigbit(sig);
                found = Some((sig, p.info.remove(&sig).unwrap_or_default()));
            }
        }
        match found {
            Some((sig, i)) => {
                if info != 0 {
                    let b = Packer::default().u32(sig as u32).u32(0).u32(i.code as u32).u32(0).u64(i.value).u32(i.status as u32).pad_to(128).done();
                    self.uwrite(tid, info, &b)?;
                }
                Ok(sig as u64)
            }
            None if timeout_ns == Some(0) || self.expired(deadline) => Err(Errno::EAGAIN.into()),
            None => self.block(deadline),
        }
    }

    pub(crate) fn sys_sigsuspend(&mut self, tid: Pid, mask: u64) -> SysResult {
        let mask = self.uread_u64(tid, mask)? & !UNBLOCKABLE;
        let t = self.threads.get_mut(&tid).ok_or(Errno::ESRCH)?;
        if !t.retrying {
            t.saved_mask = Some(t.sigmask);
            t.sigmask = mask;
        }
        // only a signal ends this call (with EINTR)
        self.block(None)
    }

    pub(crate) fn sys_sigaltstack(&mut self, tid: Pid, new: u64, old: u64) -> SysResult {
        let t = self.threads.get(&tid).ok_or(Errno::ESRCH)?;
        let (sp, size, flags) = t.altstack;
        let user_sp = {
            use crate::arch::UserFrame;
            t.frame.sp()
        };
        let on_stack = flags & abi::SS_DISABLE == 0 && user_sp > sp && user_sp <= sp + size;
        if new != 0 {
            if on_stack {
                return Err(Errno::EPERM.into());
            }
            let b = self.uread(tid, new, 24)?;
            let mut u = Unpacker(&b);
            let (nsp, nflags, nsize) = (u.u64(), u.u32() as u64, {
                u.u32();
                u.u64()
            });
            let alt = if nflags & abi::SS_DISABLE != 0 {
                (0, 0, abi::SS_DISABLE)
            } else if nflags != 0 {
                return Err(Errno::EINVAL.into());
            } else if nsize < abi::MINSIGSTKSZ {
                return Err(Errno::ENOMEM.into());
            } else {
                (nsp, nsize, 0)
            };
            if let Some(t) = self.threads.get_mut(&tid) {
                t.altstack = alt;
            }
        }
        if old != 0 {
            let f = flags | if on_stack { abi::SS_ONSTACK } else { 0 };
            self.uwrite(tid, old, &Packer::default().u64(sp).u32(f as u32).u32(0).u64(size).done())?;
        }
        Ok(0)
    }
}
