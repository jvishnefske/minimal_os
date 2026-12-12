//! Host tests of the whole kernel core: a booted [`Kernel`] on a fake
//! machine, with the test playing the user programs. Every syscall goes
//! through the real trap path (`handle_trap` with a register frame that says
//! "syscall"), on both architectures.

use std::collections::BTreeMap;

use crate::abi;
use crate::arch::{Aarch64Frame, Arch, UserFrame, a64, x86};
use crate::cmdline::Cmdline;
use crate::cpio;
use crate::elf;
use crate::errno::Errno;
use crate::kernel::{Kernel, Next};
use crate::mm::FrameAlloc;
use crate::nr::Sys;
use crate::task::{Pid, State};
use crate::testutil::FakeHal;

mod blkio;
mod block;
mod devmodel;
pub(crate) mod fakedev;
mod files;
mod irqs;
mod net;
mod platform;
mod procs;
mod signals;
mod userland;
mod virtio;
mod virtio_blk;
pub(crate) mod virtsim;

/// What a test needs to fake traps on an architecture.
pub trait TestFrame: UserFrame + 'static {
    fn set_syscall(&mut self, nr: u64, args: [u64; 6]);
    fn ret(&self) -> u64;
    fn set_page_fault(&mut self, addr: u64, write: bool);
    fn set_irq(&mut self);
    fn set_illegal(&mut self);
    fn arg0(&self) -> u64;
    /// Function argument register `i` (0 to 2).
    fn regs_arg(&self, i: usize) -> u64;
}

impl TestFrame for crate::arch::X86Frame {
    fn set_syscall(&mut self, nr: u64, a: [u64; 6]) {
        self.regs[x86::RAX] = nr;
        for (r, v) in [x86::RDI, x86::RSI, x86::RDX, x86::R10, x86::R8, x86::R9].into_iter().zip(a) {
            self.regs[r] = v;
        }
        self.regs[x86::VECTOR] = x86::VEC_SYSCALL;
    }
    fn ret(&self) -> u64 {
        self.regs[x86::RAX]
    }
    fn set_page_fault(&mut self, addr: u64, write: bool) {
        self.regs[x86::VECTOR] = 14;
        self.regs[x86::CR2] = addr;
        self.regs[x86::ERROR] = 4 | if write { 2 } else { 0 };
    }
    fn set_irq(&mut self) {
        self.regs[x86::VECTOR] = 32;
    }
    fn set_illegal(&mut self) {
        self.regs[x86::VECTOR] = 6;
    }
    fn arg0(&self) -> u64 {
        self.regs[x86::RDI]
    }
    fn regs_arg(&self, i: usize) -> u64 {
        self.regs[[x86::RDI, x86::RSI, x86::RDX][i]]
    }
}

impl TestFrame for Aarch64Frame {
    fn set_syscall(&mut self, nr: u64, a: [u64; 6]) {
        self.regs[8] = nr;
        self.regs[..6].copy_from_slice(&a);
        self.regs[a64::ESR] = 0x15 << 26;
        self.regs[a64::KIND] = 0;
    }
    fn ret(&self) -> u64 {
        self.regs[0]
    }
    fn set_page_fault(&mut self, addr: u64, write: bool) {
        self.regs[a64::ESR] = 0x24 << 26 | if write { 1 << 6 } else { 0 };
        self.regs[a64::FAR] = addr;
        self.regs[a64::KIND] = 0;
    }
    fn set_irq(&mut self) {
        self.regs[a64::KIND] = 1;
    }
    fn set_illegal(&mut self) {
        self.regs[a64::ESR] = 0;
        self.regs[a64::KIND] = 0;
    }
    fn arg0(&self) -> u64 {
        self.regs[0]
    }
    fn regs_arg(&self, i: usize) -> u64 {
        self.regs[i]
    }
}

/// Entry point of the test executables.
pub const ENTRY: u64 = 0x40_1000;
/// A writable region every test process has (its data segment).
pub const DATA: u64 = 0x60_0000;
/// Size of that region.
pub const DATA_LEN: u64 = 0x8000;

/// A booted kernel and helpers to act as its user programs.
pub struct Sim<F: TestFrame> {
    pub k: Kernel<FakeHal<F>>,
    pub shutdown: Option<i32>,
    /// next free byte in each process's scratch area (by tid of first use)
    cursor: BTreeMap<Pid, u64>,
}

