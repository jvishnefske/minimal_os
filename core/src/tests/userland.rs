//! What a third-party userland relies on: found by running a multicall
//! init, shell and coreutils (`just mw-test`) and comparing with Linux.

use super::*;

const AT: u64 = abi::AT_FDCWD as u64;

/// On Linux the console is nobody's controlling terminal at boot, so Ctrl-C
/// there signals nobody. It must not reach init: to an init, SIGINT is the
/// request to reboot.
fn the_console_has_no_foreground_group_until_a_session_claims_it<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let pg = sim.alloc(1, 4);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[0, abi::TIOCGPGRP, pg]), err(Errno::ENOTTY));
    let c = sim.fork(1);
    let buf = sim.alloc(c, 8);
    assert_eq!(sim.try_sys(c, Sys::Read, &[0, buf, 8]), None);
    sim.type_keys(&[3]);
    assert!(sim.console().contains("^C"));
    assert!(sim.blocked(c), "the reader was not interrupted");
    assert_eq!((sim.k.procs[&1].pending, sim.k.procs[&c].pending), (0, 0), "nobody was signalled");
    sim.type_keys(b"x\n");
    assert_eq!(sim.woke(c), 2);
    // only a session leader can take the terminal
    assert_eq!(sim.sys(c, Sys::Ioctl, &[0, abi::TIOCSCTTY, 0]), err(Errno::EPERM));
    assert_eq!(sim.sys(c, Sys::Setsid, &[]), c as i64);
    assert_eq!(sim.sys(c, Sys::Ioctl, &[0, abi::TIOCSCTTY, 0]), 0);
    let cpg = sim.alloc(c, 4);
    assert_eq!(sim.sys(c, Sys::Ioctl, &[0, abi::TIOCGPGRP, cpg]), 0);
    assert_eq!(sim.u32_at(c, cpg), c as u32);
    // from then on Ctrl-C reaches that session's foreground group, and only it
    assert_eq!(sim.try_sys(c, Sys::Read, &[0, buf, 8]), None);
    sim.type_keys(&[3]);
    assert_eq!(sim.wait4(1, -1, 0), Some((c as i64, abi::SIGINT as u32)));
    assert_eq!(sim.k.procs[&1].pending & (1 << (abi::SIGINT - 1)), 0, "init is not in that group");
}

/// `/proc/self/exe` names the executable file. A multicall init starts its
/// services with `execve("/proc/self/exe")`; if the kernel recorded that
/// name, the service's own link would point at itself.
fn proc_self_exe_names_the_file_whatever_name_it_was_run_by<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let c = sim.fork(1);
    let (target, link) = (sim.s(c, "/bin/other"), sim.s(c, "/tmp/tool"));
    assert_eq!(sim.sys(c, Sys::Symlinkat, &[target, AT, link]), 0);
    let exec = |sim: &mut Sim<F>, tid: Pid, path: &str, arg0: &str| {
        let (p, a0) = (sim.s(tid, path), sim.s(tid, arg0));
        let argv = sim.put(tid, &[a0.to_le_bytes(), [0; 8]].concat());
        sim.try_sys(tid, Sys::Execve, &[p, argv, 0]);
        sim.pump();
        // the new image is running: it has the new arguments
        assert_eq!(sim.slurp(tid, "/proc/self/cmdline"), [arg0.as_bytes(), b"\0"].concat(), "execve {path}");
    };
    let exe = |sim: &mut Sim<F>, tid: Pid| {
        let (p, buf) = (sim.s(tid, "/proc/self/exe"), sim.alloc(tid, 64));
        let n = sim.sys(tid, Sys::Readlinkat, &[AT, p, buf, 64]);
        assert!(n > 0, "readlink: {n}");
        String::from_utf8(sim.get(tid, buf, n as usize)).unwrap()
    };
    let name = |sim: &mut Sim<F>, tid: Pid| String::from_utf8(sim.slurp(tid, "/proc/self/status")).unwrap().lines().next().unwrap().to_string();
    // through a symlink: the link's target, while the command name is the link's
    exec(&mut sim, c, "/tmp/tool", "tool");
    assert_eq!(exe(&mut sim, c), "/bin/other");
    assert_eq!(name(&mut sim, c), "Name:\ttool");
    // through /proc/self/exe: still the file
    exec(&mut sim, c, "/proc/self/exe", "again");
    assert_eq!(exe(&mut sim, c), "/bin/other");
    assert_eq!(name(&mut sim, c), "Name:\texe");
    // ... so the link still opens, and a child can run the program once more
    let fd = sim.open(c, "/proc/self/exe", 0, 0);
    assert_eq!(sim.read(c, fd, 4).unwrap(), b"\x7fELF");
    let g = sim.fork(c);
    exec(&mut sim, g, "/proc/self/exe", "third");
    assert_eq!(exe(&mut sim, g), "/bin/other");
}

