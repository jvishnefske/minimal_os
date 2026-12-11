//! Processes, threads, futexes and system information.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use crate::abi::{self, Packer, Timespec};
use crate::arch::{Arch, UserFrame};
use crate::errno::{Errno, KResult};
use crate::hal::Hal;
use crate::kernel::{Kernel, SysErr, SysResult};
use crate::mm::Mm;
use crate::task::{Block, Pid, ProcState, Process, State};

/// `clone` flags this kernel does not implement (namespaces, ptrace, pidfds,
/// `CLONE_PARENT`, ...).
const CLONE_UNSUPPORTED: u64 = !(0xff
    | abi::CLONE_VM
    | abi::CLONE_FS
    | abi::CLONE_FILES
    | abi::CLONE_SIGHAND
    | abi::CLONE_VFORK
    | abi::CLONE_THREAD
    | 0x40000 // CLONE_SYSVSEM: there are no System V semaphores to share
    | abi::CLONE_SETTLS
    | abi::CLONE_PARENT_SETTID
    | abi::CLONE_CHILD_CLEARTID
    | abi::CLONE_CHILD_SETTID);

impl<H: Hal> Kernel<H> {
    pub(crate) fn sys_clone(&mut self, tid: Pid, flags: u64, stack: u64, ptid: u64, ctid: u64, tls: u64) -> SysResult {
        // a vfork parent resumes here once the child has exec'd or exited
        if let Some(child) = self.threads.get(&tid).and_then(|t| t.vfork_child) {
            if self.procs.get(&child).is_some_and(|p| !p.vfork_done) {
                return self.block(None);
            }
            if let Some(t) = self.threads.get_mut(&tid) {
                t.vfork_child = None;
            }
            return Ok(child as u64);
        }
        if flags & CLONE_UNSUPPORTED != 0 {
            return Err(self.unsupported("clone flags", 0x6000, Errno::EINVAL));
        }
        let parent = self.threads.get(&tid).ok_or(Errno::ESRCH)?;
        let ppid = parent.pid;
        let mut frame = parent.frame.clone();
        frame.set_ret(0);
        if stack != 0 {
            frame.set_sp(stack);
        }
        if flags & abi::CLONE_SETTLS != 0 {
            frame.set_tls(tls);
        }
        let (sigmask, name) = (parent.sigmask, parent.name.clone());
        let new = self.next_pid;

        if flags & abi::CLONE_THREAD != 0 {
            if flags & abi::CLONE_VM == 0 || flags & abi::CLONE_SIGHAND == 0 {
                return Err(Errno::EINVAL.into());
            }
            self.next_pid += 1;
            let mut t = Self::new_thread(new, ppid, frame);
            t.sigmask = sigmask;
            t.name = name;
            if flags & abi::CLONE_CHILD_CLEARTID != 0 {
                t.clear_tid = ctid;
            }
            t.state = State::Ready;
            self.threads.insert(new, t);
            self.procs.get_mut(&ppid).ok_or(Errno::ESRCH)?.threads.push(new);
            self.runq.push_back(new);
            // best effort, as on Linux: a bad pointer does not undo the clone
            if flags & abi::CLONE_PARENT_SETTID != 0 {
                let _ = self.uwrite(tid, ptid, &(new as u32).to_le_bytes());
            }
            if flags & abi::CLONE_CHILD_SETTID != 0 {
                let _ = self.uwrite(tid, ctid, &(new as u32).to_le_bytes());
            }
            return Ok(new as u64);
        }

        let p = self.procs.get(&ppid).ok_or(Errno::ESRCH)?;
        let (old_space, old_files) = (p.space, p.files);
        let space = if flags & abi::CLONE_VM != 0 {
            self.spaces.retain(old_space);
            old_space
        } else {
            let kernel_root = self.kernel_root;
            let parent_space = self.spaces.get_mut(old_space).ok_or(Errno::EFAULT)?;
            let mut mm = Mm { mem: &mut self.hal, frames: &mut self.frames };
            let copy = parent_space.fork(&mut mm, kernel_root)?;
            self.spaces.insert(copy)
        };
        let files = if flags & abi::CLONE_FILES != 0 {
            self.fdtables.retain(old_files);
            old_files
        } else {
            let table = self.fdtables.get(old_files).cloned().unwrap_or_default();
            for (ofd, _) in table.fds.values() {
                self.ofds.retain(*ofd);
            }
            self.fdtables.insert(table)
        };
        self.next_pid += 1;
        let p = self.procs.get(&ppid).ok_or(Errno::ESRCH)?;
        let child = Process {
            pid: new,
            ppid,
            pgid: p.pgid,
            sid: p.sid,
            space,
            files,
            cwd: p.cwd,
            umask: p.umask,
            actions: p.actions,
            pending: 0,
            info: BTreeMap::new(),
            threads: vec![new],
            state: ProcState::Alive,
            exe: p.exe.clone(),
            cmdline: p.cmdline.clone(),
            auxv: p.auxv.clone(),
            uid: p.uid,
            gid: p.gid,
            vfork_done: false,
            exit_signal: (flags & 0xff) as i32,
        };
        self.procs.insert(new, child);
        let mut t = Self::new_thread(new, new, frame);
        t.sigmask = sigmask;
        t.name = name;
        if flags & abi::CLONE_CHILD_CLEARTID != 0 {
            t.clear_tid = ctid;
        }
        t.state = State::Ready;
        self.threads.insert(new, t);
        self.runq.push_back(new);
        if flags & abi::CLONE_PARENT_SETTID != 0 {
            let _ = self.uwrite(tid, ptid, &(new as u32).to_le_bytes());
        }
        if flags & abi::CLONE_CHILD_SETTID != 0 {
            let _ = self.uwrite(new, ctid, &(new as u32).to_le_bytes());
        }
        self.generation += 1;
        if flags & abi::CLONE_VFORK != 0 {
            if let Some(t) = self.threads.get_mut(&tid) {
                t.vfork_child = Some(new);
            }
            return self.block(None);
        }
        Ok(new as u64)
    }

