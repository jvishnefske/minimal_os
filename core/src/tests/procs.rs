//! Processes, threads, memory, futexes and time.

use super::*;

const AT: u64 = abi::AT_FDCWD as u64;

fn identity_and_limits<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    assert_eq!(sim.sys(1, Sys::Getpid, &[]), 1);
    assert_eq!(sim.sys(1, Sys::Gettid, &[]), 1);
    assert_eq!(sim.sys(1, Sys::Getppid, &[]), 0);
    for s in [Sys::Getuid, Sys::Geteuid, Sys::Getgid, Sys::Getegid] {
        assert_eq!(sim.sys(1, s, &[]), 0, "{}", s.name());
    }
    let ids = sim.alloc(1, 12);
    assert_eq!(sim.sys(1, Sys::Getresuid, &[ids, ids + 4, ids + 8]), 0);
    assert_eq!(sim.get(1, ids, 12), [0; 12]);
    assert_eq!(sim.sys(1, Sys::Getpgid, &[0]), 1);
    assert_eq!(sim.sys(1, Sys::Getsid, &[0]), 1);
    assert_eq!(sim.sys(1, Sys::Getsid, &[999]), err(Errno::ESRCH));
    assert_eq!(sim.sys(1, Sys::Setsid, &[]), err(Errno::EPERM), "already a group leader");
    let child = sim.fork(1);
    assert_eq!(sim.sys(child, Sys::Getppid, &[]), 1);
    assert_eq!(sim.sys(child, Sys::Getpgid, &[0]), 1, "inherited");
    assert_eq!(sim.sys(child, Sys::Setsid, &[]), child as i64);
    assert_eq!(sim.sys(child, Sys::Getsid, &[0]), child as i64);
    assert_eq!(sim.sys(1, Sys::Setpgid, &[999, 0]), err(Errno::ESRCH));
    // uname: six fields of 65 bytes
    let uts = sim.alloc(1, 400);
    assert_eq!(sim.sys(1, Sys::Uname, &[uts]), 0);
    let raw = sim.get(1, uts, 390);
    let field = |i: usize| String::from_utf8_lossy(raw[i * 65..(i + 1) * 65].split(|&b| b == 0).next().unwrap()).into_owned();
    assert_eq!((field(0), field(1)), ("Linux".into(), "mos".into()));
    assert_eq!(field(4), if F::ARCH == Arch::X86_64 { "x86_64" } else { "aarch64" });
    let name = sim.put(1, b"box");
    assert_eq!(sim.sys(1, Sys::Sethostname, &[name, 3]), 0);
    assert_eq!(sim.sys(1, Sys::Uname, &[uts]), 0);
    assert_eq!(sim.get(1, uts + 65, 4), b"box\0");
    // resource limits: readable, not settable
    let lim = sim.alloc(1, 16);
    assert_eq!(sim.sys(1, Sys::Prlimit64, &[0, 3, 0, lim]), 0);
    assert_eq!(sim.u64_at(1, lim), 8 << 20, "RLIMIT_STACK");
    assert_eq!(sim.sys(1, Sys::Prlimit64, &[0, 7, 0, lim]), 0);
    assert!(sim.u64_at(1, lim) >= 1024, "RLIMIT_NOFILE");
    assert_eq!(sim.sys(1, Sys::Prlimit64, &[0, 3, lim, 0]), err(Errno::EPERM));
    // scheduling: one CPU
    let mask = sim.alloc(1, 8);
    assert_eq!(sim.sys(1, Sys::SchedGetaffinity, &[0, 8, mask]), 8);
    assert_eq!(sim.u64_at(1, mask), 1);
    assert_eq!(sim.sys(1, Sys::SchedSetaffinity, &[0, 8, mask]), 0);
    assert_eq!(sim.sys(1, Sys::SchedYield, &[]), 0);
    let info = sim.alloc(1, 128);
    assert_eq!(sim.sys(1, Sys::Sysinfo, &[info]), 0);
    assert!(sim.u64_at(1, info + 32) > 0, "totalram");
    // thread names
    let n = sim.s(1, "worker-with-a-long-name");
    assert_eq!(sim.sys(1, Sys::Prctl, &[abi::PR_SET_NAME, n]), 0);
    let out = sim.alloc(1, 16);
    assert_eq!(sim.sys(1, Sys::Prctl, &[abi::PR_GET_NAME, out]), 0);
    assert_eq!(sim.get(1, out, 16), b"worker-with-a-l\0");
    assert_eq!(sim.sys(1, Sys::Prctl, &[12345]), err(Errno::EINVAL));
    let rnd = sim.alloc(1, 32);
    assert_eq!(sim.sys(1, Sys::Getrandom, &[rnd, 32, 0]), 32);
    assert_ne!(sim.get(1, rnd, 32), [0; 32]);
    assert_eq!(sim.sys(1, Sys::Getrandom, &[0x10, 8, 0]), err(Errno::EFAULT));
}

