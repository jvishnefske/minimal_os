//! Exercises the kernel's syscall surface from user mode and prints one line
//! per check. The last line is `selftest: N passed, 0 failed` when all is
//! well; the exit status is the number of failures.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, Ordering};

use mos_user::{AT_FDCWD, Args, clone_thread, nr, println, restore_rt, set_thread_pointer, sys, thread_pointer};

static PASSED: AtomicU32 = AtomicU32::new(0);
static FAILED: AtomicU32 = AtomicU32::new(0);

fn check(name: &str, ok: bool) {
    if ok {
        PASSED.fetch_add(1, Ordering::Relaxed);
        println!("ok   {name}");
    } else {
        FAILED.fetch_add(1, Ordering::Relaxed);
        println!("FAIL {name}");
    }
}

fn p(s: &[u8]) -> usize {
    s.as_ptr() as usize
}

fn now_ns() -> u64 {
    let mut ts = [0u64; 2];
    sys(nr::CLOCK_GETTIME, &[1, ts.as_mut_ptr() as usize]);
    ts[0] * 1_000_000_000 + ts[1]
}

fn mmap(len: usize) -> usize {
    // PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS
    sys(nr::MMAP, &[0, len, 3, 0x22, usize::MAX, 0]) as usize
}

fn wait(pid: isize) -> u32 {
    let mut status = 0u32;
    sys(nr::WAIT4, &[pid as usize, &raw mut status as usize, 0, 0]);
    status
}

fn fork() -> isize {
    sys(nr::CLONE, &[17, 0, 0, 0, 0])
}

static COUNTER: AtomicU32 = AtomicU32::new(0);
static CHILD_TID: AtomicU32 = AtomicU32::new(0);
static SIGNALS: AtomicU32 = AtomicU32::new(0);
static FAULT_ADDR: AtomicU32 = AtomicU32::new(0);

extern "C" fn thread_main(arg: *mut u8) -> ! {
    COUNTER.fetch_add(arg as u32, Ordering::SeqCst);
    // wake the parent in case it already waits on the counter
    sys(nr::FUTEX, &[&raw const COUNTER as usize, 1, 1]);
    loop {
        sys(nr::EXIT, &[0]);
    }
}

extern "C" fn on_signal(sig: i32, info: *const u32, _ctx: *const u8) {
    SIGNALS.fetch_add(sig as u32, Ordering::SeqCst);
    // SAFETY: the kernel passes a siginfo_t; si_addr is at offset 16.
    FAULT_ADDR.store(unsafe { *info.add(4) }, Ordering::SeqCst);
}

fn sigaction(sig: usize, handler: usize, flags: usize) -> isize {
    // struct sigaction { handler, flags, restorer, mask }; SA_RESTORER = 0x04000000
    let act = [handler, flags | 0x0400_0000, restore_rt as *const () as usize, 0];
    sys(nr::RT_SIGACTION, &[sig, act.as_ptr() as usize, 0, 8])
}

fn memory(args: &Args) {
    check("auxv page size", args.auxv(6) == Some(4096));
    check("auxv random", args.auxv(25).is_some_and(|p| p != 0));
    let a = mmap(3 * 4096);
    check("mmap", a != 0 && a.is_multiple_of(4096) && (a as isize) > 0);
    // SAFETY: `a` is a fresh private mapping of three pages.
    let mem = unsafe { core::slice::from_raw_parts_mut(a as *mut u8, 3 * 4096) };
    check("mmap zero filled", mem.iter().all(|&b| b == 0));
    mem[4095] = 7;
    mem[4096] = 9;
    check("mmap holds data", mem[4095] == 7 && mem[4096] == 9);
    check("mprotect", sys(nr::MPROTECT, &[a + 4096, 4096, 1]) == 0 && mem[4096] == 9);
    check("munmap", sys(nr::MUNMAP, &[a, 3 * 4096]) == 0);
    check("munmap of a bad range", sys(nr::MUNMAP, &[a + 1, 4096]) == -22);
    let brk = sys(nr::BRK, &[0]) as usize;
    let grown = sys(nr::BRK, &[brk + 8192]) as usize;
    // SAFETY: the break was just raised over this page.
    let heap_ok = grown == brk + 8192
        && unsafe {
            *(brk as *mut u8) = 1;
            *(brk as *const u8) == 1
        };
    check("brk", heap_ok);
    let mut block = [0usize; 4];
    check("thread pointer", set_thread_pointer(&mut block) == 0 && thread_pointer() == block.as_ptr() as usize);
}

