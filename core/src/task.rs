//! Processes, threads, open files and signal state.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::abi;
use crate::block::BlockId;
use crate::fs::{Dev, Ino};

/// Process and thread ids.
pub type Pid = i32;

/// What an open file description refers to.
pub enum FileKind {
    /// a regular file
    File(Ino),
    /// a directory
    Dir(Ino),
    /// an inode opened with `O_PATH` or one with no I/O (symlink, socket)
    Path(Ino),
    /// a character device
    Dev(Dev),
    /// the read end of a pipe
    PipeR(usize),
    /// the write end of a pipe
    PipeW(usize),
    /// a `/proc` file: its contents were generated when it was opened
    Snapshot(Vec<u8>),
    /// an eventfd: counter and `EFD_SEMAPHORE`
    EventFd(u64, bool),
    /// an epoll instance: watched fd to its registration
    Epoll(BTreeMap<i32, EpollEntry>),
    /// a socket
    Socket(usize),
}

/// One fd registered with an epoll instance.
#[derive(Clone, Copy, Debug)]
pub struct EpollEntry {
    /// the open file being watched
    pub ofd: usize,
    /// requested events and `EPOLLET` / `EPOLLONESHOT`
    pub events: u32,
    /// user data returned with each event
    pub data: u64,
    /// kernel generation at the last report (edge-triggered mode)
    pub seen_gen: u64,
    /// readiness at the last report (edge-triggered mode)
    pub seen: u32,
}

/// An open file description, shared by `dup` and `fork`.
pub struct OpenFile {
    /// what it refers to
    pub kind: FileKind,
    /// access mode and status flags (`O_APPEND`, `O_NONBLOCK`, ...)
    pub flags: u32,
    /// file position
    pub pos: u64,
    /// absolute path it was opened by (for `/proc/self/fd`)
    pub path: Vec<u8>,
}

impl OpenFile {
    /// Opened for reading.
    pub fn can_read(&self) -> bool {
        self.flags & abi::O_ACCMODE != abi::O_WRONLY && self.flags & abi::O_PATH == 0
    }
    /// Opened for writing.
    pub fn can_write(&self) -> bool {
        self.flags & abi::O_ACCMODE != 0 && self.flags & abi::O_PATH == 0
    }
    /// Non-blocking mode.
    pub fn nonblock(&self) -> bool {
        self.flags & abi::O_NONBLOCK != 0
    }
}

/// A file descriptor table (shared between the threads of a process).
#[derive(Clone, Default)]
pub struct FdTable {
    /// descriptor to (open file id, close-on-exec)
    pub fds: BTreeMap<i32, (usize, bool)>,
}

impl FdTable {
    /// The lowest free descriptor that is at least `min`.
    pub fn lowest_free(&self, min: i32) -> i32 {
        let mut fd = min;
        for (&k, _) in self.fds.range(min..) {
            if k != fd {
                break;
            }
            fd += 1;
        }
        fd
    }
}

/// A signal disposition (`struct sigaction` as the kernel sees it).
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct SigAction {
    /// `SIG_DFL`, `SIG_IGN` or the handler's address
    pub handler: u64,
    /// `SA_*` flags
    pub flags: u64,
    /// address the handler returns to (with `SA_RESTORER`)
    pub restorer: u64,
    /// signals blocked while the handler runs
    pub mask: u64,
}

/// What accompanies a pending signal (`siginfo_t`).
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct SigInfo {
    /// `si_code`: positive when the kernel raised it for a fault
    pub code: i32,
    /// faulting address, or the sender's pid
    pub value: u64,
    /// exit status (`SIGCHLD`)
    pub status: i32,
    /// raised by a fault of this thread: cannot be blocked or ignored
    pub forced: bool,
}

/// The mask bit of signal `sig`.
pub fn sigbit(sig: i32) -> u64 {
    if (1..=abi::NSIG).contains(&sig) { 1 << (sig - 1) } else { 0 }
}

/// Signals that cannot be caught, blocked or ignored.
pub const UNBLOCKABLE: u64 = (1 << (abi::SIGKILL - 1)) | (1 << (abi::SIGSTOP - 1));

/// What a signal does when its disposition is `SIG_DFL`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DefaultAction {
    /// kill the process
    Terminate,
    /// kill the process, reporting a core dump in the wait status
    Core,
    /// nothing (also the stop signals: there is no job control)
    Ignore,
}

/// The default action of `sig`.
pub fn default_action(sig: i32) -> DefaultAction {
    use abi::{SIGABRT, SIGBUS, SIGCHLD, SIGCONT, SIGFPE, SIGILL, SIGQUIT, SIGSEGV, SIGSTOP, SIGTRAP, SIGTSTP, SIGTTIN, SIGTTOU, SIGURG, SIGWINCH};
    match sig {
        SIGCHLD | SIGURG | SIGWINCH | SIGCONT | SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => DefaultAction::Ignore,
        SIGQUIT | SIGILL | SIGTRAP | SIGABRT | SIGBUS | SIGFPE | SIGSEGV => DefaultAction::Core,
        _ => DefaultAction::Terminate,
    }
}

/// A block device request a thread waits for (`syscall/blk.rs`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BlkWait {
    /// the device
    pub dev: BlockId,
    /// the request's token
    pub token: u64,
    /// when the kernel gives up on the device (monotonic ns)
    pub deadline: u64,
}