fn unknown_syscalls_are_enosys_and_logged_once<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    assert_eq!(sim.raw_sys(1, 9999, &[1, 2, 3]), Some(err(Errno::ENOSYS)));
    assert_eq!(sim.raw_sys(1, 9999, &[4, 5, 6]), Some(err(Errno::ENOSYS)));
    let log = sim.console();
    assert_eq!(log.matches("unimplemented syscall 9999 (?) args 0x1 0x2 0x3").count(), 1, "{log}");
    assert_eq!(log.matches("unimplemented syscall 9999").count(), 1);
    // known by name, not implemented
    assert_eq!(sim.sys(1, Sys::MemfdCreate, &[0, 0]), err(Errno::ENOSYS));
    assert!(sim.console().contains("(memfd_create)"));
    // the trace option logs every call
    let mut sim = Sim::<F>::boot_with("init=/bin/init mos.trace=1");
    sim.sys(1, Sys::Getpid, &[]);
    assert!(sim.console().contains("1: getpid("), "{}", sim.console());
}

fn memory_mappings<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let rw = 3;
    let anon = abi::MAP_PRIVATE | abi::MAP_ANONYMOUS;
    let a = sim.sys(1, Sys::Mmap, &[0, 0x3000, rw, anon, u64::MAX, 0]) as u64;
    assert!(a > 0x1000 && a.is_multiple_of(4096) && (a as i64) > 0);
    assert_eq!(sim.get(1, a, 16), [0; 16], "zero filled on demand");
    sim.k.uwrite(1, a + 0x1ffc, b"12345678").unwrap();
    assert_eq!(sim.get(1, a + 0x1ffc, 8), b"12345678", "across a page boundary");
    // a hint, MAP_FIXED over an existing mapping, and MAP_FIXED_NOREPLACE
    let fixed = sim.sys(1, Sys::Mmap, &[a + 0x1000, 0x1000, rw, anon | abi::MAP_FIXED, u64::MAX, 0]) as u64;
    assert_eq!(fixed, a + 0x1000);
    assert_eq!(sim.get(1, a + 0x1ffc, 8), b"\0\0\0\x005678", "the replaced page is fresh");
    assert_eq!(sim.sys(1, Sys::Mmap, &[a, 0x1000, rw, anon | abi::MAP_FIXED_NOREPLACE, u64::MAX, 0]), err(Errno::EEXIST));
    // a read-only page refuses kernel writes on the user's behalf: EFAULT
    assert_eq!(sim.sys(1, Sys::Mprotect, &[a, 0x1000, 1]), 0);
    let fd = sim.open(1, "/etc/motd", 0, 0) as u64;
    assert_eq!(sim.sys(1, Sys::Read, &[fd, a, 4]), err(Errno::EFAULT));
    assert_eq!(sim.sys(1, Sys::Mprotect, &[a, 0x1000, 3]), 0);
    assert_eq!(sim.sys(1, Sys::Read, &[fd, a, 4]), 4);
    assert_eq!(sim.sys(1, Sys::Mprotect, &[a + 1, 0x1000, 3]), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::Mprotect, &[0x7000_0000_0000, 0x1000, 3]), err(Errno::ENOMEM));
    // file mappings: private, read from the file, zero past its end
    let m = sim.sys(1, Sys::Mmap, &[0, 0x2000, 1, abi::MAP_PRIVATE, fd, 0]) as u64;
    assert_eq!(sim.get(1, m, 13), b"hello, world\n");
    assert_eq!(sim.get(1, m + 13, 3), [0; 3]);
    assert_eq!(sim.sys(1, Sys::Mmap, &[0, 0x1000, 3, abi::MAP_SHARED, fd, 0]), err(Errno::ENODEV), "no shared writable file mappings");
    assert_eq!(sim.sys(1, Sys::Mmap, &[0, 0x1000, 1, abi::MAP_PRIVATE, 99, 0]), err(Errno::EBADF));
    assert_eq!(sim.sys(1, Sys::Mmap, &[0, 0, rw, anon, u64::MAX, 0]), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::Mmap, &[0, 0x1000, rw, abi::MAP_ANONYMOUS, u64::MAX, 0]), err(Errno::EINVAL), "neither private nor shared");
    // munmap, also of a part
    assert_eq!(sim.sys(1, Sys::Munmap, &[a + 0x1000, 0x1000]), 0);
    assert!(sim.k.uread(1, a + 0x1000, 1).is_err());
    assert_eq!(sim.get(1, a + 0x2000, 1), b"5", "the neighbour is untouched");
    assert_eq!(sim.sys(1, Sys::Munmap, &[a + 1, 0x1000]), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::Munmap, &[a, 0]), err(Errno::EINVAL));
    // mremap grows by moving
    sim.k.uwrite(1, a + 0x2000, b"keep").unwrap();
    let moved = sim.sys(1, Sys::Mremap, &[a + 0x2000, 0x1000, 0x4000, abi::MREMAP_MAYMOVE]) as u64;
    assert!((moved as i64) > 0);
    assert_eq!(sim.get(1, moved, 4), b"keep");
    assert_eq!(sim.sys(1, Sys::Mremap, &[moved, 0x4000, 0x8000, 2]), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::Madvise, &[moved, 0x1000, abi::MADV_DONTNEED]), 0);
    assert_eq!(sim.get(1, moved, 4), [0; 4], "MADV_DONTNEED drops anonymous pages");
    // brk
    let brk = sim.sys(1, Sys::Brk, &[0]) as u64;
    assert_eq!(brk, DATA + DATA_LEN);
    assert_eq!(sim.sys(1, Sys::Brk, &[brk + 0x2345]) as u64, brk + 0x2345);
    sim.k.uwrite(1, brk + 0x2000, b"heap").unwrap();
    assert_eq!(sim.sys(1, Sys::Brk, &[brk]) as u64, brk);
    assert!(sim.k.uread(1, brk + 0x2000, 1).is_err());
    assert_eq!(sim.sys(1, Sys::Brk, &[0x1000]) as u64, brk, "below the start: unchanged");
}

