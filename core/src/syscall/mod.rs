//! The Linux system call layer.
//!
//! [`Kernel::syscall`] decodes the number for the machine's architecture and
//! dispatches. A call this kernel does not implement returns `ENOSYS` and is
//! logged once on the console with its arguments: that log is the to-do list.

pub mod blk;
mod fs;
mod io;
mod mm;
mod net;
mod poll;
mod proc;
mod signal;
mod time;

use alloc::format;

use crate::arch::Arch;
use crate::errno::Errno;
use crate::hal::Hal;
use crate::kernel::{Kernel, SysErr, SysResult};
use crate::nr::Sys;
use crate::task::{Block, Pid};

/// Largest single read or write the kernel buffers; larger requests are
/// served partially, which the callers must handle anyway.
pub(crate) const IO_MAX: usize = 1 << 20;

/// Whether an interrupted call is restarted when the handler has
/// `SA_RESTART`.
pub fn restartable(arch: Arch, nr: u64) -> bool {
    matches!(
        Sys::from_nr(arch, nr),
        Some(
            Sys::Read
                | Sys::Readv
                | Sys::Write
                | Sys::Writev
                | Sys::Wait4
                | Sys::Waitid
                | Sys::Futex
                | Sys::Openat
                | Sys::Open
                | Sys::Flock
                | Sys::Accept
                | Sys::Accept4
                | Sys::Connect
                | Sys::Recvfrom
                | Sys::Recvmsg
                | Sys::Sendto
                | Sys::Sendmsg
        )
    )
}

impl<H: Hal> Kernel<H> {
    /// Park the caller until something changes (or `deadline`).
    pub(crate) fn block<T>(&self, deadline: Option<u64>) -> Result<T, SysErr> {
        Err(SysErr::Block(Block::Retry, deadline))
    }

    /// The deadline of the calling thread's wait: computed from a relative
    /// timeout the first time the call runs, remembered afterwards.
    pub(crate) fn deadline(&self, tid: Pid, timeout_ns: Option<u64>) -> Option<u64> {
        match self.threads.get(&tid) {
            Some(t) if t.retrying => t.deadline,
            _ => timeout_ns.map(|d| self.hal.now_ns().saturating_add(d)),
        }
    }

    /// True once `deadline` has passed.
    pub(crate) fn expired(&self, deadline: Option<u64>) -> bool {
        deadline.is_some_and(|d| self.hal.now_ns() >= d)
    }

    fn unknown(&mut self, nr: u64, a: [u64; 6]) -> SysResult {
        if self.unknown_logged.insert(nr) {
            let name = Sys::from_nr(self.arch, nr).map_or("?", |s| s.name());
            self.log(&format!("unimplemented syscall {nr} ({name}) args {:#x} {:#x} {:#x} {:#x} {:#x} {:#x}: ENOSYS", a[0], a[1], a[2], a[3], a[4], a[5]));
        }
        Err(Errno::ENOSYS.into())
    }

    /// Log (once per call number) that a call was made with an option this
    /// kernel does not support, and fail with `err`.
    pub(crate) fn unsupported(&mut self, what: &str, key: u64, err: Errno) -> SysErr {
        if self.unknown_logged.insert(0x1_0000_0000 | key) {
            self.log(&format!("unsupported: {what} ({:#x}): errno {}", key & 0xffff_ffff, err.0));
        }
        err.into()
    }

