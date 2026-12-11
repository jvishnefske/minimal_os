//! Signals: dispositions, masks, handlers, frames and interrupted calls.

use super::*;

const HANDLER: u64 = 0x40_1800;
const RESTORER: u64 = 0x40_1900;

/// Install `handler` for `sig` with `flags` (plus `SA_RESTORER`).
fn sigaction<F: TestFrame>(sim: &mut Sim<F>, tid: Pid, sig: i32, handler: u64, flags: u64, mask: u64) -> i64 {
    let act = sim.put(tid, &[handler.to_le_bytes(), (flags | abi::SA_RESTORER).to_le_bytes(), RESTORER.to_le_bytes(), mask.to_le_bytes()].concat());
    sim.sys(tid, Sys::RtSigaction, &[sig as u64, act, 0, 8])
}

fn bit(sig: i32) -> u64 {
    1 << (sig - 1)
}

/// Return from the handler `tid` is in: `rt_sigreturn` with the stack
/// pointer where the handler found it (plus the popped return address on
/// x86_64).
fn sigreturn<F: TestFrame>(sim: &mut Sim<F>, tid: Pid, handler_sp: u64) {
    let t = sim.k.threads.get_mut(&tid).unwrap();
    t.frame.set_sp(if F::RET_ADDR_ON_STACK { handler_sp + 8 } else { handler_sp });
    sim.try_sys(tid, Sys::RtSigreturn, &[]);
    sim.pump();
}

fn handlers_run_and_return<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    assert_eq!(sigaction(&mut sim, 1, abi::SIGUSR1, HANDLER, abi::SA_SIGINFO, bit(abi::SIGUSR2)), 0);
    // reading the action back
    let old = sim.alloc(1, 32);
    assert_eq!(sim.sys(1, Sys::RtSigaction, &[abi::SIGUSR1 as u64, 0, old, 8]), 0);
    assert_eq!((sim.u64_at(1, old), sim.u64_at(1, old + 16), sim.u64_at(1, old + 24)), (HANDLER, RESTORER, bit(abi::SIGUSR2)));
    let before = sim.k.threads[&1].frame.clone();
    let (pc0, sp0) = (before.pc(), before.sp());
    // kill(self): the handler starts when the syscall returns
    assert_eq!(sim.sys(1, Sys::Kill, &[1, abi::SIGUSR1 as u64]), 0);
    sim.pump();
    let f = sim.k.threads[&1].frame.clone();
    assert_eq!((f.pc(), f.arg0()), (HANDLER, abi::SIGUSR1 as u64));
    let hsp = f.sp();
    assert!(hsp < sp0 - F::RED_ZONE && hsp % 16 == if F::RET_ADDR_ON_STACK { 8 } else { 0 }, "{hsp:#x}");
    if F::RET_ADDR_ON_STACK {
        assert_eq!(sim.u64_at(1, hsp), RESTORER);
    }
    // while it runs, the signal and the action's mask are blocked
    let set = sim.alloc(1, 8);
    assert_eq!(sim.sys(1, Sys::RtSigprocmask, &[0, 0, set, 8]), 0);
    assert_eq!(sim.u64_at(1, set), bit(abi::SIGUSR1) | bit(abi::SIGUSR2));
    sigreturn(&mut sim, 1, hsp);
    let after = &sim.k.threads[&1].frame;
    assert_eq!((after.pc(), after.sp()), (pc0, sp0));
    assert_eq!(after.ret(), 0, "the interrupted kill returned 0");
    assert_eq!(sim.sys(1, Sys::RtSigprocmask, &[0, 0, set, 8]), 0);
    assert_eq!(sim.u64_at(1, set), 0, "the mask is restored");
    // siginfo: si_signo, si_code (SI_USER = 0), sender pid
    assert_eq!(sim.sys(1, Sys::Tgkill, &[1, 1, abi::SIGUSR1 as u64]), 0);
    sim.pump();
    let f = sim.k.threads[&1].frame.clone();
    let info = f.regs_arg(1);
    assert_eq!(sim.u32_at(1, info), abi::SIGUSR1 as u32);
    assert!(sim.u32_at(1, info + 8) as i32 <= 0, "sent, not raised by a fault");
    sigreturn(&mut sim, 1, f.sp());
    // errors
    assert_eq!(sigaction(&mut sim, 1, abi::SIGKILL, HANDLER, 0, 0), err(Errno::EINVAL));
    assert_eq!(sigaction(&mut sim, 1, 99, HANDLER, 0, 0), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::RtSigaction, &[10, 0, 0, 4]), err(Errno::EINVAL), "sigset size");
    assert_eq!(sim.sys(1, Sys::Kill, &[1, 99]), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::Kill, &[999, 0]), err(Errno::ESRCH));
    assert_eq!(sim.sys(1, Sys::Kill, &[1, 0]), 0, "signal 0 only checks");
    assert_eq!(sim.sys(1, Sys::Tgkill, &[1, 999, 10]), err(Errno::ESRCH));
    // a corrupt frame at sigreturn kills the process
    let c = sim.fork(1);
    sim.k.threads.get_mut(&c).unwrap().frame.set_sp(0x10);
    sim.try_sys(c, Sys::RtSigreturn, &[]);
    assert_eq!(sim.wait4(1, -1, 0), Some((c as i64, abi::SIGSEGV as u32)));
}