fn page_faults_populate_or_kill<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let child = sim.fork(1);
    // a fault on a mapped page is resolved and the thread continues
    let t = sim.k.threads.get_mut(&child).unwrap();
    t.frame.set_page_fault(DATA + 0x4000, true);
    sim.k.handle_trap(child);
    sim.pump();
    assert_eq!(sim.state(child), Some(State::Running));
    assert!(sim.k.space_root(child).is_some() && sim.k.take_tlb_dirty(child));
    assert!(!sim.k.take_tlb_dirty(child), "reported once");
    // a write to the read-only text, then an unmapped address: SIGSEGV
    let t = sim.k.threads.get_mut(&child).unwrap();
    t.frame.set_page_fault(0x40_0000, true);
    sim.k.handle_trap(child);
    sim.pump();
    assert_eq!(sim.wait4(1, -1, 0), Some((child as i64, abi::SIGSEGV as u32)));
    let child = sim.fork(1);
    sim.k.threads.get_mut(&child).unwrap().frame.set_illegal();
    sim.k.handle_trap(child);
    sim.pump();
    assert_eq!(sim.wait4(1, -1, 0), Some((child as i64, abi::SIGILL as u32)));
    // the timer interrupt preempts after a time slice, and only then
    let t = sim.thread(1, 0);
    sim.k.threads.get_mut(&1).unwrap().frame.set_irq();
    sim.k.handle_trap(1);
    sim.k.hal.now += 50_000_000;
    sim.k.threads.get_mut(&t).unwrap().frame.set_irq();
    sim.k.handle_trap(t);
    sim.pump();
    assert_eq!((sim.state(1), sim.state(t)), (Some(State::Running), Some(State::Running)));
}