fn initramfs(arch: Arch) -> &'static [u8] {
    let exe = elf::build::exe(arch, ENTRY, &[(0x40_0000, 5, &[0x90; 0x2000], 0x2000), (DATA, 6, b"data", DATA_LEN)]);
    let mut img = Vec::new();
    cpio::append(&mut img, 1, "bin", 0o040755, &[]);
    cpio::append(&mut img, 2, "bin/init", 0o100755, &exe);
    cpio::append(&mut img, 3, "bin/other", 0o100755, &exe);
    cpio::append(&mut img, 4, "bin/script", 0o100755, b"#!/bin/other -x\n");
    cpio::append(&mut img, 5, "bin/noexec", 0o100644, &exe);
    cpio::append(&mut img, 6, "etc", 0o040755, &[]);
    cpio::append(&mut img, 7, "etc/motd", 0o100644, b"hello, world\n");
    cpio::append(&mut img, 8, "etc/link", 0o120777, b"motd");
    cpio::append(&mut img, 9, "bin/garbage", 0o100755, b"not an executable at all");
    cpio::finish(&mut img);
    Box::leak(img.into_boxed_slice())
}

impl<F: TestFrame> Sim<F> {
    /// Boot with the kernel command line `cmdline`.
    pub fn boot_with(cmdline: &str) -> Self {
        Self::boot_on(FakeHal::default(), Vec::new(), cmdline)
    }

    /// Boot on the machine `hal`, whose firmware describes the devices
    /// `nodes`, with the kernel command line `cmdline`.
    pub fn boot_on(hal: FakeHal<F>, nodes: Vec<crate::dev::platform::Node>, cmdline: &str) -> Self {
        let mut frames = FrameAlloc::new(0x10_0000, 0x400_0000);
        frames.add_free(0x10_0000, 0x400_0000);
        let mut k = Kernel::new(hal, frames, 0);
        if !nodes.is_empty() {
            k.add_devices(nodes);
        }
        k.boot(initramfs(F::ARCH), &Cmdline::parse(cmdline)).expect("boot");
        let mut sim = Sim { k, shutdown: None, cursor: BTreeMap::new() };
        sim.pump();
        sim
    }

    /// Boot `/bin/init` as process 1.
    pub fn boot() -> Self {
        Self::boot_with("init=/bin/init")
    }

    /// Let the scheduler run until every thread is in user mode or blocked.
    pub fn pump(&mut self) {
        for _ in 0..10_000 {
            match self.k.schedule() {
                Next::Run(_) => {}
                Next::Idle => return,
                Next::Shutdown(code) => {
                    self.shutdown = Some(code);
                    return;
                }
            }
        }
        panic!("the scheduler never went idle");
    }

    /// Advance the clock and let timers fire.
    pub fn advance(&mut self, ns: u64) {
        self.k.hal.now += ns;
        self.pump();
    }

    pub fn state(&self, tid: Pid) -> Option<State> {
        self.k.threads.get(&tid).map(|t| t.state)
    }

    pub fn blocked(&self, tid: Pid) -> bool {
        matches!(self.state(tid), Some(State::Blocked(_)))
    }

    /// Thread `tid` makes a syscall. `None`: it blocked, or it is gone.
    pub fn try_sys(&mut self, tid: Pid, sys: Sys, args: &[u64]) -> Option<i64> {
        self.pump();
        let nr = sys.nr(F::ARCH).unwrap_or_else(|| panic!("{} does not exist on {:?}", sys.name(), F::ARCH));
        self.raw_sys(tid, nr, args)
    }

    /// Like [`Sim::try_sys`], by number.
    pub fn raw_sys(&mut self, tid: Pid, nr: u64, args: &[u64]) -> Option<i64> {
        self.pump();
        let mut a = [0u64; 6];
        a[..args.len()].copy_from_slice(args);
        let t = self.k.threads.get_mut(&tid).unwrap_or_else(|| panic!("no thread {tid}"));
        assert_eq!(t.state, State::Running, "thread {tid} is not in user mode");
        t.frame.set_syscall(nr, a);
        self.k.handle_trap(tid);
        self.ret(tid)
    }

    /// The return value of the syscall `tid` last made, if it has returned.
    pub fn ret(&self, tid: Pid) -> Option<i64> {
        match self.k.threads.get(&tid) {
            Some(t) if !t.in_syscall && !matches!(t.state, State::Blocked(_)) => Some(t.frame.ret() as i64),
            _ => None,
        }
    }

    /// A syscall that must return.
    pub fn sys(&mut self, tid: Pid, sys: Sys, args: &[u64]) -> i64 {
        self.try_sys(tid, sys, args).unwrap_or_else(|| panic!("{} blocked or did not return", sys.name()))
    }

    /// The value a blocked syscall of `tid` returned after all.
    pub fn woke(&mut self, tid: Pid) -> i64 {
        self.pump();
        self.ret(tid).unwrap_or_else(|| panic!("thread {tid} is still blocked"))
    }

    /// The timer interrupt arrives while `tid` is in user mode: the kernel
    /// gets to deliver its signals.
    pub fn tick(&mut self, tid: Pid) {
        self.pump();
        if let Some(t) = self.k.threads.get_mut(&tid) {
            t.frame.set_irq();
            self.k.handle_trap(tid);
        }
        self.pump();
    }