fn masks_defer_delivery<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    sigaction(&mut sim, 1, abi::SIGUSR1, HANDLER, 0, 0);
    let set = sim.put(1, &bit(abi::SIGUSR1).to_le_bytes());
    let old = sim.alloc(1, 8);
    // SIG_BLOCK = 0
    assert_eq!(sim.sys(1, Sys::RtSigprocmask, &[0, set, old, 8]), 0);
    assert_eq!(sim.u64_at(1, old), 0);
    assert_eq!(sim.sys(1, Sys::Kill, &[1, abi::SIGUSR1 as u64]), 0);
    sim.pump();
    assert_eq!(sim.k.threads[&1].frame.pc(), ENTRY, "still blocked");
    let pending = sim.alloc(1, 8);
    assert_eq!(sim.sys(1, Sys::RtSigpending, &[pending, 8]), 0);
    assert_eq!(sim.u64_at(1, pending), bit(abi::SIGUSR1));
    // SIGKILL and SIGSTOP cannot be blocked
    let all = sim.put(1, &u64::MAX.to_le_bytes());
    assert_eq!(sim.sys(1, Sys::RtSigprocmask, &[2, all, 0, 8]), 0);
    assert_eq!(sim.sys(1, Sys::RtSigprocmask, &[0, 0, old, 8]), 0);
    assert_eq!(sim.u64_at(1, old) & (bit(abi::SIGKILL) | bit(abi::SIGSTOP)), 0);
    // SIG_UNBLOCK = 1: delivered now
    assert_eq!(sim.sys(1, Sys::RtSigprocmask, &[1, all, 0, 8]), 0);
    sim.pump();
    assert_eq!(sim.k.threads[&1].frame.pc(), HANDLER);
    assert_eq!(sim.sys(1, Sys::RtSigprocmask, &[7, all, 0, 8]), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::RtSigprocmask, &[0, 0x10, 0, 8]), err(Errno::EFAULT));
}