/// Why a thread is not runnable.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Block {
    /// Its syscall could not complete; run it again when something changed
    /// (any event bumps the kernel's generation counter) or at the deadline.
    Retry,
    /// Waiting on a futex: address space id and address.
    Futex(usize, u64),
    /// Sleeping until the deadline.
    Sleep,
}

/// Scheduling state of a thread.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    /// in the run queue
    Ready,
    /// executing in user mode (or in its trap handler)
    Running,
    /// waiting
    Blocked(Block),
}

/// A thread.
pub struct Thread<F> {
    /// thread id
    pub tid: Pid,
    /// the process it belongs to
    pub pid: Pid,
    /// user registers
    pub frame: F,
    /// scheduling state
    pub state: State,
    /// A syscall is in progress: it blocked and will be re-run from the
    /// saved frame, whose argument registers are untouched.
    pub in_syscall: bool,
    /// The syscall in progress has run before (so a relative timeout was
    /// already turned into `deadline`).
    pub retrying: bool,
    /// When the wait ends regardless (monotonic ns).
    pub deadline: Option<u64>,
    /// The kernel generation the blocked syscall last ran at.
    pub seen_gen: u64,
    /// blocked signals
    pub sigmask: u64,
    /// The mask to restore when a syscall that swapped it (`ppoll`,
    /// `rt_sigsuspend`) returns.
    pub saved_mask: Option<u64>,
    /// signals pending for this thread
    pub pending: u64,
    /// details of pending signals
    pub info: BTreeMap<i32, SigInfo>,
    /// alternate signal stack: base, size, flags
    pub altstack: (u64, u64, u64),
    /// `CLONE_CHILD_CLEARTID` address
    pub clear_tid: u64,
    /// thread name (`PR_SET_NAME`)
    pub name: Vec<u8>,
    /// The `vfork` child this thread is waiting for.
    pub vfork_child: Option<Pid>,
    /// The block device request its system call has in flight.
    pub blk: Option<BlkWait>,
}

/// Lifecycle of a process.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProcState {
    /// has threads
    Alive,
    /// exited with this wait status, not yet reaped
    Zombie(i32),
}

/// A process (thread group).
pub struct Process {
    /// process id
    pub pid: Pid,
    /// parent
    pub ppid: Pid,
    /// process group
    pub pgid: Pid,
    /// session
    pub sid: Pid,
    /// address space id
    pub space: usize,
    /// fd table id
    pub files: usize,
    /// working directory
    pub cwd: Ino,
    /// file mode creation mask
    pub umask: u32,
    /// signal dispositions, indexed by signal number - 1
    pub actions: [SigAction; 64],
    /// signals pending for the process
    pub pending: u64,
    /// details of pending signals
    pub info: BTreeMap<i32, SigInfo>,
    /// its threads
    pub threads: Vec<Pid>,
    /// alive or zombie
    pub state: ProcState,
    /// path of the executable
    pub exe: Vec<u8>,
    /// `argv`
    pub cmdline: Vec<Vec<u8>>,
    /// the auxiliary vector it was started with (`/proc/self/auxv`)
    pub auxv: Vec<u8>,
    /// real and effective user id (stored, not enforced)
    pub uid: u32,
    /// real and effective group id
    pub gid: u32,
    /// Set once the process has called `execve` or exited: releases a
    /// `vfork` parent.
    pub vfork_done: bool,
    /// signal sent to the parent on exit (0: none)
    pub exit_signal: i32,
}

/// Wait status of a normal exit.
pub fn status_exited(code: i32) -> i32 {
    (code & 0xff) << 8
}

/// Wait status of death by signal. The "core dumped" bit (0x80) is never
/// set: this kernel writes no core files.
pub fn status_signaled(sig: i32) -> i32 {
    sig & 0x7f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lowest_free_descriptor() {
        let mut t = FdTable::default();
        assert_eq!(t.lowest_free(0), 0);
        for fd in [0, 1, 2, 4] {
            t.fds.insert(fd, (0, false));
        }
        assert_eq!(t.lowest_free(0), 3);
        assert_eq!(t.lowest_free(4), 5);
        assert_eq!(t.lowest_free(10), 10);
    }

    #[test]
    fn signal_helpers() {
        assert_eq!(sigbit(1), 1);
        assert_eq!(sigbit(64), 1 << 63);
        assert_eq!(sigbit(0), 0);
        assert_eq!(sigbit(65), 0);
        assert_eq!(default_action(abi::SIGCHLD), DefaultAction::Ignore);
        assert_eq!(default_action(abi::SIGSEGV), DefaultAction::Core);
        assert_eq!(default_action(abi::SIGTERM), DefaultAction::Terminate);
        assert_eq!(status_exited(7), 0x700);
        assert_eq!(status_signaled(abi::SIGKILL), 9);
        assert_eq!(status_signaled(abi::SIGABRT), 6);
        assert_ne!(UNBLOCKABLE & sigbit(abi::SIGKILL), 0);
    }

    #[test]
    fn open_file_access_modes() {
        let f = |flags| OpenFile { kind: FileKind::Dev(Dev::Null), flags, pos: 0, path: Vec::new() };
        assert!(f(0).can_read() && !f(0).can_write());
        assert!(!f(abi::O_WRONLY).can_read() && f(abi::O_WRONLY).can_write());
        assert!(f(abi::O_RDWR).can_read() && f(abi::O_RDWR).can_write());
        assert!(!f(abi::O_PATH).can_read());
        assert!(f(abi::O_NONBLOCK).nonblock());
    }
}