    fn string_array(&mut self, tid: Pid, mut ptr: u64) -> KResult<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        if ptr == 0 {
            return Ok(out);
        }
        loop {
            let p = self.uread_u64(tid, ptr)?;
            if p == 0 {
                return Ok(out);
            }
            if out.len() >= 4096 {
                return Err(Errno::E2BIG);
            }
            out.push(self.with_space(tid, |s, mm| s.read_cstr(mm, p, 128 * 1024))?);
            ptr += 8;
        }
    }

    pub(crate) fn sys_execve(&mut self, tid: Pid, path: u64, argv: u64, envp: u64) -> SysResult {
        let path = self.ustr(tid, path)?;
        let argv = self.string_array(tid, argv)?;
        let envp = self.string_array(tid, envp)?;
        self.exec(tid, &path, argv, envp)?;
        Err(SysErr::Gone)
    }

    /// The caller's children selected by a `wait4`-style `pid` argument.
    fn wait_candidates(&self, me: &Process, sel: i32) -> Vec<Pid> {
        self.procs
            .values()
            .filter(|c| c.ppid == me.pid)
            .filter(|c| match sel {
                -1 => true,
                0 => c.pgid == me.pgid,
                s if s > 0 => c.pid == s,
                s => c.pgid == -s,
            })
            .map(|c| c.pid)
            .collect()
    }

    /// Find (and unless `keep`, reap) a zombie child. `Ok(None)` means the
    /// children are all still running.
    fn reap(&mut self, tid: Pid, sel: i32, keep: bool) -> KResult<Option<(Pid, i32)>> {
        let me = self.proc_of(tid)?;
        let kids = self.wait_candidates(me, sel);
        if kids.is_empty() {
            return Err(Errno::ECHILD);
        }
        let Some((pid, status)) = kids.iter().find_map(|&k| self.zombie_status(k).map(|s| (k, s))) else { return Ok(None) };
        if !keep {
            self.procs.remove(&pid);
        }
        Ok(Some((pid, status)))
    }

    pub(crate) fn sys_wait4(&mut self, tid: Pid, pid: i32, status_ptr: u64, options: u64) -> SysResult {
        match self.reap(tid, pid, false)? {
            Some((child, status)) => {
                if status_ptr != 0 {
                    self.uwrite(tid, status_ptr, &status.to_le_bytes())?;
                }
                Ok(child as u64)
            }
            None if options & abi::WNOHANG != 0 => Ok(0),
            None => self.block(None),
        }
    }

    pub(crate) fn sys_waitid(&mut self, tid: Pid, idtype: u64, id: i32, info: u64, options: u64) -> SysResult {
        let sel = match idtype {
            0 => -1,
            1 => id,
            2 if id == 0 => 0,
            2 => -id,
            _ => return Err(self.unsupported("waitid id type", 0x6001, Errno::EINVAL)),
        };
        if options & abi::WEXITED == 0 {
            return Err(Errno::EINVAL.into());
        }
        match self.reap(tid, sel, options & abi::WNOWAIT != 0)? {
            Some((child, status)) => {
                if info != 0 {
                    // CLD_EXITED, CLD_KILLED, CLD_DUMPED
                    let (code, value) = match (status & 0x7f, status & 0x80) {
                        (0, _) => (1, status >> 8),
                        (s, 0) => (2, s),
                        (s, _) => (3, s),
                    };
                    let b = Packer::default().u32(abi::SIGCHLD as u32).u32(0).u32(code).u32(0).u32(child as u32).u32(0).u32(value as u32).pad_to(128).done();
                    self.uwrite(tid, info, &b)?;
                }
                Ok(0)
            }
            None if options & abi::WNOHANG != 0 => {
                if info != 0 {
                    self.uwrite(tid, info, &[0u8; 128])?;
                }
                Ok(0)
            }
            None => self.block(None),
        }
    }

    pub(crate) fn sys_getresid(&mut self, tid: Pid, uid: bool, a: [u64; 6]) -> SysResult {
        let p = self.proc_of(tid)?;
        let v = if uid { p.uid } else { p.gid };
        for ptr in &a[..3] {
            self.uwrite(tid, *ptr, &v.to_le_bytes())?;
        }
        Ok(0)
    }

    pub(crate) fn sys_setpgid(&mut self, tid: Pid, pid: i32, pgid: i32) -> SysResult {
        let me = self.proc_of(tid)?.pid;
        let pid = if pid == 0 { me } else { pid };
        let p = self.procs.get_mut(&pid).filter(|p| p.pid == me || p.ppid == me).ok_or(Errno::ESRCH)?;
        if pgid < 0 {
            return Err(Errno::EINVAL.into());
        }
        p.pgid = if pgid == 0 { pid } else { pgid };
        Ok(0)
    }

    pub(crate) fn sys_getpgid(&mut self, tid: Pid, pid: i32, session: bool) -> SysResult {
        let p = if pid == 0 { self.proc_of(tid)? } else { self.procs.get(&pid).ok_or(Errno::ESRCH)? };
        Ok(if session { p.sid } else { p.pgid } as u64)
    }

    pub(crate) fn sys_setsid(&mut self, tid: Pid) -> SysResult {
        let p = self.proc_of_mut(tid)?;
        if p.pgid == p.pid {
            return Err(Errno::EPERM.into());
        }
        p.sid = p.pid;
        p.pgid = p.pid;
        Ok(p.pid as u64)
    }

    pub(crate) fn sys_futex(&mut self, tid: Pid, addr: u64, op: u64, val: u64, timeout: u64, val3: u64) -> SysResult {
        let space = self.space_id(tid).ok_or(Errno::EFAULT)?;
        if !addr.is_multiple_of(4) {
            return Err(Errno::EINVAL.into());
        }
        let cmd = op & !(abi::FUTEX_PRIVATE | abi::FUTEX_CLOCK_REALTIME);
        match cmd {
            abi::FUTEX_WAIT | abi::FUTEX_WAIT_BITSET => {
                if cmd == abi::FUTEX_WAIT_BITSET && val3 == 0 {
                    return Err(Errno::EINVAL.into());
                }
                if self.uread_u32(tid, addr)? != val as u32 {
                    return Err(Errno::EAGAIN.into());
                }
                let deadline = if timeout == 0 {
                    None
                } else {
                    let b = self.uread(tid, timeout, 16)?;
                    let ns = Timespec::from_bytes(b.as_slice().try_into().unwrap_or(&[0; 16])).to_ns().ok_or(Errno::EINVAL)?;
                    Some(if cmd == abi::FUTEX_WAIT {
                        self.hal.now_ns().saturating_add(ns)
                    } else if op & abi::FUTEX_CLOCK_REALTIME != 0 {
                        ns.saturating_sub(self.hal.boot_epoch_ns())
                    } else {
                        ns
                    })
                };
                if self.expired(deadline) {
                    return Err(Errno::ETIMEDOUT.into());
                }
                self.futexes.entry((space, addr)).or_default().push_back(tid);
                Err(SysErr::Block(Block::Futex(space, addr), deadline))
            }
            abi::FUTEX_WAKE | abi::FUTEX_WAKE_BITSET => Ok(self.futex_wake(space, addr, val & 0x7fff_ffff)),
            _ => Err(self.unsupported("futex operation", 0x6100 + cmd, Errno::ENOSYS)),
        }
    }

    pub(crate) fn sys_sched_getaffinity(&mut self, tid: Pid, len: u64, mask: u64) -> SysResult {
        if len < 8 {
            return Err(Errno::EINVAL.into());
        }
        // one CPU
        self.uwrite(tid, mask, &1u64.to_le_bytes())?;
        Ok(8)
    }

    pub(crate) fn sys_sched_setaffinity(&mut self, tid: Pid, len: u64, mask: u64) -> SysResult {
        let b = self.uread(tid, mask, (len as usize).clamp(1, 8))?;
        // CPU 0 is the only one: any set containing it is satisfied
        if b[0] & 1 == 0 { Err(Errno::EINVAL.into()) } else { Ok(0) }
    }

    pub(crate) fn sys_prctl(&mut self, tid: Pid, op: u64, arg: u64, arg2: u64) -> SysResult {
        match op {
            abi::PR_SET_NAME => {
                let name = self.with_space(tid, |s, mm| {
                    let mut buf = [0u8; 16];
                    // the name may sit at the very end of a mapping
                    for i in 0..16 {
                        if s.read(mm, arg + i as u64, &mut buf[i..i + 1]).is_err() || buf[i] == 0 {
                            return if i == 0 && buf[0] != 0 { Err(Errno::EFAULT) } else { Ok(buf[..i].to_vec()) };
                        }
                    }
                    Ok(buf[..15].to_vec())
                })?;
                if let Some(t) = self.threads.get_mut(&tid) {
                    t.name = name;
                }
                Ok(0)
            }
            abi::PR_GET_NAME => {
                let mut name = self.threads.get(&tid).map(|t| t.name.clone()).unwrap_or_default();
                name.resize(16, 0);
                self.uwrite(tid, arg, &name)?;
                Ok(0)
            }
            abi::PR_GET_AUXV => {
                // copies what fits and answers with the full size
                let auxv = self.proc_of(tid)?.auxv.clone();
                let n = auxv.len().min(arg2 as usize);
                self.uwrite(tid, arg, &auxv[..n])?;
                Ok(auxv.len() as u64)
            }
            _ => Err(self.unsupported("prctl option", 0x6200 + op, Errno::EINVAL)),
        }
    }

    pub(crate) fn sys_arch_prctl(&mut self, tid: Pid, op: u64, arg: u64) -> SysResult {
        if self.arch != Arch::X86_64 {
            return Err(Errno::ENOSYS.into());
        }
        match op {
            abi::ARCH_SET_FS => {
                if arg >= crate::mm::aspace::USER_END {
                    return Err(Errno::EPERM.into());
                }
                self.threads.get_mut(&tid).ok_or(Errno::ESRCH)?.frame.set_tls(arg);
                Ok(0)
            }
            abi::ARCH_GET_FS => {
                let v = self.threads.get(&tid).ok_or(Errno::ESRCH)?.frame.tls();
                self.uwrite(tid, arg, &v.to_le_bytes())?;
                Ok(0)
            }
            _ => Err(self.unsupported("arch_prctl code", 0x6300 + op, Errno::EINVAL)),
        }
    }

    pub(crate) fn sys_prlimit64(&mut self, tid: Pid, resource: u64, new: u64, old: u64) -> SysResult {
        if new != 0 {
            return Err(self.unsupported("setting resource limits", 0x6400, Errno::EPERM));
        }
        const INF: u64 = u64::MAX;
        let (cur, max) = match resource {
            3 => (crate::mm::aspace::STACK_SIZE, INF), // RLIMIT_STACK
            7 => (1024, 1024),                         // RLIMIT_NOFILE
            0..=15 => (INF, INF),
            _ => return Err(Errno::EINVAL.into()),
        };
        if old != 0 {
            self.uwrite(tid, old, &Packer::default().u64(cur).u64(max).done())?;
        }
        Ok(0)
    }

    pub(crate) fn sys_getrusage(&mut self, tid: Pid, buf: u64) -> SysResult {
        // CPU time is not accounted: report the uptime as user time
        let t = Timespec::from_ns(self.hal.now_ns());
        let b = Packer::default().i64(t.sec).i64(t.nsec / 1000).pad_to(144).done();
        self.uwrite(tid, buf, &b)?;
        Ok(0)
    }

    pub(crate) fn sys_uname(&mut self, tid: Pid, buf: u64) -> SysResult {
        let machine: &[u8] = if self.arch == Arch::X86_64 { b"x86_64" } else { b"aarch64" };
        let host = self.hostname.clone();
        let mut out = Vec::new();
        for field in [&b"Linux"[..], &host, b"6.6.0-mos", b"#1 minimal_os", machine, b"(none)"] {
            let mut f = field[..field.len().min(64)].to_vec();
            f.resize(65, 0);
            out.extend(f);
        }
        self.uwrite(tid, buf, &out)?;
        Ok(0)
    }

    pub(crate) fn sys_sysinfo(&mut self, tid: Pid, buf: u64) -> SysResult {
        let (total, free) = (self.frames.total_frames() as u64 * 4096, self.frames.free_frames() as u64 * 4096);
        let p = Packer::default().u64(self.hal.now_ns() / 1_000_000_000).u64(0).u64(0).u64(0).u64(total).u64(free);
        let p = p.u64(0).u64(0).u64(0).u64(0).u16(self.procs.len() as u16).u16(0).u32(0).u64(0).u64(0).u32(1);
        self.uwrite(tid, buf, &p.pad_to(112).done())?;
        Ok(0)
    }

    pub(crate) fn sys_sethostname(&mut self, tid: Pid, name: u64, len: u64) -> SysResult {
        if len > 64 {
            return Err(Errno::EINVAL.into());
        }
        self.hostname = self.uread(tid, name, len as usize)?;
        let mut file = self.hostname.clone();
        file.push(b'\n');
        self.fs.write_file(b"/proc/sys/kernel/hostname", &file)?;
        Ok(0)
    }

    pub(crate) fn sys_getrandom(&mut self, tid: Pid, buf: u64, len: u64) -> SysResult {
        let len = (len as usize).min(super::IO_MAX);
        let mut out = vec![0u8; len];
        for c in out.chunks_mut(8) {
            let r = self.random().to_le_bytes();
            c.copy_from_slice(&r[..c.len()]);
        }
        self.uwrite(tid, buf, &out)?;
        Ok(len as u64)
    }

    pub(crate) fn sys_reboot(&mut self, magic: u64, cmd: u64) -> SysResult {
        if magic != abi::LINUX_REBOOT_MAGIC1 {
            return Err(Errno::EINVAL.into());
        }
        let what = match cmd {
            abi::LINUX_REBOOT_CMD_POWER_OFF => "power off",
            abi::LINUX_REBOOT_CMD_HALT => "halt",
            abi::LINUX_REBOOT_CMD_RESTART => "restart",
            _ => return Err(Errno::EINVAL.into()),
        };
        // every variant ends the QEMU run: there is nothing to restart into
        self.log(&alloc::format!("reboot: {what}"));
        self.shutdown = Some(0);
        Err(SysErr::Gone)
    }
}