fn fork_wait_and_exit_statuses<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    assert_eq!(sim.wait4(1, -1, 0), Some((err(Errno::ECHILD), 0)));
    sim.k.uwrite(1, DATA, b"parent").unwrap();
    let child = sim.fork(1);
    // memory is copied, not shared
    sim.k.uwrite(child, DATA, b"child!").unwrap();
    assert_eq!(sim.get(1, DATA, 6), b"parent");
    // WNOHANG while the child runs; then a blocking wait that the exit ends
    assert_eq!(sim.wait4(1, -1, abi::WNOHANG), Some((0, 0)));
    assert_eq!(sim.wait4(1, child as i64, 0), None);
    assert_eq!(sim.try_sys(child, Sys::ExitGroup, &[42]), None);
    assert_eq!(sim.woke(1), child as i64);
    assert!(!sim.k.procs.contains_key(&child), "reaped");
    // exit status and signal status encodings
    let c = sim.fork(1);
    sim.try_sys(c, Sys::Exit, &[3]);
    assert_eq!(sim.wait4(1, c as i64, 0), Some((c as i64, 3 << 8)));
    let c = sim.fork(1);
    assert_eq!(sim.sys(1, Sys::Kill, &[c as u64, abi::SIGTERM as u64]), 0);
    sim.tick(c);
    assert_eq!(sim.wait4(1, -1, 0), Some((c as i64, abi::SIGTERM as u32)));
    // waiting for a process that is not a child
    assert_eq!(sim.wait4(1, 4242, 0), Some((err(Errno::ECHILD), 0)));
    // waitid with WNOWAIT leaves the zombie; siginfo says how it ended
    let c = sim.fork(1);
    sim.try_sys(c, Sys::ExitGroup, &[9]);
    let info = sim.alloc(1, 128);
    assert_eq!(sim.sys(1, Sys::Waitid, &[1, c as u64, info, abi::WEXITED | abi::WNOWAIT, 0]), 0);
    assert_eq!((sim.u32_at(1, info), sim.u32_at(1, info + 8)), (abi::SIGCHLD as u32, 1), "si_signo, CLD_EXITED");
    assert_eq!(sim.wait4(1, c as i64, abi::WNOHANG), Some((c as i64, 9 << 8)));
    assert_eq!(sim.sys(1, Sys::Waitid, &[7, 0, info, abi::WEXITED, 0]), err(Errno::EINVAL));
    // orphans are adopted by init
    let c = sim.fork(1);
    let grandchild = sim.fork(c);
    sim.try_sys(c, Sys::ExitGroup, &[0]);
    sim.pump();
    assert_eq!(sim.sys(grandchild, Sys::Getppid, &[]), 1);
    sim.try_sys(grandchild, Sys::ExitGroup, &[5]);
    let mut seen = vec![sim.wait4(1, -1, 0).unwrap(), sim.wait4(1, -1, 0).unwrap()];
    seen.sort();
    assert_eq!(seen, [(c as i64, 0), (grandchild as i64, 5 << 8)]);
    // fork shares open files: the offset moves for both
    let fd = sim.open(1, "/etc/motd", 0, 0);
    let c = sim.fork(1);
    assert_eq!(sim.read(c, fd, 5).unwrap(), b"hello");
    assert_eq!(sim.read(1, fd, 7).unwrap(), b", world");
    // unsupported clone flags are refused, not ignored
    assert_eq!(sim.sys(1, Sys::Clone, &[0x2000_0000 | abi::SIGCHLD as u64, 0, 0, 0, 0]), err(Errno::EINVAL));
    assert!(sim.console().contains("unsupported: clone flags"));
}

