//! A tiny freestanding runtime for the in-tree test programs: process entry,
//! raw Linux syscalls for x86_64 and aarch64, and formatted output.
//!
//! These programs exist so the kernel's own tests need nothing from outside
//! the repository. They use the same ABI as any static Linux executable.

#![no_std]

use core::arch::{asm, naked_asm};
use core::fmt::Write;

/// Syscall numbers.
#[cfg(target_arch = "x86_64")]
#[allow(missing_docs)]
pub mod nr {
    pub const READ: usize = 0;
    pub const WRITE: usize = 1;
    pub const CLOSE: usize = 3;
    pub const LSEEK: usize = 8;
    pub const MMAP: usize = 9;
    pub const MPROTECT: usize = 10;
    pub const MUNMAP: usize = 11;
    pub const BRK: usize = 12;
    pub const RT_SIGACTION: usize = 13;
    pub const RT_SIGRETURN: usize = 15;
    pub const IOCTL: usize = 16;
    pub const PREAD64: usize = 17;
    pub const PWRITE64: usize = 18;
    pub const NANOSLEEP: usize = 35;
    pub const GETPID: usize = 39;
    pub const CLONE: usize = 56;
    pub const EXECVE: usize = 59;
    pub const EXIT: usize = 60;
    pub const WAIT4: usize = 61;
    pub const KILL: usize = 62;
    pub const UNAME: usize = 63;
    pub const FSYNC: usize = 74;
    pub const GETDENTS64: usize = 217;
    pub const FUTEX: usize = 202;
    pub const CLOCK_GETTIME: usize = 228;
    pub const CLOCK_NANOSLEEP: usize = 230;
    pub const EXIT_GROUP: usize = 231;
    pub const OPENAT: usize = 257;
    pub const MKDIRAT: usize = 258;
    pub const UNLINKAT: usize = 263;
    pub const RENAMEAT2: usize = 316;
    pub const NEWFSTATAT: usize = 262;
    pub const DUP3: usize = 292;
    pub const PIPE2: usize = 293;
    pub const GETRANDOM: usize = 318;
    pub const ARCH_PRCTL: usize = 158;
    pub const REBOOT: usize = 169;
    pub const EPOLL_CTL: usize = 233;
    pub const PPOLL: usize = 271;
    pub const EPOLL_PWAIT: usize = 281;
    pub const EPOLL_CREATE1: usize = 291;
}

/// Syscall numbers.
#[cfg(target_arch = "aarch64")]
#[allow(missing_docs)]
pub mod nr {
    pub const READ: usize = 63;
    pub const WRITE: usize = 64;
    pub const CLOSE: usize = 57;
    pub const LSEEK: usize = 62;
    pub const IOCTL: usize = 29;
    pub const PREAD64: usize = 67;
    pub const PWRITE64: usize = 68;
    pub const FSYNC: usize = 82;
    pub const NANOSLEEP: usize = 101;
    pub const MMAP: usize = 222;
    pub const MPROTECT: usize = 226;
    pub const MUNMAP: usize = 215;
    pub const BRK: usize = 214;
    pub const RT_SIGACTION: usize = 134;
    pub const RT_SIGRETURN: usize = 139;
    pub const GETPID: usize = 172;
    pub const CLONE: usize = 220;
    pub const EXECVE: usize = 221;
    pub const EXIT: usize = 93;
    pub const WAIT4: usize = 260;
    pub const KILL: usize = 129;
    pub const UNAME: usize = 160;
    pub const GETDENTS64: usize = 61;
    pub const FUTEX: usize = 98;
    pub const CLOCK_GETTIME: usize = 113;
    pub const CLOCK_NANOSLEEP: usize = 115;
    pub const EXIT_GROUP: usize = 94;
    pub const OPENAT: usize = 56;
    pub const MKDIRAT: usize = 34;
    pub const UNLINKAT: usize = 35;
    pub const RENAMEAT2: usize = 276;
    pub const NEWFSTATAT: usize = 79;
    pub const DUP3: usize = 24;
    pub const PIPE2: usize = 59;
    pub const GETRANDOM: usize = 278;
    pub const REBOOT: usize = 142;
    pub const EPOLL_CREATE1: usize = 20;
    pub const EPOLL_CTL: usize = 21;
    pub const EPOLL_PWAIT: usize = 22;
    pub const PPOLL: usize = 73;
}