/// A tmpfs that `mount` accepted is in the mount table (`mount`, `df`) and
/// `umount` takes it away again.
fn tmpfs_mounts_are_listed_and_unmount<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let text = |sim: &mut Sim<F>, p: &str| String::from_utf8(sim.slurp(1, p)).unwrap();
    let rmdir = abi::AT_REMOVEDIR as u64;
    let (src, kind, mnt) = (sim.s(1, "scratch"), sim.s(1, "tmpfs"), sim.s(1, "/mnt"));
    assert_eq!(sim.sys(1, Sys::Mkdirat, &[AT, mnt, 0o755]), 0);
    assert_eq!(sim.sys(1, Sys::Mount, &[src, mnt, kind, 0, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Mount, &[src, mnt, kind, 0, 0]), err(Errno::EBUSY), "one mount per directory");
    assert_eq!(text(&mut sim, "/proc/mounts"), "rootfs / tmpfs rw 0 0\nproc /proc proc rw 0 0\ndevtmpfs /dev devtmpfs rw 0 0\nscratch /mnt tmpfs rw 0 0\n");
    assert_eq!(
        text(&mut sim, "/proc/self/mountinfo"),
        "1 0 0:1 / / rw - tmpfs rootfs rw\n2 1 0:1 / /proc rw - proc proc rw\n3 1 0:1 / /dev rw - devtmpfs devtmpfs rw\n4 1 0:1 / /mnt rw - tmpfs scratch rw\n"
    );
    // busy while something in it is open, is a working directory or is a
    // mount point; the mount point itself cannot be removed or renamed
    let (dir, inner) = (sim.s(1, "/mnt/d"), sim.s(1, "/mnt/in"));
    assert_eq!(sim.sys(1, Sys::Mkdirat, &[AT, dir, 0o755]), 0);
    let fd = sim.open(1, "/mnt/d/f", abi::O_CREAT | abi::O_RDWR, 0o644);
    assert_eq!(sim.sys(1, Sys::Umount2, &[mnt, 0]), err(Errno::EBUSY), "an open file");
    assert_eq!(sim.sys(1, Sys::Close, &[fd as u64]), 0);
    assert_eq!(sim.sys(1, Sys::Chdir, &[dir]), 0);
    assert_eq!(sim.sys(1, Sys::Umount2, &[mnt, 0]), err(Errno::EBUSY), "a working directory");
    let root = sim.s(1, "/");
    assert_eq!(sim.sys(1, Sys::Chdir, &[root]), 0);
    assert_eq!(sim.sys(1, Sys::Mkdirat, &[AT, inner, 0o755]), 0);
    assert_eq!(sim.sys(1, Sys::Mount, &[0, inner, kind, 0, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Umount2, &[mnt, 0]), err(Errno::EBUSY), "a mount inside");
    assert!(text(&mut sim, "/proc/mounts").ends_with("none /mnt/in tmpfs rw 0 0\n"), "no source: none");
    assert_eq!(sim.sys(1, Sys::Unlinkat, &[AT, inner, rmdir]), err(Errno::EBUSY), "empty, but a mount point");
    let other = sim.s(1, "/mnt2");
    assert_eq!(sim.sys(1, Sys::Renameat, &[AT, mnt, AT, other]), err(Errno::EBUSY));
    assert_eq!(sim.sys(1, Sys::Umount2, &[inner, 0]), 0);
    // unmounting takes the contents along and leaves the empty directory
    assert_eq!(sim.sys(1, Sys::Umount2, &[mnt, 0]), 0);
    assert_eq!(sim.open(1, "/mnt/d/f", 0, 0), err(Errno::ENOENT));
    assert!(!text(&mut sim, "/proc/mounts").contains("/mnt"));
    assert_eq!(sim.sys(1, Sys::Umount2, &[mnt, 0]), err(Errno::EINVAL), "not a mount point any more");
    assert_eq!(sim.sys(1, Sys::Unlinkat, &[AT, mnt, rmdir]), 0, "empty again, and removable");
    // the filesystems from boot are in use; other paths are not mount points
    for (path, want) in [("/", Errno::EBUSY), ("/proc", Errno::EBUSY), ("/dev", Errno::EBUSY), ("/etc", Errno::EINVAL), ("/nope", Errno::ENOENT)] {
        let p = sim.s(1, path);
        assert_eq!(sim.sys(1, Sys::Umount2, &[p, 0]), err(want), "{path}");
    }
    // a lazy unmount (MNT_DETACH) detaches a busy mount with the mounts
    // inside it; an open file lives on
    let (run, sub) = (sim.s(1, "/run"), sim.s(1, "/run/sub"));
    assert_eq!(sim.sys(1, Sys::Mount, &[src, run, kind, 0, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Mkdirat, &[AT, sub, 0o755]), 0);
    assert_eq!(sim.sys(1, Sys::Mount, &[src, sub, kind, 0, 0]), 0);
    let fd = sim.open(1, "/run/held", abi::O_CREAT | abi::O_RDWR, 0o644);
    assert_eq!(sim.write(1, fd, b"held"), 4);
    assert_eq!(sim.sys(1, Sys::Umount2, &[run, 2]), 0);
    assert_eq!(sim.open(1, "/run/held", 0, 0), err(Errno::ENOENT));
    assert!(!text(&mut sim, "/proc/mounts").contains("/run"));
    assert_eq!(sim.sys(1, Sys::Lseek, &[fd as u64, 0, 0]), 0);
    assert_eq!(sim.read(1, fd, 8).unwrap(), b"held");
}

/// Not followed, an entry of `/proc/self/fd` is a symlink (`ls -l` there).
fn entries_of_proc_self_fd_are_symlinks<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let st = sim.alloc(1, 256);
    let mode_at = if F::ARCH == Arch::X86_64 { 24 } else { 16 };
    let nofollow = abi::AT_SYMLINK_NOFOLLOW as u64;
    let fd0 = sim.s(1, "/proc/self/fd/0");
    assert_eq!(sim.sys(1, Sys::Newfstatat, &[AT, fd0, st, nofollow]), 0);
    assert_eq!(sim.u32_at(1, st + mode_at), abi::S_IFLNK | 0o700);
    assert_eq!(sim.u64_at(1, st + 48), 12, "st_size: the length of \"/dev/console\"");
    assert_eq!(sim.sys(1, Sys::Newfstatat, &[AT, fd0, st, 0]), 0);
    assert_eq!(sim.u32_at(1, st + mode_at) & abi::S_IFMT, abi::S_IFCHR, "followed: the open file");
    // the same relative to the directory, which is how `ls -l` asks
    let dir = sim.open(1, "/proc/self/fd", abi::o_directory(F::ARCH), 0);
    assert!(dir > 2, "open: {dir}");
    let name = sim.s(1, "1");
    assert_eq!(sim.sys(1, Sys::Statx, &[dir as u64, name, nofollow, 0x7ff, st]), 0);
    assert_eq!(u16::from_le_bytes(sim.get(1, st + 28, 2).try_into().unwrap()) as u32, abi::S_IFLNK | 0o700);
    // not an open descriptor: no such entry
    let bad = sim.s(1, "/proc/self/fd/99");
    assert_eq!(sim.sys(1, Sys::Newfstatat, &[AT, bad, st, nofollow]), err(Errno::ENOENT));
}

/// `nproc` asks; there is one policy.
fn the_scheduling_policy_is_sched_other<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    assert_eq!(sim.sys(1, Sys::SchedGetscheduler, &[0]), 0);
    assert_eq!(sim.sys(1, Sys::SchedGetscheduler, &[1]), 0);
    assert_eq!(sim.sys(1, Sys::SchedGetscheduler, &[4242]), err(Errno::ESRCH));
    assert!(!sim.console().contains("unimplemented syscall"), "{}", sim.console());
}