fn execve_replaces_the_image<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let fd = sim.open(1, "/tmp/cloexec", abi::O_CREAT | abi::O_CLOEXEC, 0o600);
    let keep = sim.open(1, "/tmp/keep", abi::O_CREAT, 0o600);
    let child = sim.fork(1);
    sim.k.uwrite(child, DATA + 0x10, b"old image").unwrap();
    let path = sim.s(child, "/bin/other");
    let (a0, a1, e0) = (sim.s(child, "other"), sim.s(child, "arg one"), sim.s(child, "K=V"));
    let argv = sim.put(child, &[a0.to_le_bytes(), a1.to_le_bytes(), [0; 8]].concat());
    let envp = sim.put(child, &[e0.to_le_bytes(), [0; 8]].concat());
    // on success the call "returns" into the new image, with fresh registers
    sim.try_sys(child, Sys::Execve, &[path, argv, envp]);
    sim.pump();
    let t = &sim.k.threads[&child];
    assert_eq!((t.frame.pc(), t.state), (ENTRY, State::Running));
    let sp = t.frame.sp();
    assert_eq!(sim.u64_at(child, sp), 2);
    let arg1 = sim.u64_at(child, sp + 16);
    assert_eq!(sim.k.ustr(child, arg1).unwrap(), b"arg one");
    assert_eq!(sim.get(child, DATA, 4), b"data", "a fresh data segment");
    assert_eq!(sim.get(child, DATA + 0x10, 4), [0; 4]);
    assert_eq!(sim.slurp(child, "/proc/self/cmdline"), b"other\0arg one\0");
    // close-on-exec descriptors are gone, the others stay
    assert_eq!(sim.sys(child, Sys::Fcntl, &[fd as u64, abi::F_GETFD]), err(Errno::EBADF));
    assert_eq!(sim.sys(child, Sys::Fcntl, &[keep as u64, abi::F_GETFD]), 0);
    // a script runs its interpreter with the script path appended
    let c = sim.fork(1);
    let script = sim.s(c, "/bin/script");
    let argv = sim.put(c, &[script.to_le_bytes(), [0; 8]].concat());
    sim.try_sys(c, Sys::Execve, &[script, argv, 0]);
    sim.pump();
    assert_eq!(sim.slurp(c, "/proc/self/cmdline"), b"/bin/other\0-x\0/bin/script\0");
    // failures leave the caller running
    for (p, want) in [("/bin/missing", Errno::ENOENT), ("/bin/noexec", Errno::EACCES), ("/bin/garbage", Errno::ENOEXEC), ("/etc", Errno::EACCES)] {
        let path = sim.s(1, p);
        assert_eq!(sim.sys(1, Sys::Execve, &[path, 0, 0]), err(want), "{p}");
    }
    assert_eq!(sim.sys(1, Sys::Execve, &[0x10, 0, 0]), err(Errno::EFAULT));
    let _ = AT;
}

fn vfork_suspends_the_parent_until_exec_or_exit<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let flags = abi::CLONE_VM | abi::CLONE_VFORK | abi::SIGCHLD as u64;
    assert_eq!(sim.try_sys(1, Sys::Clone, &[flags, DATA + 0x7000, 0, 0, 0]), None);
    sim.pump();
    let child = *sim.k.threads.keys().find(|&&t| t != 1).unwrap();
    assert!(sim.blocked(1));
    // the child shares the parent's memory until it execs
    sim.k.uwrite(child, DATA + 0x20, b"shared").unwrap();
    let path = sim.s(child, "/bin/other");
    sim.try_sys(child, Sys::Execve, &[path, 0, 0]);
    assert_eq!(sim.woke(1), child as i64);
    assert_eq!(sim.get(1, DATA + 0x20, 6), b"shared");
    sim.try_sys(child, Sys::ExitGroup, &[1]);
    assert_eq!(sim.wait4(1, -1, 0), Some((child as i64, 1 << 8)));
    // ... or exits
    assert_eq!(sim.try_sys(1, Sys::Clone, &[flags, DATA + 0x7000, 0, 0, 0]), None);
    sim.pump();
    let child = *sim.k.threads.keys().find(|&&t| t != 1).unwrap();
    sim.try_sys(child, Sys::Exit, &[127]);
    assert_eq!(sim.woke(1), child as i64);
    assert_eq!(sim.wait4(1, -1, 0), Some((child as i64, 127 << 8)));
}