fn default_actions_and_ignoring<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    // SIGCHLD and SIGURG are ignored by default; SIGUSR1 terminates
    let c = sim.fork(1);
    for sig in [abi::SIGCHLD, abi::SIGURG, abi::SIGWINCH] {
        assert_eq!(sim.sys(1, Sys::Kill, &[c as u64, sig as u64]), 0);
    }
    sim.tick(c);
    assert_eq!(sim.state(c), Some(State::Running));
    // an ignored signal does nothing, and stays ignored across fork
    assert_eq!(sigaction(&mut sim, c, abi::SIGUSR1, abi::SIG_IGN, 0, 0), 0);
    let g = sim.fork(c);
    assert_eq!(sim.sys(1, Sys::Kill, &[g as u64, abi::SIGUSR1 as u64]), 0);
    sim.tick(g);
    assert_eq!(sim.state(g), Some(State::Running));
    // SIGKILL always works
    assert_eq!(sim.sys(1, Sys::Kill, &[g as u64, abi::SIGKILL as u64]), 0);
    sim.tick(g);
    assert!(sim.state(g).is_none());
    // kill(-1) reaches every process but init and the caller
    assert_eq!(sim.sys(1, Sys::Kill, &[(-1i64) as u64, abi::SIGTERM as u64]), 0);
    sim.tick(c);
    assert_eq!(sim.wait4(1, c as i64, 0), Some((c as i64, abi::SIGTERM as u32)));
    // init itself ignores signals it has no handler for
    assert_eq!(sim.sys(1, Sys::Kill, &[1, abi::SIGTERM as u64]), 0);
    sim.pump();
    assert_eq!((sim.state(1), sim.shutdown), (Some(State::Running), None));
    // a process group: kill(0) and kill(-pgid)
    let a = sim.fork(1);
    assert_eq!(sim.sys(a, Sys::Setpgid, &[0, 0]), 0);
    let b = sim.fork(a);
    assert_eq!(sim.sys(1, Sys::Kill, &[(-(a as i64)) as u64, abi::SIGHUP as u64]), 0);
    sim.tick(a);
    sim.tick(b);
    assert!(sim.state(b).is_none() && sim.k.procs[&a].threads.is_empty());
    assert_eq!(sim.sys(1, Sys::Kill, &[(-4242i64) as u64, 1]), err(Errno::ESRCH));
    // SA_RESETHAND: the handler runs once, then the default applies
    let c = sim.fork(1);
    sigaction(&mut sim, c, abi::SIGUSR2, HANDLER, abi::SA_RESETHAND | abi::SA_NODEFER, 0);
    sim.sys(c, Sys::Kill, &[c as u64, abi::SIGUSR2 as u64]);
    sim.pump();
    assert_eq!(sim.k.threads[&c].frame.pc(), HANDLER);
    sim.sys(c, Sys::Kill, &[c as u64, abi::SIGUSR2 as u64]);
    sim.pump();
    assert!(sim.state(c).is_none(), "not deferred, and the default action is to terminate");
}

fn the_alternate_stack<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let base = sim.alloc(1, 0x2000);
    let ss = sim.put(1, &[base.to_le_bytes(), 0u64.to_le_bytes(), 0x2000u64.to_le_bytes()].concat());
    let old = sim.alloc(1, 24);
    assert_eq!(sim.sys(1, Sys::Sigaltstack, &[ss, old]), 0);
    assert_eq!(sim.u32_at(1, old + 8) as u64, abi::SS_DISABLE);
    let small = sim.put(1, &[base.to_le_bytes(), 0u64.to_le_bytes(), 100u64.to_le_bytes()].concat());
    assert_eq!(sim.sys(1, Sys::Sigaltstack, &[small, 0]), err(Errno::ENOMEM));
    sigaction(&mut sim, 1, abi::SIGUSR1, HANDLER, abi::SA_ONSTACK | abi::SA_SIGINFO, 0);
    sigaction(&mut sim, 1, abi::SIGUSR2, HANDLER, 0, 0);
    sim.sys(1, Sys::Kill, &[1, abi::SIGUSR1 as u64]);
    sim.pump();
    let hsp = sim.k.threads[&1].frame.sp();
    assert!((base..base + 0x2000).contains(&hsp), "{hsp:#x}");
    // on it: reported, cannot be changed, and a nested handler stays on it
    assert_eq!(sim.sys(1, Sys::Sigaltstack, &[0, old]), 0);
    assert_eq!(sim.u32_at(1, old + 8) as u64, abi::SS_ONSTACK);
    assert_eq!(sim.sys(1, Sys::Sigaltstack, &[ss, 0]), err(Errno::EPERM));
    sim.sys(1, Sys::Kill, &[1, abi::SIGUSR2 as u64]);
    sim.pump();
    let nested = sim.k.threads[&1].frame.sp();
    assert!((base..hsp).contains(&nested), "{nested:#x}");
    sigreturn(&mut sim, 1, nested);
    sigreturn(&mut sim, 1, hsp);
    assert_eq!(sim.k.threads[&1].frame.pc(), ENTRY);
    // a handler whose frame does not fit anywhere: SIGSEGV, fatal
    let c = sim.fork(1);
    sigaction(&mut sim, c, abi::SIGUSR2, HANDLER, 0, 0);
    sim.k.threads.get_mut(&c).unwrap().frame.set_sp(0x2000);
    sim.sys(1, Sys::Kill, &[c as u64, abi::SIGUSR2 as u64]);
    sim.tick(c);
    assert_eq!(sim.wait4(1, -1, 0), Some((c as i64, abi::SIGSEGV as u32)));
}