/// `date -s`.
fn the_wall_clock_can_be_set<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let ts = sim.alloc(1, 16);
    let now = |sim: &mut Sim<F>, clock: u64| {
        assert_eq!(sim.sys(1, Sys::ClockGettime, &[clock, ts]), 0);
        (sim.u64_at(1, ts), sim.u64_at(1, ts + 8))
    };
    let set = |sim: &mut Sim<F>, sec: u64, nsec: u64| {
        let t = sim.put(1, &[sec.to_le_bytes(), nsec.to_le_bytes()].concat());
        sim.sys(1, Sys::ClockSettime, &[abi::CLOCK_REALTIME, t])
    };
    let m0 = now(&mut sim, abi::CLOCK_MONOTONIC);
    // forwards, to 2030-01-01 00:00:00 UTC
    assert_eq!(set(&mut sim, 1_893_456_000, 5), 0);
    assert_eq!(now(&mut sim, abi::CLOCK_REALTIME), (1_893_456_000, 5));
    assert_eq!(now(&mut sim, abi::CLOCK_MONOTONIC), m0, "the monotonic clock does not jump");
    // it keeps running from there, and files are stamped with it
    sim.advance(2_000_000_000);
    assert_eq!(now(&mut sim, abi::CLOCK_REALTIME), (1_893_456_002, 5));
    let fd = sim.open(1, "/tmp/stamp", abi::O_CREAT, 0o644) as u64;
    let st = sim.alloc(1, 256);
    assert_eq!(sim.sys(1, Sys::Fstat, &[fd, st]), 0);
    assert_eq!(sim.u64_at(1, st + 88), 1_893_456_002, "st_mtime");
    // backwards, to before the machine's own idea of the time
    assert_eq!(set(&mut sim, 1000, 0), 0);
    assert_eq!(now(&mut sim, abi::CLOCK_REALTIME), (1000, 0));
    // only the wall clock, and only to a time that exists
    let zero = sim.put(1, &[0u8; 16]);
    assert_eq!(sim.sys(1, Sys::ClockSettime, &[abi::CLOCK_MONOTONIC, zero]), err(Errno::EINVAL));
    assert_eq!(set(&mut sim, 1, 2_000_000_000), err(Errno::EINVAL));
    assert_eq!(set(&mut sim, (-1i64) as u64, 0), err(Errno::EINVAL));
    assert_eq!(set(&mut sim, 18_000_000_000, 0), err(Errno::EINVAL), "too far from the machine's clock to represent");
    assert_eq!(sim.sys(1, Sys::ClockSettime, &[abi::CLOCK_REALTIME, 0x10]), err(Errno::EFAULT));
    assert_eq!(now(&mut sim, abi::CLOCK_REALTIME), (1000, 0), "a refused call changes nothing");
}

both_arches!(
    the_console_has_no_foreground_group_until_a_session_claims_it,
    proc_self_exe_names_the_file_whatever_name_it_was_run_by,
    tmpfs_mounts_are_listed_and_unmount,
    entries_of_proc_self_fd_are_symlinks,
    the_scheduling_policy_is_sched_other,
    the_wall_clock_can_be_set,
);