fn time() {
    let t0 = now_ns();
    let req = [0u64, 5_000_000];
    let r = sys(nr::CLOCK_NANOSLEEP, &[1, 0, req.as_ptr() as usize, 0]);
    let dt = now_ns() - t0;
    check("clock_nanosleep", r == 0 && (5_000_000..2_000_000_000).contains(&dt));
    let mut ts = [0u64; 2];
    sys(nr::CLOCK_GETTIME, &[0, ts.as_mut_ptr() as usize]);
    // later than 2020-01-01
    check("realtime clock", ts[0] > 1_577_836_800);
    check("bad clock id", sys(nr::CLOCK_GETTIME, &[99, ts.as_mut_ptr() as usize]) == -22);
}

fn files() {
    check("mkdir", sys(nr::MKDIRAT, &[AT_FDCWD, p(b"/tmp/st\0"), 0o755]) == 0);
    check("mkdir again is EEXIST", sys(nr::MKDIRAT, &[AT_FDCWD, p(b"/tmp/st\0"), 0o755]) == -17);
    // O_CREAT|O_RDWR
    let fd = sys(nr::OPENAT, &[AT_FDCWD, p(b"/tmp/st/a\0"), 0o102, 0o644]);
    check("create", fd >= 3);
    check("write", sys(nr::WRITE, &[fd as usize, p(b"hello file"), 10]) == 10);
    sys(nr::CLOSE, &[fd as usize]);
    check("rename", sys(nr::RENAMEAT2, &[AT_FDCWD, p(b"/tmp/st/a\0"), AT_FDCWD, p(b"/tmp/st/b\0"), 0]) == 0);
    let fd = sys(nr::OPENAT, &[AT_FDCWD, p(b"/tmp/st/b\0"), 0, 0]);
    let mut buf = [0u8; 32];
    let n = sys(nr::READ, &[fd as usize, buf.as_mut_ptr() as usize, 32]);
    check("read back", n == 10 && &buf[..10] == b"hello file");
    check("read at end of file", sys(nr::READ, &[fd as usize, buf.as_mut_ptr() as usize, 32]) == 0);
    sys(nr::CLOSE, &[fd as usize]);
    check("read on a closed fd", sys(nr::READ, &[fd as usize, buf.as_mut_ptr() as usize, 32]) == -9);
    let mut st = [0u8; 144];
    let r = sys(nr::NEWFSTATAT, &[AT_FDCWD, p(b"/tmp/st/b\0"), st.as_mut_ptr() as usize, 0]);
    check("stat size", r == 0 && st[48] == 10);
    // O_DIRECTORY differs by architecture
    let odir = if cfg!(target_arch = "x86_64") { 0o200000 } else { 0o40000 };
    let dfd = sys(nr::OPENAT, &[AT_FDCWD, p(b"/tmp/st\0"), odir, 0]);
    let mut ents = [0u8; 256];
    let n = sys(nr::GETDENTS64, &[dfd as usize, ents.as_mut_ptr() as usize, 256]);
    // three records: ".", "..", "b"; the name starts at offset 19 of a record
    let mut names = 0;
    let mut off = 0;
    let mut saw_b = false;
    while n > 0 && off < n as usize {
        let reclen = u16::from_le_bytes([ents[off + 16], ents[off + 17]]) as usize;
        saw_b |= ents[off + 19] == b'b' && ents[off + 20] == 0;
        names += 1;
        off += reclen;
    }
    check("getdents64", names == 3 && saw_b);
    sys(nr::CLOSE, &[dfd as usize]);
    check("open of a missing file", sys(nr::OPENAT, &[AT_FDCWD, p(b"/tmp/st/none\0"), 0, 0]) == -2);
    check("rmdir of a non-empty directory", sys(nr::UNLINKAT, &[AT_FDCWD, p(b"/tmp/st\0"), 0x200]) == -39);
    check("unlink", sys(nr::UNLINKAT, &[AT_FDCWD, p(b"/tmp/st/b\0"), 0]) == 0);
    check("rmdir", sys(nr::UNLINKAT, &[AT_FDCWD, p(b"/tmp/st\0"), 0x200]) == 0);
    let fd = sys(nr::OPENAT, &[AT_FDCWD, p(b"/proc/self/maps\0"), 0, 0]);
    let mut maps = [0u8; 2048];
    let n = sys(nr::READ, &[fd as usize, maps.as_mut_ptr() as usize, 2048]).max(0) as usize;
    check("/proc/self/maps", maps[..n].windows(7).any(|w| w == b"[stack]"));
    sys(nr::CLOSE, &[fd as usize]);
    let fd = sys(nr::OPENAT, &[AT_FDCWD, p(b"/dev/null\0"), 1, 0]);
    check("/dev/null", sys(nr::WRITE, &[fd as usize, p(b"x"), 1]) == 1);
    sys(nr::CLOSE, &[fd as usize]);
    let mut fds = [0u32; 2];
    check("pipe2", sys(nr::PIPE2, &[fds.as_mut_ptr() as usize, 0]) == 0);
    sys(nr::WRITE, &[fds[1] as usize, p(b"ping"), 4]);
    let n = sys(nr::READ, &[fds[0] as usize, buf.as_mut_ptr() as usize, 32]);
    check("pipe round trip", n == 4 && &buf[..4] == b"ping");
    sys(nr::CLOSE, &[fds[1] as usize]);
    check("pipe end of file", sys(nr::READ, &[fds[0] as usize, buf.as_mut_ptr() as usize, 32]) == 0);
    check("bad user pointer is EFAULT", sys(nr::WRITE, &[1, 0x10, 4]) == -14);
}