fn faults_carry_the_address_and_are_fatal_without_a_handler<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let c = sim.fork(1);
    sigaction(&mut sim, c, abi::SIGSEGV, HANDLER, abi::SA_SIGINFO, 0);
    sim.pump();
    sim.k.threads.get_mut(&c).unwrap().frame.set_page_fault(0x1230, true);
    sim.k.handle_trap(c);
    sim.pump();
    let f = sim.k.threads[&c].frame.clone();
    assert_eq!((f.pc(), f.arg0()), (HANDLER, abi::SIGSEGV as u64));
    let info = f.regs_arg(1);
    assert_eq!((sim.u32_at(c, info + 8), sim.u64_at(c, info + 16)), (1, 0x1230), "SEGV_MAPERR, si_addr");
    // a second fault while SIGSEGV is blocked in its own handler kills
    sim.k.threads.get_mut(&c).unwrap().frame.set_page_fault(0x1230, true);
    sim.k.handle_trap(c);
    sim.pump();
    assert_eq!(sim.wait4(1, -1, 0), Some((c as i64, abi::SIGSEGV as u32)));
}

fn signals_interrupt_blocking_calls<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let c = sim.fork(1);
    sigaction(&mut sim, c, abi::SIGUSR1, HANDLER, 0, 0);
    let fds = sim.alloc(c, 8);
    sim.sys(c, Sys::Pipe2, &[fds, 0]);
    let r = sim.u32_at(c, fds) as u64;
    let buf = sim.alloc(c, 8);
    // without SA_RESTART: EINTR, seen once the handler returns
    assert_eq!(sim.try_sys(c, Sys::Read, &[r, buf, 8]), None);
    sim.sys(1, Sys::Kill, &[c as u64, abi::SIGUSR1 as u64]);
    sim.pump();
    let f = sim.k.threads[&c].frame.clone();
    assert_eq!(f.pc(), HANDLER);
    sigreturn(&mut sim, c, f.sp());
    assert_eq!(sim.ret(c), Some(err(Errno::EINTR)));
    // with SA_RESTART the read is restarted: the saved pc points at the syscall instruction again
    sigaction(&mut sim, c, abi::SIGUSR1, HANDLER, abi::SA_RESTART, 0);
    let pc = sim.k.threads[&c].frame.pc();
    assert_eq!(sim.try_sys(c, Sys::Read, &[r, buf, 8]), None);
    sim.sys(1, Sys::Kill, &[c as u64, abi::SIGUSR1 as u64]);
    sim.pump();
    let f = sim.k.threads[&c].frame.clone();
    sigreturn(&mut sim, c, f.sp());
    assert_eq!(sim.k.threads[&c].frame.pc(), pc - F::SYSCALL_INSN_LEN);
    // a sleep is never restarted
    let req = sim.put(c, &[10u64.to_le_bytes(), 0u64.to_le_bytes()].concat());
    assert_eq!(sim.try_sys(c, Sys::ClockNanosleep, &[abi::CLOCK_MONOTONIC, 0, req, 0]), None);
    sim.sys(1, Sys::Kill, &[c as u64, abi::SIGUSR1 as u64]);
    sim.pump();
    let f = sim.k.threads[&c].frame.clone();
    sigreturn(&mut sim, c, f.sp());
    assert_eq!(sim.ret(c), Some(err(Errno::EINTR)));
    // a futex wait is interrupted too, and leaves the queue
    let word = sim.put(c, &0u32.to_le_bytes());
    assert_eq!(sim.try_sys(c, Sys::Futex, &[word, abi::FUTEX_WAIT, 0, 0]), None);
    sim.sys(1, Sys::Kill, &[c as u64, abi::SIGUSR1 as u64]);
    sim.pump();
    assert_eq!(sim.k.threads[&c].frame.pc(), HANDLER);
    assert!(sim.k.futexes.is_empty());
    // SIGCHLD wakes a parent's wait
    let f = sim.k.threads[&c].frame.clone();
    sigreturn(&mut sim, c, f.sp());
    sim.sys(1, Sys::Kill, &[c as u64, abi::SIGKILL as u64]);
    sim.tick(c);
    assert_eq!(sim.wait4(1, -1, 0), Some((c as i64, abi::SIGKILL as u32)));
}