fn threads_share_memory_and_announce_their_exit<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let word = sim.alloc(1, 8);
    let t = sim.thread(1, word);
    assert_eq!(sim.u32_at(1, word), t as u32, "CLONE_PARENT_SETTID");
    assert_eq!(sim.sys(t, Sys::Getpid, &[]), 1);
    assert_eq!(sim.sys(t, Sys::Gettid, &[]), t as i64);
    assert_eq!(sim.k.threads[&t].frame.sp(), DATA + DATA_LEN - 0x100);
    sim.k.uwrite(t, DATA, b"from the thread").unwrap();
    assert_eq!(sim.get(1, DATA, 15), b"from the thread");
    let fd = sim.open(t, "/etc/motd", 0, 0);
    assert_eq!(sim.read(1, fd, 5).unwrap(), b"hello", "descriptors are shared");
    // join: wait on the tid word, which the kernel clears and wakes at exit
    assert_eq!(sim.try_sys(1, Sys::Futex, &[word, abi::FUTEX_WAIT, t as u64, 0]), None);
    assert_eq!(sim.try_sys(t, Sys::Exit, &[0]), None);
    assert_eq!(sim.woke(1), 0);
    assert_eq!(sim.u32_at(1, word), 0);
    assert!(!sim.k.threads.contains_key(&t));
    // set_tid_address changes where that happens
    let t = sim.thread(1, word);
    let other = sim.alloc(1, 8);
    sim.k.uwrite(1, other, &7u32.to_le_bytes()).unwrap();
    assert_eq!(sim.sys(t, Sys::SetTidAddress, &[other]), t as i64);
    sim.try_sys(t, Sys::Exit, &[0]);
    sim.pump();
    assert_eq!((sim.u32_at(1, other), sim.u32_at(1, word)), (0, t as u32));
    // exit_group from any thread ends them all; the last thread's exit ends the process
    let c = sim.fork(1);
    let t2 = sim.thread(c, 0);
    sim.try_sys(t2, Sys::ExitGroup, &[4]);
    assert_eq!(sim.wait4(1, -1, 0), Some((c as i64, 4 << 8)));
    let c = sim.fork(1);
    let t2 = sim.thread(c, 0);
    sim.try_sys(c, Sys::Exit, &[1]);
    assert_eq!(sim.wait4(1, -1, abi::WNOHANG), Some((0, 0)), "a thread is still running");
    sim.try_sys(t2, Sys::Exit, &[6]);
    assert_eq!(sim.wait4(1, -1, 0), Some((c as i64, 6 << 8)));
    // CLONE_SETTLS sets the thread pointer
    let flags = abi::CLONE_VM | abi::CLONE_FS | abi::CLONE_FILES | abi::CLONE_SIGHAND | abi::CLONE_THREAD | abi::CLONE_SETTLS;
    let args = if F::ARCH == Arch::X86_64 { [flags, DATA + 0x7000, 0, 0, 0x1234_5000] } else { [flags, DATA + 0x7000, 0, 0x1234_5000, 0] };
    let t = sim.sys(1, Sys::Clone, &args) as Pid;
    assert_eq!(sim.k.threads[&t].frame.tls(), 0x1234_5000);
    assert_eq!(sim.sys(1, Sys::SetRobustList, &[0, 24]), err(Errno::ENOSYS), "not implemented, and says so");
    if F::ARCH == Arch::X86_64 {
        assert_eq!(sim.sys(1, Sys::ArchPrctl, &[abi::ARCH_SET_FS, 0x7000]), 0);
        let out = sim.alloc(1, 8);
        assert_eq!(sim.sys(1, Sys::ArchPrctl, &[abi::ARCH_GET_FS, out]), 0);
        assert_eq!(sim.u64_at(1, out), 0x7000);
        assert_eq!(sim.sys(1, Sys::ArchPrctl, &[0x9999, 0]), err(Errno::EINVAL));
    }
}

