// Raw Linux syscall layer for aarch64 (ARM64)
// no_std, no_libc — intended for a bare-metal init (PID 1) on Raspberry Pi
//
// aarch64 Linux syscall convention:
//   x8  = syscall number
//   x0-x5 = arguments
//   x0  = return value
//   Invoked via `svc #0`
//   The kernel preserves all registers except x0 (which holds the return value).

use core::arch::asm;

// ---------------------------------------------------------------------------
// Syscall numbers (aarch64 Linux)
// ---------------------------------------------------------------------------

pub const SYS_FCNTL: usize = 25;
pub const SYS_IOCTL: usize = 29;
pub const SYS_MOUNT: usize = 40;
pub const SYS_OPENAT: usize = 56;
pub const SYS_CLOSE: usize = 57;
pub const SYS_READ: usize = 63;
pub const SYS_WRITE: usize = 64;
pub const SYS_PPOLL: usize = 73;
pub const SYS_EXIT: usize = 93;
pub const SYS_NANOSLEEP: usize = 101;
pub const SYS_CLOCK_GETTIME: usize = 113;
pub const SYS_REBOOT: usize = 142;
pub const SYS_GETPID: usize = 172;
pub const SYS_SYSINFO: usize = 179;
pub const SYS_SOCKET: usize = 198;
pub const SYS_BIND: usize = 200;
pub const SYS_LISTEN: usize = 201;
pub const SYS_ACCEPT: usize = 202;
pub const SYS_SENDTO: usize = 206;
pub const SYS_RECVFROM: usize = 207;
pub const SYS_SETSOCKOPT: usize = 208;

// ---------------------------------------------------------------------------
// Structs
// ---------------------------------------------------------------------------

#[repr(C)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

#[repr(C)]
pub struct SysInfo {
    pub uptime: i64,
    pub loads: [u64; 3],
    pub totalram: u64,
    pub freeram: u64,
    pub sharedram: u64,
    pub bufferram: u64,
    pub totalswap: u64,
    pub freeswap: u64,
    pub procs: u16,
    pub pad: u16,
    pub pad2: u32,
    pub totalhigh: u64,
    pub freehigh: u64,
    pub mem_unit: u32,
    // padding to reach 128 bytes total
    pub _padding: [u8; 4],
}

#[repr(C)]
pub struct PollFd {
    pub fd: i32,
    pub events: i16,
    pub revents: i16,
}

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

// poll event flags
pub const POLLIN: i16 = 0x001;
pub const POLLOUT: i16 = 0x004;
pub const POLLERR: i16 = 0x008;
pub const POLLHUP: i16 = 0x010;

// open flags
pub const O_RDONLY: i32 = 0;
pub const O_WRONLY: i32 = 1;
pub const O_RDWR: i32 = 2;
pub const O_NONBLOCK: i32 = 2048;
pub const O_CLOEXEC: i32 = 0x80000;

// directory fd sentinel
pub const AT_FDCWD: i32 = -100;

// socket constants
pub const AF_INET: i32 = 2;
pub const SOCK_STREAM: i32 = 1;
pub const SOCK_DGRAM: i32 = 2;
pub const SOL_SOCKET: i32 = 1;
pub const SO_REUSEADDR: i32 = 2;

// fcntl commands
pub const F_GETFL: i32 = 3;
pub const F_SETFL: i32 = 4;

// clock ids
pub const CLOCK_MONOTONIC: i32 = 1;

// reboot magic numbers and commands
pub const LINUX_REBOOT_MAGIC1: u32 = 0xfee1dead;
pub const LINUX_REBOOT_MAGIC2: u32 = 672274793;
pub const LINUX_REBOOT_CMD_RESTART: u32 = 0x01234567;
pub const LINUX_REBOOT_CMD_POWER_OFF: u32 = 0x4321FEDC;

// mount flags
pub const MS_NOSUID: u64 = 2;
pub const MS_NODEV: u64 = 4;
pub const MS_NOEXEC: u64 = 8;

// ---------------------------------------------------------------------------
// Generic syscall primitives (unsafe, raw)
//
// aarch64 convention:
//   x8       = syscall number
//   x0..x5   = arguments
//   svc #0   = supervisor call
//   x0       = return value (clobbered by kernel)
//
// The kernel preserves all general-purpose registers except x0.  We mark x0
// as inout (for the return value) and x8 as in.  No additional clobbers are
// needed beyond "memory" (to prevent the compiler from reordering memory
// accesses across the syscall boundary).
// ---------------------------------------------------------------------------