fn threads_and_processes() {
    // a thread: shares memory, announces its exit through CLONE_CHILD_CLEARTID
    let stack = mmap(64 * 1024);
    let top = (stack + 64 * 1024 - 16) as *mut usize;
    // SAFETY: the two words are inside the stack mapping just created.
    unsafe {
        *top = thread_main as extern "C" fn(*mut u8) -> ! as usize;
        *top.add(1) = 5;
    }
    // CLONE_VM|FS|FILES|SIGHAND|THREAD|SYSVSEM|PARENT_SETTID|CHILD_CLEARTID
    let flags = 0x100 | 0x200 | 0x400 | 0x800 | 0x10000 | 0x40000 | 0x10_0000 | 0x20_0000;
    let tid_ptr = CHILD_TID.as_ptr();
    // SAFETY: the stack holds the entry and its argument, as clone_thread requires.
    let tid = unsafe { clone_thread(flags, top, tid_ptr, tid_ptr, 0) };
    check("clone thread", tid > 0);
    // join: the kernel zeroes the tid word and wakes the futex when the thread exits
    loop {
        let t = CHILD_TID.load(Ordering::SeqCst);
        if t == 0 {
            break;
        }
        sys(nr::FUTEX, &[tid_ptr as usize, 0, t as usize, 0]);
    }
    check("thread ran and was joined", COUNTER.load(Ordering::SeqCst) == 5);
    check("futex wait with a stale value", sys(nr::FUTEX, &[&raw const COUNTER as usize, 0, 77, 0]) == -11);
    let timeout = [0u64, 2_000_000];
    check("futex wait times out", sys(nr::FUTEX, &[&raw const COUNTER as usize, 0, 5, timeout.as_ptr() as usize]) == -110);

    // a process: separate memory, exit status through wait4
    let pid = fork();
    if pid == 0 {
        COUNTER.store(1000, Ordering::SeqCst);
        mos_user::exit(42);
    }
    check("fork and wait4", pid > 0 && wait(pid) == 42 << 8);
    check("fork copies memory", COUNTER.load(Ordering::SeqCst) == 5);
    check("wait4 without children", wait(-1) == 0 && sys(nr::WAIT4, &[usize::MAX, 0, 0, 0]) == -10);

    // execve of another program
    let pid = fork();
    if pid == 0 {
        let argv = [p(b"/bin/hello\0"), p(b"from-selftest\0"), 0];
        let envp = [0usize];
        let e = sys(nr::EXECVE, &[argv[0], argv.as_ptr() as usize, envp.as_ptr() as usize]);
        mos_user::exit(100 + (-e) as i32);
    }
    check("execve", wait(pid) == 0);
    let pid = fork();
    if pid == 0 {
        let argv = [p(b"/nonexistent\0"), 0];
        let e = sys(nr::EXECVE, &[argv[0], argv.as_ptr() as usize, 0]);
        mos_user::exit(100 + (-e) as i32);
    }
    check("execve of a missing file is ENOENT", wait(pid) == 102 << 8);
}