fn futexes_wait_wake_and_time_out<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let word = sim.put(1, &5u32.to_le_bytes());
    let private = abi::FUTEX_PRIVATE;
    // the value differs: no wait
    assert_eq!(sim.sys(1, Sys::Futex, &[word, abi::FUTEX_WAIT | private, 4, 0]), err(Errno::EAGAIN));
    assert_eq!(sim.sys(1, Sys::Futex, &[word, abi::FUTEX_WAKE, 1]), 0, "nobody waits");
    let (a, b) = (sim.thread(1, 0), sim.thread(1, 0));
    assert_eq!(sim.try_sys(a, Sys::Futex, &[word, abi::FUTEX_WAIT | private, 5, 0]), None);
    assert_eq!(sim.try_sys(b, Sys::Futex, &[word, abi::FUTEX_WAIT_BITSET | private, 5, 0, 0, u32::MAX as u64]), None);
    // wake one (the first waiter), then the other
    assert_eq!(sim.sys(1, Sys::Futex, &[word, abi::FUTEX_WAKE | private, 1]), 1);
    assert_eq!((sim.woke(a), sim.blocked(b)), (0, true));
    assert_eq!(sim.sys(1, Sys::Futex, &[word, abi::FUTEX_WAKE | private, 10]), 1);
    assert_eq!(sim.woke(b), 0);
    // a relative timeout
    let ts = sim.put(1, &[0u64.to_le_bytes(), 3_000_000u64.to_le_bytes()].concat());
    assert_eq!(sim.try_sys(a, Sys::Futex, &[word, abi::FUTEX_WAIT, 5, ts]), None);
    sim.advance(2_000_000);
    assert!(sim.blocked(a));
    sim.advance(2_000_000);
    assert_eq!(sim.woke(a), err(Errno::ETIMEDOUT));
    assert_eq!(sim.sys(1, Sys::Futex, &[word, abi::FUTEX_WAKE, 1]), 0, "the timed-out waiter left the queue");
    // FUTEX_WAIT_BITSET takes an absolute deadline
    let at = sim.k.hal.now + 1_000_000;
    let ts = sim.put(1, &[(at / 1_000_000_000).to_le_bytes(), (at % 1_000_000_000).to_le_bytes()].concat());
    assert_eq!(sim.try_sys(a, Sys::Futex, &[word, abi::FUTEX_WAIT_BITSET, 5, ts, 0, u32::MAX as u64]), None);
    sim.advance(1_500_000);
    assert_eq!(sim.woke(a), err(Errno::ETIMEDOUT));
    // a deadline beyond what nanoseconds hold (std's Condvar::wait_timeout
    // with Duration::from_millis(u64::MAX)) waits, as without one: it is
    // not EINVAL, which std's futex wait takes for a wake-up
    let far = sim.put(1, &[(i64::MAX as u64).to_le_bytes(), 999_999_999u64.to_le_bytes()].concat());
    assert_eq!(sim.try_sys(a, Sys::Futex, &[word, abi::FUTEX_WAIT_BITSET | private, 5, far, 0, u32::MAX as u64]), None);
    assert_eq!(sim.try_sys(b, Sys::Futex, &[word, abi::FUTEX_WAIT | private, 5, far]), None);
    sim.advance(10_000_000_000);
    assert!(sim.blocked(a) && sim.blocked(b));
    assert_eq!(sim.sys(1, Sys::Futex, &[word, abi::FUTEX_WAKE | private, 2]), 2);
    assert_eq!((sim.woke(a), sim.woke(b)), (0, 0));
    assert_eq!(sim.sys(1, Sys::Futex, &[0x10, abi::FUTEX_WAIT, 0, 0]), err(Errno::EFAULT));
    assert_eq!(sim.sys(1, Sys::Futex, &[word, 77, 0, 0]), err(Errno::ENOSYS));
    // a waiter in another process on the same address is not woken
    let c = sim.fork(1);
    assert_eq!(sim.try_sys(c, Sys::Futex, &[word, abi::FUTEX_WAIT, 5, 0]), None);
    assert_eq!(sim.sys(1, Sys::Futex, &[word, abi::FUTEX_WAKE, 1]), 0);
    assert!(sim.blocked(c));
}