fn waiting_for_signals<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let c = sim.fork(1);
    // rt_sigtimedwait takes a blocked signal without running a handler
    let set = sim.put(c, &bit(abi::SIGUSR1).to_le_bytes());
    assert_eq!(sim.sys(c, Sys::RtSigprocmask, &[0, set, 0, 8]), 0);
    let info = sim.alloc(c, 128);
    let zero = sim.put(c, &[0u8; 16]);
    assert_eq!(sim.sys(c, Sys::RtSigtimedwait, &[set, info, zero, 8]), err(Errno::EAGAIN), "a zero timeout polls");
    assert_eq!(sim.try_sys(c, Sys::RtSigtimedwait, &[set, info, 0, 8]), None);
    sim.sys(1, Sys::Kill, &[c as u64, abi::SIGUSR1 as u64]);
    assert_eq!(sim.woke(c), abi::SIGUSR1 as i64);
    assert_eq!(sim.u32_at(c, info), abi::SIGUSR1 as u32);
    let ts = sim.put(c, &[0u64.to_le_bytes(), 1_000_000u64.to_le_bytes()].concat());
    assert_eq!(sim.try_sys(c, Sys::RtSigtimedwait, &[set, info, ts, 8]), None);
    sim.advance(2_000_000);
    assert_eq!(sim.woke(c), err(Errno::EAGAIN));
    // rt_sigsuspend swaps the mask, waits for a handler to run, and restores it
    sigaction(&mut sim, c, abi::SIGUSR1, HANDLER, 0, 0);
    let none = sim.put(c, &0u64.to_le_bytes());
    assert_eq!(sim.try_sys(c, Sys::RtSigsuspend, &[none, 8]), None);
    sim.sys(1, Sys::Kill, &[c as u64, abi::SIGUSR1 as u64]);
    sim.pump();
    let f = sim.k.threads[&c].frame.clone();
    assert_eq!(f.pc(), HANDLER);
    sigreturn(&mut sim, c, f.sp());
    assert_eq!(sim.ret(c), Some(err(Errno::EINTR)));
    let cur = sim.alloc(c, 8);
    sim.sys(c, Sys::RtSigprocmask, &[0, 0, cur, 8]);
    assert_eq!(sim.u64_at(c, cur), bit(abi::SIGUSR1), "the original mask is back");
    if F::ARCH == Arch::X86_64 {
        assert_eq!(sim.try_sys(c, Sys::Pause, &[]), None);
        assert!(sim.blocked(c));
    }
}

fn ctrl_c_on_the_console_signals_the_foreground_group<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let c = sim.fork(1);
    assert_eq!(sim.sys(c, Sys::Setpgid, &[0, 0]), 0);
    let pg = sim.put(c, &(c as u32).to_le_bytes());
    assert_eq!(sim.sys(c, Sys::Ioctl, &[0, abi::TIOCSPGRP, pg]), 0);
    let buf = sim.alloc(c, 8);
    assert_eq!(sim.try_sys(c, Sys::Read, &[0, buf, 8]), None);
    sim.k.hal.input.push_back(3);
    sim.pump();
    assert_eq!(sim.wait4(1, -1, 0), Some((c as i64, abi::SIGINT as u32)));
    assert!(sim.console().contains("^C"));
}

both_arches!(
    handlers_run_and_return,
    masks_defer_delivery,
    default_actions_and_ignoring,
    the_alternate_stack,
    faults_carry_the_address_and_are_fatal_without_a_handler,
    signals_interrupt_blocking_calls,
    waiting_for_signals,
    ctrl_c_on_the_console_signals_the_foreground_group,
);