#[inline(always)]
pub unsafe fn syscall0(nr: usize) -> isize {
    let ret: isize;
    asm!(
        "svc #0",
        in("x8") nr,
        out("x0") ret,
        options(nostack),
    );
    ret
}

#[inline(always)]
pub unsafe fn syscall1(nr: usize, a0: usize) -> isize {
    let ret: isize;
    asm!(
        "svc #0",
        in("x8") nr,
        inout("x0") a0 => ret,
        options(nostack),
    );
    ret
}

#[inline(always)]
pub unsafe fn syscall2(nr: usize, a0: usize, a1: usize) -> isize {
    let ret: isize;
    asm!(
        "svc #0",
        in("x8") nr,
        inout("x0") a0 => ret,
        in("x1") a1,
        options(nostack),
    );
    ret
}

#[inline(always)]
pub unsafe fn syscall3(nr: usize, a0: usize, a1: usize, a2: usize) -> isize {
    let ret: isize;
    asm!(
        "svc #0",
        in("x8") nr,
        inout("x0") a0 => ret,
        in("x1") a1,
        in("x2") a2,
        options(nostack),
    );
    ret
}

#[inline(always)]
pub unsafe fn syscall4(nr: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
    let ret: isize;
    asm!(
        "svc #0",
        in("x8") nr,
        inout("x0") a0 => ret,
        in("x1") a1,
        in("x2") a2,
        in("x3") a3,
        options(nostack),
    );
    ret
}

#[inline(always)]
pub unsafe fn syscall5(
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
) -> isize {
    let ret: isize;
    asm!(
        "svc #0",
        in("x8") nr,
        inout("x0") a0 => ret,
        in("x1") a1,
        in("x2") a2,
        in("x3") a3,
        in("x4") a4,
        options(nostack),
    );
    ret
}

#[inline(always)]
pub unsafe fn syscall6(
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) -> isize {
    let ret: isize;
    asm!(
        "svc #0",
        in("x8") nr,
        inout("x0") a0 => ret,
        in("x1") a1,
        in("x2") a2,
        in("x3") a3,
        in("x4") a4,
        in("x5") a5,
        options(nostack),
    );
    ret
}

// ---------------------------------------------------------------------------
// High-level safe wrappers
// ---------------------------------------------------------------------------

/// Write `buf` to file descriptor `fd`. Returns number of bytes written or
/// a negative errno on failure.
pub fn write(fd: i32, buf: &[u8]) -> isize {
    unsafe { syscall3(SYS_WRITE, fd as usize, buf.as_ptr() as usize, buf.len()) }
}

/// Read up to `buf.len()` bytes from file descriptor `fd` into `buf`.
/// Returns number of bytes read, 0 for EOF, or a negative errno on failure.
pub fn read(fd: i32, buf: &mut [u8]) -> isize {
    unsafe { syscall3(SYS_READ, fd as usize, buf.as_mut_ptr() as usize, buf.len()) }
}

/// Terminate the current process with the given exit code. Does not return.
pub fn exit(code: i32) -> ! {
    unsafe {
        syscall1(SYS_EXIT, code as usize);
    }
    // The kernel will never return from exit, but the compiler needs proof
    // that this diverges.
    #[allow(clippy::empty_loop)]
    loop {}
}

/// Open a file relative to `dirfd`. Use `AT_FDCWD` for the current working
/// directory. Returns a file descriptor or a negative errno.
pub fn openat(dirfd: i32, pathname: *const u8, flags: i32, mode: u32) -> isize {
    unsafe {
        syscall4(
            SYS_OPENAT,
            dirfd as usize,
            pathname as usize,
            flags as usize,
            mode as usize,
        )
    }
}

/// Close a file descriptor.
pub fn close(fd: i32) -> isize {
    unsafe { syscall1(SYS_CLOSE, fd as usize) }
}

/// Mount a filesystem.
pub fn mount(
    source: *const u8,
    target: *const u8,
    fstype: *const u8,
    flags: u64,
    data: *const u8,
) -> isize {
    unsafe {
        syscall5(
            SYS_MOUNT,
            source as usize,
            target as usize,
            fstype as usize,
            flags as usize,
            data as usize,
        )
    }
}

/// Perform an ioctl operation on a file descriptor.
pub fn ioctl(fd: i32, request: u64, arg: usize) -> isize {
    unsafe { syscall3(SYS_IOCTL, fd as usize, request as usize, arg) }
}