fn clocks_and_sleeping<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let ts = sim.alloc(1, 16);
    let now = |sim: &mut Sim<F>, clock: u64| {
        assert_eq!(sim.sys(1, Sys::ClockGettime, &[clock, ts]), 0);
        sim.u64_at(1, ts) * 1_000_000_000 + sim.u64_at(1, ts + 8)
    };
    let m0 = now(&mut sim, abi::CLOCK_MONOTONIC);
    let r0 = now(&mut sim, abi::CLOCK_REALTIME);
    assert_eq!(r0 - m0, 1_700_000_000_000_000_000, "realtime is the boot epoch plus the monotonic clock");
    for clock in [abi::CLOCK_MONOTONIC_RAW, abi::CLOCK_BOOTTIME, abi::CLOCK_MONOTONIC_COARSE, abi::CLOCK_PROCESS_CPUTIME_ID, abi::CLOCK_THREAD_CPUTIME_ID] {
        now(&mut sim, clock);
    }
    assert_eq!(sim.sys(1, Sys::ClockGettime, &[99, ts]), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::ClockGettime, &[1, 0x10]), err(Errno::EFAULT));
    assert_eq!(sim.sys(1, Sys::ClockGetres, &[1, ts]), 0);
    assert_eq!((sim.u64_at(1, ts), sim.u64_at(1, ts + 8)), (0, 1));
    let tv = sim.alloc(1, 16);
    assert_eq!(sim.sys(1, Sys::Gettimeofday, &[tv, 0]), 0);
    assert_eq!(sim.u64_at(1, tv), r0 / 1_000_000_000);
    // a relative sleep
    let req = sim.put(1, &[0u64.to_le_bytes(), 10_000_000u64.to_le_bytes()].concat());
    assert_eq!(sim.try_sys(1, Sys::ClockNanosleep, &[abi::CLOCK_MONOTONIC, 0, req, 0]), None);
    sim.advance(9_000_000);
    assert!(sim.blocked(1));
    sim.advance(1_000_000);
    assert_eq!(sim.woke(1), 0);
    // an absolute one, already in the past, returns at once
    let past = sim.put(1, &[0u64.to_le_bytes(), 1u64.to_le_bytes()].concat());
    assert_eq!(sim.sys(1, Sys::ClockNanosleep, &[abi::CLOCK_MONOTONIC, abi::TIMER_ABSTIME, past, 0]), 0);
    let bad = sim.put(1, &[0u64.to_le_bytes(), 2_000_000_000u64.to_le_bytes()].concat());
    assert_eq!(sim.sys(1, Sys::ClockNanosleep, &[abi::CLOCK_MONOTONIC, 0, bad, 0]), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::ClockNanosleep, &[abi::CLOCK_MONOTONIC, 0, 0x10, 0]), err(Errno::EFAULT));
    // a valid but enormous sleep is a sleep, not EINVAL
    let forever = sim.put(1, &[(i64::MAX as u64).to_le_bytes(), 0u64.to_le_bytes()].concat());
    let t = sim.thread(1, 0);
    assert_eq!(sim.try_sys(t, Sys::ClockNanosleep, &[abi::CLOCK_MONOTONIC, 0, forever, 0]), None);
    sim.advance(10_000_000_000);
    assert!(sim.blocked(t));
    if F::ARCH == Arch::X86_64 {
        assert_eq!(sim.sys(1, Sys::Time, &[0]) as u64, now(&mut sim, abi::CLOCK_REALTIME) / 1_000_000_000);
        assert_eq!(sim.try_sys(1, Sys::Nanosleep, &[req, 0]), None);
        sim.advance(10_000_000);
        assert_eq!(sim.woke(1), 0);
    }
}

fn reboot_ends_the_run<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    assert_eq!(sim.sys(1, Sys::Reboot, &[1, 2, abi::LINUX_REBOOT_CMD_POWER_OFF]), err(Errno::EINVAL), "bad magic");
    assert_eq!(sim.sys(1, Sys::Reboot, &[abi::LINUX_REBOOT_MAGIC1, 0x2812_1969, 77]), err(Errno::EINVAL));
    sim.try_sys(1, Sys::Reboot, &[abi::LINUX_REBOOT_MAGIC1, 0x2812_1969, abi::LINUX_REBOOT_CMD_POWER_OFF]);
    sim.pump();
    assert_eq!(sim.shutdown, Some(0));
    assert!(sim.console().contains("reboot: power off"));
}

both_arches!(
    identity_and_limits,
    unknown_syscalls_are_enosys_and_logged_once,
    memory_mappings,
    page_faults_populate_or_kill,
    fork_wait_and_exit_statuses,
    execve_replaces_the_image,
    vfork_suspends_the_parent_until_exec_or_exit,
    threads_share_memory_and_announce_their_exit,
    futexes_wait_wake_and_time_out,
    clocks_and_sleeping,
    reboot_ends_the_run,
);