/// `AT_FDCWD`.
pub const AT_FDCWD: usize = -100isize as usize;

/// A raw syscall. Returns the kernel's value: `-errno` on failure.
///
/// # Safety
/// The arguments must be valid for syscall `n`.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub unsafe fn syscall(n: usize, a: [usize; 6]) -> isize {
    let ret: isize;
    // SAFETY: the Linux x86_64 syscall convention; rcx and r11 are clobbered.
    unsafe {
        asm!("syscall", inlateout("rax") n => ret, in("rdi") a[0], in("rsi") a[1], in("rdx") a[2], in("r10") a[3], in("r8") a[4], in("r9") a[5],
            lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    ret
}

/// A raw syscall. Returns the kernel's value: `-errno` on failure.
///
/// # Safety
/// The arguments must be valid for syscall `n`.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
pub unsafe fn syscall(n: usize, a: [usize; 6]) -> isize {
    let ret: isize;
    // SAFETY: the Linux aarch64 syscall convention.
    unsafe {
        asm!("svc 0", in("x8") n, inlateout("x0") a[0] => ret, in("x1") a[1], in("x2") a[2], in("x3") a[3], in("x4") a[4], in("x5") a[5], options(nostack));
    }
    ret
}

/// A syscall whose arguments are plain integers or pointers the caller has
/// checked: every call site in these test programs passes buffers it owns.
pub fn sys(n: usize, a: &[usize]) -> isize {
    let mut args = [0usize; 6];
    args[..a.len()].copy_from_slice(a);
    // SAFETY: see above; the test programs pass valid buffers and lengths.
    unsafe { syscall(n, args) }
}

/// Write all of `b` to `fd`.
pub fn write_all(fd: usize, mut b: &[u8]) {
    while !b.is_empty() {
        let n = sys(nr::WRITE, &[fd, b.as_ptr() as usize, b.len()]);
        if n <= 0 {
            return;
        }
        b = &b[n as usize..];
    }
}

/// Standard output as a `fmt::Write` (line buffered on the stack).
pub struct Out(pub usize);

impl Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        write_all(self.0, s.as_bytes());
        Ok(())
    }
}

/// Print to standard output.
#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        let mut line = $crate::Line::new();
        let _ = writeln!(line, $($arg)*);
        line.flush(1);
    }};
}

/// A line assembled in memory so it reaches the console in one write.
pub struct Line {
    buf: [u8; 512],
    len: usize,
}

impl Line {
    /// An empty line.
    pub const fn new() -> Self {
        Line { buf: [0; 512], len: 0 }
    }
    /// Write the line to `fd`.
    pub fn flush(&self, fd: usize) {
        write_all(fd, &self.buf[..self.len]);
    }
}

impl Default for Line {
    fn default() -> Self {
        Self::new()
    }
}

impl Write for Line {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

/// Terminate the process.
pub fn exit(code: i32) -> ! {
    sys(nr::EXIT_GROUP, &[code as usize]);
    loop {
        sys(nr::EXIT, &[code as usize]);
    }
}

/// What the kernel left on the initial stack.
pub struct Args {
    /// number of arguments
    pub argc: usize,
    /// `argv[0..argc]`, then a null pointer
    pub argv: *const *const u8,
    /// the environment, null terminated
    pub envp: *const *const u8,
    /// the auxiliary vector: `(key, value)` pairs ending with key 0
    pub auxv: *const usize,
}

/// The bytes of a NUL-terminated string.
///
/// # Safety
/// `p` must point to a NUL-terminated string that outlives `'a`.
pub unsafe fn cstr<'a>(p: *const u8) -> &'a [u8] {
    let mut n = 0;
    // SAFETY: the caller guarantees a terminator.
    unsafe {
        while *p.add(n) != 0 {
            n += 1;
        }
        core::slice::from_raw_parts(p, n)
    }
}

impl Args {
    /// Argument `i`.
    pub fn arg(&self, i: usize) -> Option<&[u8]> {
        // SAFETY: the kernel put argc valid strings at argv.
        (i < self.argc).then(|| unsafe { cstr(*self.argv.add(i)) })
    }