/// Create a socket. Returns a file descriptor or a negative errno.
pub fn socket(domain: i32, stype: i32, protocol: i32) -> isize {
    unsafe { syscall3(SYS_SOCKET, domain as usize, stype as usize, protocol as usize) }
}

/// Bind a name (address) to a socket.
pub fn bind(fd: i32, addr: *const u8, addrlen: u32) -> isize {
    unsafe { syscall3(SYS_BIND, fd as usize, addr as usize, addrlen as usize) }
}

/// Mark a socket as listening for incoming connections.
pub fn listen(fd: i32, backlog: i32) -> isize {
    unsafe { syscall2(SYS_LISTEN, fd as usize, backlog as usize) }
}

/// Accept an incoming connection on a listening socket. Returns a new file
/// descriptor for the accepted connection or a negative errno.
pub fn accept(fd: i32, addr: *mut u8, addrlen: *mut u32) -> isize {
    unsafe { syscall3(SYS_ACCEPT, fd as usize, addr as usize, addrlen as usize) }
}

/// Set a socket option.
pub fn setsockopt(fd: i32, level: i32, optname: i32, optval: *const u8, optlen: u32) -> isize {
    unsafe {
        syscall5(
            SYS_SETSOCKOPT,
            fd as usize,
            level as usize,
            optname as usize,
            optval as usize,
            optlen as usize,
        )
    }
}

/// Reboot the system (requires appropriate privileges / capabilities).
pub fn reboot(magic1: u32, magic2: u32, cmd: u32) -> isize {
    unsafe {
        syscall4(
            SYS_REBOOT,
            magic1 as usize,
            magic2 as usize,
            cmd as usize,
            0, // arg (unused for restart / power-off)
        )
    }
}

/// High-resolution sleep. Suspends execution for at least the duration
/// specified by `req`. If interrupted by a signal and `rem` is non-null,
/// the remaining time is written there.
pub fn nanosleep(req: *const Timespec, rem: *mut Timespec) -> isize {
    unsafe { syscall2(SYS_NANOSLEEP, req as usize, rem as usize) }
}

/// Read the specified clock into `tp`.
pub fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> isize {
    unsafe { syscall2(SYS_CLOCK_GETTIME, clk_id as usize, tp as usize) }
}

/// Retrieve overall system statistics.
pub fn sysinfo(info: *mut SysInfo) -> isize {
    unsafe { syscall1(SYS_SYSINFO, info as usize) }
}

/// Return the PID of the calling process.
pub fn getpid() -> isize {
    unsafe { syscall0(SYS_GETPID) }
}

/// Perform a file-descriptor control operation.
pub fn fcntl(fd: i32, cmd: i32, arg: usize) -> isize {
    unsafe { syscall3(SYS_FCNTL, fd as usize, cmd as usize, arg) }
}

/// Poll a set of file descriptors with nanosecond timeout precision and an
/// optional signal mask.
pub fn ppoll(
    fds: *mut PollFd,
    nfds: usize,
    timeout: *const Timespec,
    sigmask: *const u8,
) -> isize {
    // The kernel ppoll signature on aarch64 takes a fifth argument: the size
    // of the signal mask (sigsetsize). When sigmask is null the size is
    // irrelevant, but we pass 0 to be explicit. When a real sigmask is
    // provided the caller should ensure it is 8 bytes (sizeof(sigset_t) on
    // aarch64 Linux).
    const SIGSET_SIZE: usize = 8; // sizeof(kernel sigset_t) on aarch64
    let ss = if sigmask.is_null() { 0 } else { SIGSET_SIZE };
    unsafe {
        syscall5(
            SYS_PPOLL,
            fds as usize,
            nfds,
            timeout as usize,
            sigmask as usize,
            ss,
        )
    }
}

/// Send a message on a socket, optionally to a specific destination address.
pub fn sendto(fd: i32, buf: &[u8], flags: i32, addr: *const u8, addrlen: u32) -> isize {
    unsafe {
        syscall6(
            SYS_SENDTO,
            fd as usize,
            buf.as_ptr() as usize,
            buf.len(),
            flags as usize,
            addr as usize,
            addrlen as usize,
        )
    }
}

/// Receive a message from a socket, optionally recording the source address.
pub fn recvfrom(
    fd: i32,
    buf: &mut [u8],
    flags: i32,
    addr: *mut u8,
    addrlen: *mut u32,
) -> isize {
    unsafe {
        syscall6(
            SYS_RECVFROM,
            fd as usize,
            buf.as_mut_ptr() as usize,
            buf.len(),
            flags as usize,
            addr as usize,
            addrlen as usize,
        )
    }
}