    /// Bytes arrive at the console UART and the machine loop, idle, gets
    /// the interrupt (if the UART raised one).
    pub fn type_keys(&mut self, bytes: &[u8]) {
        self.pump();
        self.k.hal.receive(bytes);
        self.k.service_irqs(false);
        self.pump();
    }

    /// Reserve `len` bytes of user memory in `tid`'s scratch area.
    pub fn alloc(&mut self, tid: Pid, len: u64) -> u64 {
        let pid = self.k.threads[&tid].pid;
        let cur = self.cursor.entry(pid).or_insert(DATA + 0x100);
        let at = *cur;
        *cur += (len + 15) & !15;
        assert!(*cur <= DATA + DATA_LEN, "scratch area exhausted");
        at
    }

    /// Put `bytes` into user memory of `tid`; returns their address.
    pub fn put(&mut self, tid: Pid, bytes: &[u8]) -> u64 {
        let at = self.alloc(tid, bytes.len() as u64);
        self.k.uwrite(tid, at, bytes).expect("user write");
        at
    }

    /// Put a NUL-terminated string into user memory.
    pub fn s(&mut self, tid: Pid, text: &str) -> u64 {
        let mut b = text.as_bytes().to_vec();
        b.push(0);
        self.put(tid, &b)
    }

    pub fn get(&mut self, tid: Pid, addr: u64, len: usize) -> Vec<u8> {
        self.k.uread(tid, addr, len).expect("user read")
    }

    pub fn u64_at(&mut self, tid: Pid, addr: u64) -> u64 {
        u64::from_le_bytes(self.get(tid, addr, 8).try_into().unwrap())
    }

    pub fn u32_at(&mut self, tid: Pid, addr: u64) -> u32 {
        u32::from_le_bytes(self.get(tid, addr, 4).try_into().unwrap())
    }

    /// Everything the console printed.
    pub fn console(&self) -> String {
        self.k.hal.output()
    }

    // ---- common calls ----

    pub fn open(&mut self, tid: Pid, path: &str, flags: u32, mode: u32) -> i64 {
        let p = self.s(tid, path);
        self.sys(tid, Sys::Openat, &[abi::AT_FDCWD as u64, p, flags as u64, mode as u64])
    }

    pub fn write(&mut self, tid: Pid, fd: i64, data: &[u8]) -> i64 {
        let p = self.put(tid, data);
        self.sys(tid, Sys::Write, &[fd as u64, p, data.len() as u64])
    }

    /// Read up to `len` bytes; `Err` is the errno (negative).
    pub fn read(&mut self, tid: Pid, fd: i64, len: usize) -> Result<Vec<u8>, i64> {
        let p = self.alloc(tid, len as u64);
        let n = self.sys(tid, Sys::Read, &[fd as u64, p, len as u64]);
        if n < 0 { Err(n) } else { Ok(self.get(tid, p, n as usize)) }
    }

    /// The whole contents of a file.
    pub fn slurp(&mut self, tid: Pid, path: &str) -> Vec<u8> {
        let fd = self.open(tid, path, 0, 0);
        assert!(fd >= 0, "open {path}: {fd}");
        let mut out = Vec::new();
        loop {
            let chunk = self.read(tid, fd, 512).expect("read");
            if chunk.is_empty() {
                break;
            }
            out.extend(chunk);
        }
        self.sys(tid, Sys::Close, &[fd as u64]);
        out
    }

    /// `fork`: returns the child's pid (the child sees 0).
    pub fn fork(&mut self, tid: Pid) -> Pid {
        let child = self.sys(tid, Sys::Clone, &[abi::SIGCHLD as u64, 0, 0, 0, 0]);
        assert!(child > 0, "fork: {child}");
        self.pump();
        assert_eq!(self.ret(child as Pid), Some(0));
        child as Pid
    }

    /// A new thread in `tid`'s process, with the tid word at `ctid`.
    pub fn thread(&mut self, tid: Pid, ctid: u64) -> Pid {
        let flags =
            abi::CLONE_VM | abi::CLONE_FS | abi::CLONE_FILES | abi::CLONE_SIGHAND | abi::CLONE_THREAD | abi::CLONE_PARENT_SETTID | abi::CLONE_CHILD_CLEARTID;
        let stack = DATA + DATA_LEN - 0x100;
        let args = if F::ARCH == Arch::X86_64 { [flags, stack, ctid, ctid, 0] } else { [flags, stack, ctid, 0, ctid] };
        let child = self.sys(tid, Sys::Clone, &args);
        assert!(child > 0, "clone: {child}");
        self.pump();
        child as Pid
    }