    /// Run syscall `nr` for thread `tid`.
    pub fn syscall(&mut self, tid: Pid, nr: u64, a: [u64; 6]) -> SysResult {
        let Some(sys) = Sys::from_nr(self.arch, nr) else { return self.unknown(nr, a) };
        let fd = a[0] as i32;
        match sys {
            // ---- files ----
            Sys::Read => self.sys_read(tid, fd, a[1], a[2], None),
            Sys::Pread64 => self.sys_read(tid, fd, a[1], a[2], Some(a[3])),
            Sys::Write => self.sys_write(tid, fd, a[1], a[2], None),
            Sys::Pwrite64 => self.sys_write(tid, fd, a[1], a[2], Some(a[3])),
            Sys::Readv => self.sys_readv(tid, fd, a[1], a[2], None),
            Sys::Preadv => self.sys_readv(tid, fd, a[1], a[2], Some(a[3])),
            Sys::Writev => self.sys_writev(tid, fd, a[1], a[2], None),
            Sys::Pwritev => self.sys_writev(tid, fd, a[1], a[2], Some(a[3])),
            Sys::Lseek => self.sys_lseek(tid, fd, a[1] as i64, a[2]),
            Sys::Close => self.sys_close(tid, fd),
            Sys::CloseRange => self.sys_close_range(tid, a[0], a[1], a[2]),
            Sys::Openat => self.sys_openat(tid, fd, a[1], a[2] as u32, a[3] as u32),
            Sys::Open => self.sys_openat(tid, crate::abi::AT_FDCWD, a[0], a[1] as u32, a[2] as u32),
            Sys::Creat => self.sys_openat(tid, crate::abi::AT_FDCWD, a[0], crate::abi::O_CREAT | crate::abi::O_WRONLY | crate::abi::O_TRUNC, a[1] as u32),
            Sys::Dup => self.sys_dup(tid, fd, None, false),
            Sys::Dup2 => self.sys_dup(tid, fd, Some((a[1] as i32, true)), false),
            Sys::Dup3 => self.sys_dup(tid, fd, Some((a[1] as i32, false)), a[2] as u32 & crate::abi::O_CLOEXEC != 0),
            Sys::Fcntl => self.sys_fcntl(tid, fd, a[1], a[2]),
            Sys::Pipe2 => self.sys_pipe2(tid, a[0], a[1] as u32),
            Sys::Pipe => self.sys_pipe2(tid, a[0], 0),
            Sys::Ioctl => self.sys_ioctl(tid, fd, a[1], a[2]),
            // ---- sockets ----
            Sys::Socket => self.sys_socket(tid, a[0], a[1], a[2]),
            Sys::Socketpair => self.sys_socketpair(tid, a[0], a[1], a[2], a[3]),
            Sys::Bind => self.sys_bind(tid, fd, a[1], a[2]),
            Sys::Listen => self.sys_listen(tid, fd, a[1]),
            Sys::Accept => self.sys_accept(tid, fd, a[1], a[2], 0),
            Sys::Accept4 => self.sys_accept(tid, fd, a[1], a[2], a[3]),
            Sys::Connect => self.sys_connect(tid, fd, a[1], a[2]),
            Sys::Sendto => self.sys_sendto(tid, fd, a[1], a[2], a[3], (a[4], a[5])),
            Sys::Recvfrom => self.sys_recvfrom(tid, fd, a[1], a[2], a[3], (a[4], a[5])),
            Sys::Sendmsg => self.sys_sendmsg(tid, fd, a[1], a[2]),
            Sys::Recvmsg => self.sys_recvmsg(tid, fd, a[1], a[2]),
            Sys::Sendmmsg => self.sys_mmsg(tid, fd, a[1], a[2], a[3], true),
            // the timeout argument bounds waiting for further messages,
            // which this implementation never does (see sys_mmsg)
            Sys::Recvmmsg => self.sys_mmsg(tid, fd, a[1], a[2], a[3], false),
            Sys::Shutdown => self.sys_shutdown(tid, fd, a[1]),
            Sys::Getsockname => self.sys_getsockname(tid, fd, a[1], a[2], false),
            Sys::Getpeername => self.sys_getsockname(tid, fd, a[1], a[2], true),
            Sys::Setsockopt => self.sys_setsockopt(tid, fd, a[1], a[2], a[3], a[4]),
            Sys::Getsockopt => self.sys_getsockopt(tid, fd, a[1], a[2], a[3], a[4]),
            Sys::Fstat => self.sys_fstat(tid, fd, a[1]),
            Sys::Newfstatat => self.sys_fstatat(tid, fd, a[1], a[2], a[3] as u32),
            Sys::Stat => self.sys_fstatat(tid, crate::abi::AT_FDCWD, a[0], a[1], 0),
            Sys::Lstat => self.sys_fstatat(tid, crate::abi::AT_FDCWD, a[0], a[1], crate::abi::AT_SYMLINK_NOFOLLOW),
            Sys::Statx => self.sys_statx(tid, fd, a[1], a[2] as u32, a[4]),
            Sys::Readlinkat => self.sys_readlinkat(tid, fd, a[1], a[2], a[3]),
            Sys::Readlink => self.sys_readlinkat(tid, crate::abi::AT_FDCWD, a[0], a[1], a[2]),
            Sys::Faccessat | Sys::Faccessat2 => self.sys_faccessat(tid, fd, a[1], a[2], a[3] as u32),
            Sys::Access => self.sys_faccessat(tid, crate::abi::AT_FDCWD, a[0], a[1], 0),
            Sys::Getdents64 => self.sys_getdents64(tid, fd, a[1], a[2]),
            Sys::Getcwd => self.sys_getcwd(tid, a[0], a[1]),
            Sys::Chdir => self.sys_chdir(tid, a[0]),
            Sys::Fchdir => self.sys_fchdir(tid, fd),
            Sys::Mkdirat => self.sys_mkdirat(tid, fd, a[1], a[2] as u32),
            Sys::Mkdir => self.sys_mkdirat(tid, crate::abi::AT_FDCWD, a[0], a[1] as u32),
            Sys::Mknodat => self.sys_mknodat(tid, fd, a[1], a[2] as u32),
            Sys::Mknod => self.sys_mknodat(tid, crate::abi::AT_FDCWD, a[0], a[1] as u32),
            Sys::Unlinkat => self.sys_unlinkat(tid, fd, a[1], a[2] as u32),
            Sys::Unlink => self.sys_unlinkat(tid, crate::abi::AT_FDCWD, a[0], 0),
            Sys::Rmdir => self.sys_unlinkat(tid, crate::abi::AT_FDCWD, a[0], crate::abi::AT_REMOVEDIR),
            Sys::Renameat2 => self.sys_renameat(tid, fd, a[1], a[2] as i32, a[3], a[4]),
            Sys::Renameat => self.sys_renameat(tid, fd, a[1], a[2] as i32, a[3], 0),
            Sys::Rename => self.sys_renameat(tid, crate::abi::AT_FDCWD, a[0], crate::abi::AT_FDCWD, a[1], 0),
            Sys::Linkat => self.sys_linkat(tid, fd, a[1], a[2] as i32, a[3], a[4] as u32),
            Sys::Link => self.sys_linkat(tid, crate::abi::AT_FDCWD, a[0], crate::abi::AT_FDCWD, a[1], 0),
            Sys::Symlinkat => self.sys_symlinkat(tid, a[0], a[1] as i32, a[2]),
            Sys::Symlink => self.sys_symlinkat(tid, a[0], crate::abi::AT_FDCWD, a[1]),
            Sys::Fchmod => self.sys_fchmod(tid, fd, a[1] as u32),
            Sys::Fchmodat | Sys::Fchmodat2 => self.sys_fchmodat(tid, fd, a[1], a[2] as u32, a[3] as u32),
            Sys::Chmod => self.sys_fchmodat(tid, crate::abi::AT_FDCWD, a[0], a[1] as u32, 0),
            Sys::Fchown => self.sys_fchown(tid, fd, a[1] as u32, a[2] as u32),
            Sys::Fchownat => self.sys_fchownat(tid, fd, a[1], a[2] as u32, a[3] as u32, a[4] as u32),
            Sys::Chown => self.sys_fchownat(tid, crate::abi::AT_FDCWD, a[0], a[1] as u32, a[2] as u32, 0),
            Sys::Lchown => self.sys_fchownat(tid, crate::abi::AT_FDCWD, a[0], a[1] as u32, a[2] as u32, crate::abi::AT_SYMLINK_NOFOLLOW),
            Sys::Utimensat => self.sys_utimensat(tid, fd, a[1], a[2], a[3] as u32),
            Sys::Ftruncate => self.sys_ftruncate(tid, fd, a[1]),
            Sys::Truncate => self.sys_truncate(tid, a[0], a[1]),
            Sys::Fallocate => self.sys_fallocate(tid, fd, a[1], a[2], a[3]),
            // The filesystem lives in memory: there is nothing to flush, so
            // these succeed as they do on Linux's tmpfs. A block device has
            // a write cache to flush.
            Sys::Fsync | Sys::Fdatasync => self.sys_fsync(tid, fd),
            Sys::Sync => Ok(0),
            // only a signal ends this call (with EINTR)
            Sys::Pause => self.block(None),
            Sys::Umount2 => self.sys_umount2(tid, a[0], a[1]),
            // Advice only; ignoring it is allowed.
            Sys::Fadvise64 => self.ofd_of(tid, fd).map(|_| 0).map_err(Into::into),
            Sys::Statfs => self.sys_statfs(tid, Some(a[0]), fd, a[1]),
            Sys::Fstatfs => self.sys_statfs(tid, None, fd, a[1]),
            Sys::Umask => self.sys_umask(tid, a[0] as u32),
            Sys::Flock => self.sys_flock(tid, fd, a[1]),
            // the tmpfs stores no extended attributes: what Linux answers
            // for a filesystem without xattr support
            Sys::Getxattr | Sys::Lgetxattr | Sys::Fgetxattr | Sys::Listxattr | Sys::Llistxattr | Sys::Flistxattr => Err(Errno::EOPNOTSUPP.into()),
            Sys::Sendfile => self.sys_sendfile(tid, fd, a[1] as i32, a[2], a[3]),
            Sys::CopyFileRange => self.sys_copy_file_range(tid, (fd, a[1]), (a[2] as i32, a[3]), a[4], a[5]),
            Sys::Splice => self.sys_splice(tid, fd, a[1], a[2] as i32, a[3], a[4]),
            Sys::Mount => self.sys_mount(tid, a[0], a[1], a[2], a[3]),
            // ---- readiness ----
            Sys::Ppoll => self.sys_ppoll(tid, a[0], a[1], a[2], a[3], false),
            Sys::Poll => self.sys_ppoll(tid, a[0], a[1], a[2], 0, true),
            Sys::Pselect6 => self.sys_pselect6(tid, a[0], [a[1], a[2], a[3]], a[4], a[5], false),
            Sys::Select => self.sys_pselect6(tid, a[0], [a[1], a[2], a[3]], a[4], 0, true),
            Sys::EpollCreate1 | Sys::EpollCreate => self.sys_epoll_create(tid, if sys == Sys::EpollCreate1 { a[0] as u32 } else { 0 }),
            Sys::EpollCtl => self.sys_epoll_ctl(tid, fd, a[1], a[2] as i32, a[3]),
            Sys::EpollPwait | Sys::EpollWait => self.sys_epoll_wait(tid, fd, a[1], a[2], a[3] as i32, if sys == Sys::EpollPwait { a[4] } else { 0 }),
            Sys::Eventfd2 | Sys::Eventfd => self.sys_eventfd(tid, a[0], if sys == Sys::Eventfd2 { a[1] as u32 } else { 0 }),
            // ---- memory ----
            Sys::Mmap => self.sys_mmap(tid, a[0], a[1], a[2], a[3], a[4] as i32, a[5]),
            Sys::Munmap => self.sys_munmap(tid, a[0], a[1]),
            Sys::Mprotect => self.sys_mprotect(tid, a[0], a[1], a[2]),
            Sys::Brk => self.sys_brk(tid, a[0]),
            Sys::Mremap => self.sys_mremap(tid, a[0], a[1], a[2], a[3]),
            Sys::Madvise => self.sys_madvise(tid, a[0], a[1], a[2]),
            // No swap and no backing store: every page is resident and
            // there is nothing to write back.
            Sys::Mlock | Sys::Munlock | Sys::Msync => Ok(0),
            // ---- processes and threads ----
            Sys::Clone => {
                let (tls, ctid) = if self.arch == Arch::X86_64 { (a[4], a[3]) } else { (a[3], a[4]) };
                self.sys_clone(tid, a[0], a[1], a[2], ctid, tls)
            }
            Sys::Fork => self.sys_clone(tid, crate::abi::SIGCHLD as u64, 0, 0, 0, 0),
            Sys::Vfork => self.sys_clone(tid, crate::abi::CLONE_VM | crate::abi::CLONE_VFORK | crate::abi::SIGCHLD as u64, 0, 0, 0, 0),
            Sys::Execve => self.sys_execve(tid, a[0], a[1], a[2]),
            Sys::Exit => {
                self.exit_thread(tid, a[0] as i32);
                Err(SysErr::Gone)
            }
            Sys::ExitGroup => {
                let pid = self.proc_of(tid)?.pid;
                self.exit_process(pid, crate::task::status_exited(a[0] as i32));
                Err(SysErr::Gone)
            }
            Sys::Wait4 => self.sys_wait4(tid, a[0] as i32, a[1], a[2]),
            Sys::Waitid => self.sys_waitid(tid, a[0], a[1] as i32, a[2], a[3]),
            Sys::Getpid => Ok(self.proc_of(tid)?.pid as u64),
            Sys::Getppid => Ok(self.proc_of(tid)?.ppid as u64),
            Sys::Gettid => Ok(tid as u64),
            Sys::Getuid | Sys::Geteuid => Ok(self.proc_of(tid)?.uid as u64),
            Sys::Getgid | Sys::Getegid => Ok(self.proc_of(tid)?.gid as u64),
            Sys::Setuid => {
                self.proc_of_mut(tid)?.uid = a[0] as u32;
                Ok(0)
            }
            Sys::Setgid => {
                self.proc_of_mut(tid)?.gid = a[0] as u32;
                Ok(0)
            }
            Sys::Getresuid | Sys::Getresgid => self.sys_getresid(tid, sys == Sys::Getresuid, a),
            Sys::Getgroups => Ok(0),
            // There are no supplementary groups; clearing the empty list is
            // the only request that can be honoured.
            Sys::Setgroups => {
                if a[0] == 0 {
                    Ok(0)
                } else {
                    Err(self.unsupported("setgroups with a non-empty list", nr, Errno::EPERM))
                }
            }
            Sys::Setpgid => self.sys_setpgid(tid, a[0] as i32, a[1] as i32),
            Sys::Getpgid => self.sys_getpgid(tid, a[0] as i32, false),
            Sys::Getpgrp => self.sys_getpgid(tid, 0, false),
            Sys::Getsid => self.sys_getpgid(tid, a[0] as i32, true),
            Sys::Setsid => self.sys_setsid(tid),
            Sys::SetTidAddress => {
                if let Some(t) = self.threads.get_mut(&tid) {
                    t.clear_tid = a[0];
                }
                Ok(tid as u64)
            }
            Sys::Futex => self.sys_futex(tid, a[0], a[1], a[2], a[3], a[5]),
            Sys::SchedYield => {
                // give up the rest of the time slice
                self.yield_now = true;
                Ok(0)
            }
            // Every thread is scheduled round-robin with equal time slices:
            // SCHED_OTHER (0), the only policy there is.
            Sys::SchedGetscheduler => {
                if a[0] != 0 && !self.threads.contains_key(&(a[0] as Pid)) {
                    return Err(Errno::ESRCH.into());
                }
                Ok(0)
            }
            Sys::SchedGetaffinity => self.sys_sched_getaffinity(tid, a[1], a[2]),
            Sys::SchedSetaffinity => self.sys_sched_setaffinity(tid, a[1], a[2]),
            Sys::Prctl => self.sys_prctl(tid, a[0], a[1], a[2]),
            Sys::ArchPrctl => self.sys_arch_prctl(tid, a[0], a[1]),
            Sys::Prlimit64 => self.sys_prlimit64(tid, a[1], a[2], a[3]),
            Sys::Getrlimit => self.sys_prlimit64(tid, a[0], 0, a[1]),
            Sys::Getrusage => self.sys_getrusage(tid, a[1]),
            Sys::Uname => self.sys_uname(tid, a[0]),
            Sys::Sysinfo => self.sys_sysinfo(tid, a[0]),
            Sys::Sethostname => self.sys_sethostname(tid, a[0], a[1]),
            Sys::Getrandom => self.sys_getrandom(tid, a[0], a[1]),
            Sys::Reboot => self.sys_reboot(a[0], a[2]),
            // ---- signals ----
            Sys::Kill => self.sys_kill(tid, a[0] as i32, a[1] as i32),
            Sys::Tgkill => self.sys_tgkill(a[0] as i32, a[1] as i32, a[2] as i32),
            Sys::Tkill => self.sys_tgkill(0, a[0] as i32, a[1] as i32),
            Sys::RtSigaction => self.sys_sigaction(tid, a[0] as i32, a[1], a[2], a[3]),
            Sys::RtSigprocmask => self.sys_sigprocmask(tid, a[0], a[1], a[2]),
            Sys::RtSigreturn => self.sigreturn(tid),
            Sys::RtSigpending => self.sys_sigpending(tid, a[0]),
            Sys::RtSigtimedwait => self.sys_sigtimedwait(tid, a[0], a[1], a[2]),
            Sys::RtSigsuspend => self.sys_sigsuspend(tid, a[0]),
            Sys::Sigaltstack => self.sys_sigaltstack(tid, a[0], a[1]),
            // ---- time ----
            Sys::ClockGettime => self.sys_clock_gettime(tid, a[0], a[1]),
            Sys::ClockSettime => self.sys_clock_settime(tid, a[0], a[1]),
            Sys::ClockGetres => self.sys_clock_getres(tid, a[0], a[1]),
            Sys::ClockNanosleep => self.sys_nanosleep(tid, a[0], a[1], a[2]),
            Sys::Nanosleep => self.sys_nanosleep(tid, crate::abi::CLOCK_MONOTONIC, 0, a[0]),
            Sys::Gettimeofday => self.sys_gettimeofday(tid, a[0]),
            Sys::Time => self.sys_time(tid, a[0]),
            _ => self.unknown(nr, a),
        }
    }
}