fn signals() {
    // SA_SIGINFO = 4
    check("rt_sigaction", sigaction(10, on_signal as *const () as usize, 4) == 0);
    let me = sys(nr::GETPID, &[]);
    check("kill self", sys(nr::KILL, &[me as usize, 10]) == 0);
    check("handler ran and returned", SIGNALS.load(Ordering::SeqCst) == 10);
    // a child that dereferences a bad pointer dies of SIGSEGV
    let pid = fork();
    if pid == 0 {
        // SAFETY: deliberately not: this must fault.
        unsafe { core::ptr::write_volatile(0x10 as *mut u8, 1) };
        mos_user::exit(0);
    }
    check("SIGSEGV kills by default", wait(pid) & 0x7f == 11);
    // ... unless it has a handler, which sees the faulting address
    let pid = fork();
    if pid == 0 {
        sigaction(11, segv_exit as *const () as usize, 4);
        // SAFETY: deliberately faults; the handler exits.
        unsafe { core::ptr::write_volatile(0x1230 as *mut u8, 1) };
        mos_user::exit(1);
    }
    check("SIGSEGV handler gets si_addr", wait(pid) == 77 << 8);
    check("kill of a missing process is ESRCH", sys(nr::KILL, &[9999, 0]) == -3);
}

fn preemption() {
    // A child that never makes a syscall: only the timer interrupt can take
    // the CPU away from it and let this process sleep, wake and kill it.
    let pid = fork();
    if pid == 0 {
        loop {
            core::hint::spin_loop();
        }
    }
    let t0 = now_ns();
    let req = [0u64, 30_000_000];
    sys(nr::CLOCK_NANOSLEEP, &[1, 0, req.as_ptr() as usize, 0]);
    let slept = now_ns() - t0;
    let killed = sys(nr::KILL, &[pid as usize, 9]) == 0;
    check("a spinning process is preempted", killed && wait(pid) & 0x7f == 9 && (30_000_000..2_000_000_000).contains(&slept));
}

extern "C" fn segv_exit(sig: i32, info: *const u64, _ctx: *const u8) {
    // SAFETY: si_addr is the third quadword of siginfo_t.
    let addr = unsafe { *info.add(2) };
    mos_user::exit(if sig == 11 && addr == 0x1230 { 77 } else { 1 });
}

fn misc() {
    let mut uts = [0u8; 390];
    check("uname", sys(nr::UNAME, &[uts.as_mut_ptr() as usize]) == 0 && &uts[..6] == b"Linux\0");
    let mut rnd = [0u8; 16];
    check("getrandom", sys(nr::GETRANDOM, &[rnd.as_mut_ptr() as usize, 16, 0]) == 16 && rnd != [0u8; 16]);
    check("unknown syscall is ENOSYS", sys(9999, &[]) == -38);
}

#[unsafe(no_mangle)]
fn mos_main(args: &Args) -> i32 {
    println!("selftest: start");
    memory(args);
    time();
    files();
    threads_and_processes();
    signals();
    preemption();
    misc();
    let failed = FAILED.load(Ordering::Relaxed);
    println!("selftest: {} passed, {failed} failed", PASSED.load(Ordering::Relaxed));
    failed as i32
}