    /// `wait4(pid)`: `(pid, status)` or the errno; `None` if it blocked.
    pub fn wait4(&mut self, tid: Pid, pid: i64, options: u64) -> Option<(i64, u32)> {
        let st = self.alloc(tid, 4);
        let r = self.try_sys(tid, Sys::Wait4, &[pid as u64, st, options, 0])?;
        Some((r, if r > 0 { self.u32_at(tid, st) } else { 0 }))
    }
}

pub fn err(e: Errno) -> i64 {
    -(e.0 as i64)
}

/// Instantiate a generic test for both architectures.
macro_rules! both_arches {
    ($($name:ident),+ $(,)?) => {
        mod x86_64 {
            $(#[test] fn $name() { super::$name::<crate::arch::X86Frame>(); })+
        }
        mod aarch64 {
            $(#[test] fn $name() { super::$name::<crate::arch::Aarch64Frame>(); })+
        }
    };
}
pub(crate) use both_arches;

fn boot_gives_init_the_linux_initial_stack<F: TestFrame>() {
    let mut sim = Sim::<F>::boot_with("init=/bin/init mos.x=1 LANG=C -- one \"two words\"");
    let t = &sim.k.threads[&1];
    assert_eq!((t.frame.pc(), t.state), (ENTRY, State::Running));
    let sp = t.frame.sp();
    assert_eq!(sp % 16, 0);
    assert_eq!(sim.u64_at(1, sp), 3, "argc");
    let arg = |sim: &mut Sim<F>, i: u64| {
        let p = sim.u64_at(1, sp + 8 + 8 * i);
        String::from_utf8(sim.k.ustr(1, p).unwrap()).unwrap()
    };
    assert_eq!([arg(&mut sim, 0), arg(&mut sim, 1), arg(&mut sim, 2)], ["/bin/init", "one", "two words"]);
    assert_eq!(sim.u64_at(1, sp + 8 + 8 * 3), 0, "argv terminator");
    // the environment, then the auxiliary vector
    let mut at = sp + 8 * 5;
    let mut env = Vec::new();
    loop {
        let p = sim.u64_at(1, at);
        at += 8;
        if p == 0 {
            break;
        }
        env.push(String::from_utf8(sim.k.ustr(1, p).unwrap()).unwrap());
    }
    assert!(env.contains(&"LANG=C".to_string()) && env.contains(&"HOME=/".to_string()), "{env:?}");
    let mut auxv = BTreeMap::new();
    loop {
        let (k, v) = (sim.u64_at(1, at), sim.u64_at(1, at + 8));
        at += 16;
        if k == abi::AT_NULL {
            break;
        }
        auxv.insert(k, v);
    }
    assert_eq!(auxv[&abi::AT_PAGESZ], 4096);
    assert_eq!(auxv[&abi::AT_ENTRY], ENTRY);
    assert_eq!(auxv[&abi::AT_PHNUM], 2);
    assert_eq!(auxv[&abi::AT_HWCAP], 3);
    let execfn = sim.k.ustr(1, auxv[&abi::AT_EXECFN]).unwrap();
    assert_eq!(execfn, b"/bin/init");
    assert_ne!(sim.get(1, auxv[&abi::AT_RANDOM], 16), [0; 16]);
    // the same vector through /proc and prctl
    let file = sim.slurp(1, "/proc/self/auxv");
    assert_eq!(file.len(), (auxv.len() + 1) * 16);
    let buf = sim.alloc(1, 512);
    assert_eq!(sim.sys(1, Sys::Prctl, &[abi::PR_GET_AUXV, buf, 512]), file.len() as i64);
    assert_eq!(sim.get(1, buf, file.len()), file);
    let log = sim.console();
    assert!(log.contains("[mos] initramfs: 9 entries") && log.contains("[mos] init: /bin/init"), "{log}");
}

fn boot_fails_without_an_init<F: TestFrame>() {
    let mut frames = FrameAlloc::new(0x10_0000, 0x200_0000);
    frames.add_free(0x10_0000, 0x200_0000);
    let mut k = Kernel::new(FakeHal::<F>::default(), frames, 0);
    assert_eq!(k.boot(initramfs(F::ARCH), &Cmdline::parse("init=/bin/missing")), Err(Errno::ENOENT));
    let mut k = Kernel::new(FakeHal::<F>::default(), FrameAlloc::new(0, 0), 0);
    // no default init in an empty initramfs
    assert_eq!(k.boot(&[], &Cmdline::parse("")), Err(Errno::ENOENT));
}

fn init_exiting_powers_the_machine_off<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    assert_eq!(sim.try_sys(1, Sys::ExitGroup, &[7]), None);
    sim.pump();
    assert_eq!(sim.shutdown, Some(7));
    assert!(sim.console().contains("init exited: code=7"));
}

both_arches!(boot_gives_init_the_linux_initial_stack, boot_fails_without_an_init, init_exiting_powers_the_machine_off);