    /// The value of auxiliary vector entry `key`.
    pub fn auxv(&self, key: usize) -> Option<usize> {
        let mut p = self.auxv;
        // SAFETY: the kernel terminates the vector with a zero key.
        unsafe {
            while *p != 0 {
                if *p == key {
                    return Some(*p.add(1));
                }
                p = p.add(2);
            }
        }
        None
    }
}

unsafe extern "Rust" {
    /// The program's entry, defined by each binary.
    fn mos_main(args: &Args) -> i32;
}

/// Called by `_start` with the initial stack pointer.
unsafe extern "C" fn start_rust(sp: *const usize) -> ! {
    // SAFETY: the kernel leaves argc, argv[], 0, envp[], 0, auxv at sp.
    let args = unsafe {
        let argc = *sp;
        let argv = sp.add(1) as *const *const u8;
        let envp = argv.add(argc + 1);
        let mut p = envp;
        while !(*p).is_null() {
            p = p.add(1);
        }
        Args { argc, argv, envp, auxv: p.add(1) as *const usize }
    };
    // SAFETY: every binary of this crate defines `mos_main`.
    exit(unsafe { mos_main(&args) })
}

/// Process entry point.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
#[unsafe(no_mangle)]
unsafe extern "C" fn _start() -> ! {
    naked_asm!("xor ebp, ebp", "mov rdi, rsp", "and rsp, -16", "call {start}", "ud2", start = sym start_rust)
}

/// Process entry point.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
#[unsafe(no_mangle)]
unsafe extern "C" fn _start() -> ! {
    naked_asm!("mov x29, xzr", "mov x30, xzr", "mov x0, sp", "bl {start}", "brk #1", start = sym start_rust)
}

/// `clone(flags, stack, ptid, ctid, tls)`: in the child, pops `entry` and
/// `arg` off the new stack and calls `entry(arg)`, which must not return.
///
/// The parameters, in order, are `flags: usize`, `stack: *mut usize`,
/// `ptid: *mut u32`, `ctid: *mut u32` and `tls: usize`. They have no Rust
/// bindings: the body is assembly that reads them from the argument
/// registers, so a name would be a variable nothing uses.
///
/// # Safety
/// `stack` must point to a mapped stack holding `entry, arg` at its top.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
pub unsafe extern "C" fn clone_thread(_: usize, _: *mut usize, _: *mut u32, _: *mut u32, _: usize) -> isize {
    naked_asm!(
        "mov r10, rcx", "mov eax, {nr}", "syscall", "test rax, rax", "jnz 2f", "xor ebp, ebp", "pop rax", "pop rdi", "and rsp, -16", "call rax", "ud2", "2:",
        "ret",
        nr = const nr::CLONE,
    )
}

/// `clone(flags, stack, ptid, ctid, tls)`: in the child, pops `entry` and
/// `arg` off the new stack and calls `entry(arg)`, which must not return.
///
/// The parameters, in order, are `flags: usize`, `stack: *mut usize`,
/// `ptid: *mut u32`, `ctid: *mut u32` and `tls: usize`. They have no Rust
/// bindings: the body is assembly that reads them from the argument
/// registers, so a name would be a variable nothing uses.
///
/// # Safety
/// `stack` must point to a mapped stack holding `entry, arg` at its top.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
pub unsafe extern "C" fn clone_thread(_: usize, _: *mut usize, _: *mut u32, _: *mut u32, _: usize) -> isize {
    // the kernel's argument order here is (flags, stack, ptid, tls, ctid)
    naked_asm!(
        "mov x5, x3", "mov x3, x4", "mov x4, x5", "mov x8, #{nr}", "svc 0", "cbnz x0, 2f", "ldp x1, x0, [sp], #16", "mov x29, xzr", "mov x30, xzr", "blr x1",
        "brk #1", "2:", "ret",
        nr = const nr::CLONE,
    )
}

/// The return path of a signal handler (`sa_restorer`).
///
/// # Safety
/// Only the kernel's signal frame makes this meaningful: it must be reached
/// by returning from a signal handler, never called.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
pub unsafe extern "C" fn restore_rt() -> ! {
    naked_asm!("mov eax, {nr}", "syscall", "ud2", nr = const nr::RT_SIGRETURN)
}

/// The return path of a signal handler (`sa_restorer`).
///
/// # Safety
/// Only the kernel's signal frame makes this meaningful: it must be reached
/// by returning from a signal handler, never called.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
pub unsafe extern "C" fn restore_rt() -> ! {
    naked_asm!("mov x8, #{nr}", "svc 0", "brk #1", nr = const nr::RT_SIGRETURN)
}

/// The thread pointer (FS base / `TPIDR_EL0`).
pub fn thread_pointer() -> usize {
    let tp: usize;
    // SAFETY: reads the thread pointer register; on x86_64 the word at the
    // thread pointer holds its own address once `set_thread_pointer` ran.
    unsafe {
        #[cfg(target_arch = "x86_64")]
        asm!("mov {}, qword ptr fs:[0]", out(reg) tp, options(nostack, readonly, preserves_flags));
        #[cfg(target_arch = "aarch64")]
        asm!("mrs {}, tpidr_el0", out(reg) tp, options(nostack, nomem, preserves_flags));
    }
    tp
}

/// Point the thread pointer at `block`, whose first word is set to its own
/// address.
pub fn set_thread_pointer(block: &mut [usize; 4]) -> isize {
    let tp = block.as_mut_ptr() as usize;
    block[0] = tp;
    #[cfg(target_arch = "x86_64")]
    {
        sys(nr::ARCH_PRCTL, &[0x1002, tp])
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: EL0 may write its own thread pointer register.
        unsafe { asm!("msr tpidr_el0, {}", in(reg) tp, options(nostack, nomem, preserves_flags)) };
        0
    }
}

/// Read the file at `path` into `buf` and return the part that was filled:
/// the whole file if it fits, else its first `buf.len()` bytes. `Err` holds
/// the errno of a failed open.
pub fn read_file<'a>(path: &core::ffi::CStr, buf: &'a mut [u8]) -> Result<&'a [u8], isize> {
    let fd = sys(nr::OPENAT, &[AT_FDCWD, path.as_ptr() as usize, 0, 0]);
    if fd < 0 {
        return Err(-fd);
    }
    let mut len = 0;
    while len < buf.len() {
        let n = sys(nr::READ, &[fd as usize, buf[len..].as_mut_ptr() as usize, buf.len() - len]);
        if n <= 0 {
            break;
        }
        len += n as usize;
    }
    sys(nr::CLOSE, &[fd as usize]);
    Ok(&buf[..len])
}

/// The text of `/proc/interrupts`, read into `buf` (see [`read_file`]); pass
/// it to [`irq_count`]. The test programs give it 2048 bytes, several times
/// the size of the table.
pub fn proc_interrupts(buf: &mut [u8]) -> Result<&[u8], isize> {
    read_file(c"/proc/interrupts", buf)
}

/// The count and the name of one `/proc/interrupts` row, `None` for a line
/// that is not a row (the `CPU0` heading). A row is `LABEL: COUNT  NAME`
/// (the totals, whose names may be several words: `uart bytes received`) or
/// `LABEL: COUNT  TRIGGER  NAME` (an interrupt line, where TRIGGER is `edge`
/// or `level`). The trigger is not part of the name: a first word `edge` or
/// `level` is dropped when more follows it, so that a row is found by the
/// same name whether or not the kernel prints the trigger column.
fn irq_row(row: &[u8]) -> Option<(u64, &[u8])> {
    let colon = row.iter().position(|&b| b == b':')?;
    let rest = row[colon + 1..].trim_ascii_start();
    let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let count = rest[..digits].iter().fold(0u64, |n, &b| n * 10 + (b - b'0') as u64);
    let name = rest[digits..].trim_ascii();
    let untriggered = [b"edge".as_slice(), b"level"].iter().find_map(|trigger| name.strip_prefix(*trigger)).filter(|more| more.first() == Some(&b' '));
    Some((count, untriggered.map_or(name, <[u8]>::trim_ascii_start)))
}

/// The count on the row of `/proc/interrupts` whose name is exactly `name`
/// (`timer`, `uart`, `virtio0`, `spurious`, `uart bytes received`, ...), in
/// the file's contents `text`. `None` if no row has that name; the last one
/// if several do. Rows with and without the `edge`/`level` trigger column
/// are both understood.
pub fn irq_count(text: &[u8], name: &[u8]) -> Option<u64> {
    text.rsplit(|&b| b == b'\n').filter_map(irq_row).find(|&(_, row_name)| row_name == name).map(|(count, _)| count)
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let mut line = Line::new();
    let _ = writeln!(line, "user panic: {info}");
    line.flush(2);
    exit(101)
}
