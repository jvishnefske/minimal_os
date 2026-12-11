//! Per-architecture user register frames and trap decoding.
//!
//! The frames are plain `#[repr(C)]` data: the kernel's assembly stubs save
//! and restore them by offset, and everything else (syscall argument
//! decoding, `clone`, signal frames) is portable code tested on the host.

use alloc::vec::Vec;

/// The architectures the kernel runs on. Syscall numbers, some struct
/// layouts and the page-table entry format depend on it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arch {
    /// x86_64 (`syscall`, 4-level paging).
    X86_64,
    /// aarch64 (`svc 0`, 4 KiB granule, 48-bit VA).
    Aarch64,
}

/// Why user mode was left.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Trap {
    /// A system call (`syscall` / `svc 0`).
    Syscall,
    /// A page fault at `addr`.
    PageFault {
        /// faulting address
        addr: u64,
        /// the access was a write
        write: bool,
        /// the access was an instruction fetch
        exec: bool,
    },
    /// A device interrupt (the timer) arrived while in user mode.
    Irq,
    /// Any other synchronous exception, as the signal Linux would raise.
    Fault {
        /// signal number (`SIGILL`, `SIGFPE`, `SIGTRAP`, `SIGSEGV`, `SIGBUS`)
        signo: i32,
        /// address reported in `si_addr`
        addr: u64,
    },
}

/// User-mode register state of one thread.
pub trait UserFrame: Clone {
    /// Which architecture this frame belongs to.
    const ARCH: Arch;
    /// Length of the syscall instruction, for restarting a call.
    const SYSCALL_INSN_LEN: u64;
    /// Whether a call's return address lives on the stack (x86) or in a link
    /// register (aarch64).
    const RET_ADDR_ON_STACK: bool;
    /// Bytes below the stack pointer a signal frame must not touch.
    const RED_ZONE: u64;

    /// A frame that starts executing at `entry` with stack pointer `sp`.
    fn new_user(entry: u64, sp: u64) -> Self;
    /// Program counter.
    fn pc(&self) -> u64;
    /// Set the program counter.
    fn set_pc(&mut self, pc: u64);
    /// Stack pointer.
    fn sp(&self) -> u64;
    /// Set the stack pointer.
    fn set_sp(&mut self, sp: u64);
    /// Thread pointer (FS base / `TPIDR_EL0`).
    fn tls(&self) -> u64;
    /// Set the thread pointer.
    fn set_tls(&mut self, tls: u64);
    /// The syscall number of the trap this frame was saved at.
    fn syscall_nr(&self) -> u64;
    /// The six syscall arguments.
    fn syscall_args(&self) -> [u64; 6];
    /// Set the syscall return value.
    fn set_ret(&mut self, v: u64);
    /// Set the first three function arguments and whatever else the ABI
    /// promises a function on entry (signal handler entry).
    fn set_args(&mut self, a0: u64, a1: u64, a2: u64);
    /// Set the link register (no-op where the return address is on the stack).
    fn set_link(&mut self, ra: u64);
    /// Decode the trap this frame was saved at.
    fn trap(&self) -> Trap;
    /// The frame as words, for a signal frame on the user stack.
    fn to_words(&self) -> Vec<u64>;
    /// Restore from [`UserFrame::to_words`] output that user code may have
    /// modified: privileged state is sanitized. Returns false if `w` is short.
    fn restore_words(&mut self, w: &[u64]) -> bool;
}

/// Indices into [`X86Frame::regs`]. The assembly in the kernel uses the same
/// numbers.
pub mod x86 {
    #![allow(missing_docs)]
    pub const RAX: usize = 0;
    pub const RBX: usize = 1;
    pub const RCX: usize = 2;
    pub const RDX: usize = 3;
    pub const RSI: usize = 4;
    pub const RDI: usize = 5;
    pub const RBP: usize = 6;
    pub const R8: usize = 7;
    pub const R9: usize = 8;
    pub const R10: usize = 9;
    pub const R11: usize = 10;
    pub const R12: usize = 11;
    pub const R13: usize = 12;
    pub const R14: usize = 13;
    pub const R15: usize = 14;
    pub const RIP: usize = 15;
    pub const RFLAGS: usize = 16;
    pub const RSP: usize = 17;
    pub const FS_BASE: usize = 18;
    /// Trap vector; [`VEC_SYSCALL`] for the `syscall` instruction.
    pub const VECTOR: usize = 19;
    pub const ERROR: usize = 20;
    pub const CR2: usize = 21;
    pub const NREGS: usize = 22;
    pub const VEC_SYSCALL: u64 = 0x100;
    /// Byte offset of the FXSAVE area inside the frame.
    pub const FX_OFFSET: usize = NREGS * 8;
}

/// The 512-byte FXSAVE area (x87, MMX and SSE state).
#[derive(Clone)]
#[repr(C, align(16))]
pub struct FxArea(pub [u8; 512]);

/// x86_64 user state.
#[derive(Clone)]
#[repr(C)]
pub struct X86Frame {
    /// General registers and trap information, indexed by [`x86`].
    pub regs: [u64; x86::NREGS],
    /// FPU/SSE state, saved with `fxsave64`.
    pub fx: FxArea,
}

/// RFLAGS bits user code may set: CF PF AF ZF SF TF DF OF.
const X86_USER_FLAGS: u64 = 0xDD5;
/// Addresses at or above this are not canonical user addresses.
const X86_USER_LIMIT: u64 = 1 << 47;
/// Interrupts enabled plus the always-one bit.
const X86_FIXED_FLAGS: u64 = 0x202;

impl UserFrame for X86Frame {
    const ARCH: Arch = Arch::X86_64;
    const SYSCALL_INSN_LEN: u64 = 2;
    const RET_ADDR_ON_STACK: bool = true;
    const RED_ZONE: u64 = 128;

    fn new_user(entry: u64, sp: u64) -> Self {
        let mut f = X86Frame { regs: [0; x86::NREGS], fx: FxArea([0; 512]) };
        f.regs[x86::RIP] = entry;
        f.regs[x86::RSP] = sp;
        f.regs[x86::RFLAGS] = X86_FIXED_FLAGS;
        // FCW = 0x37f (all x87 exceptions masked), MXCSR = 0x1f80 (ditto)
        f.fx.0[0..2].copy_from_slice(&0x037fu16.to_le_bytes());
        f.fx.0[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
        f
    }
    fn pc(&self) -> u64 {
        self.regs[x86::RIP]
    }
    fn set_pc(&mut self, pc: u64) {
        // iretq to a non-canonical address would fault in the kernel
        self.regs[x86::RIP] = if pc < X86_USER_LIMIT { pc } else { 0 };
    }
    fn sp(&self) -> u64 {
        self.regs[x86::RSP]
    }
    fn set_sp(&mut self, sp: u64) {
        self.regs[x86::RSP] = sp;
    }
    fn tls(&self) -> u64 {
        self.regs[x86::FS_BASE]
    }
    fn set_tls(&mut self, tls: u64) {
        // a non-canonical FS base would fault in the kernel's wrmsr
        self.regs[x86::FS_BASE] = if tls < X86_USER_LIMIT { tls } else { 0 };
    }
    fn syscall_nr(&self) -> u64 {
        self.regs[x86::RAX]
    }
    fn syscall_args(&self) -> [u64; 6] {
        let r = &self.regs;
        [r[x86::RDI], r[x86::RSI], r[x86::RDX], r[x86::R10], r[x86::R8], r[x86::R9]]
    }
    fn set_ret(&mut self, v: u64) {
        self.regs[x86::RAX] = v;
    }
    fn set_args(&mut self, a0: u64, a1: u64, a2: u64) {
        // a handler starts with the direction flag clear, as the ABI requires
        self.regs[x86::RFLAGS] = X86_FIXED_FLAGS;
        self.regs[x86::RDI] = a0;
        self.regs[x86::RSI] = a1;
        self.regs[x86::RDX] = a2;
    }
    fn set_link(&mut self, _ra: u64) {}
    fn trap(&self) -> Trap {
        let (vec, err, cr2) = (self.regs[x86::VECTOR], self.regs[x86::ERROR], self.regs[x86::CR2]);
        let fault = |signo| Trap::Fault { signo, addr: self.regs[x86::RIP] };
        match vec {
            x86::VEC_SYSCALL => Trap::Syscall,
            14 => Trap::PageFault { addr: cr2, write: err & 2 != 0, exec: err & 0x10 != 0 },
            32..=255 => Trap::Irq,
            0 | 16 | 19 => fault(crate::abi::SIGFPE),
            1 | 3 => fault(crate::abi::SIGTRAP),
            6 => fault(crate::abi::SIGILL),
            17 => fault(crate::abi::SIGBUS),
            // #GP, #SS, #NP and the rest: Linux reports SIGSEGV with no address
            _ => Trap::Fault { signo: crate::abi::SIGSEGV, addr: 0 },
        }
    }
    fn to_words(&self) -> Vec<u64> {
        let mut w = self.regs.to_vec();
        w.extend(self.fx.0.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap_or([0; 8]))));
        w
    }
    fn restore_words(&mut self, w: &[u64]) -> bool {
        if w.len() < x86::NREGS + 64 {
            return false;
        }
        self.regs.copy_from_slice(&w[..x86::NREGS]);
        self.regs[x86::RFLAGS] = (self.regs[x86::RFLAGS] & X86_USER_FLAGS & !0x100) | X86_FIXED_FLAGS;
        let (pc, tls) = (self.regs[x86::RIP], self.regs[x86::FS_BASE]);
        self.set_pc(pc);
        self.set_tls(tls);
        for (c, v) in self.fx.0.chunks_exact_mut(8).zip(&w[x86::NREGS..]) {
            c.copy_from_slice(&v.to_le_bytes());
        }
        // reserved MXCSR bits would fault in fxrstor
        let mxcsr = u32::from_le_bytes([self.fx.0[24], self.fx.0[25], self.fx.0[26], self.fx.0[27]]) & 0xffff;
        self.fx.0[24..28].copy_from_slice(&mxcsr.to_le_bytes());
        true
    }
}

/// Indices into [`Aarch64Frame::regs`]. The assembly in the kernel uses the
/// same numbers.
pub mod a64 {
    #![allow(missing_docs)]
    /// x0..x30 are indices 0..=30.
    pub const LR: usize = 30;
    pub const SP: usize = 31;
    pub const PC: usize = 32;
    pub const PSTATE: usize = 33;
    pub const TPIDR: usize = 34;
    pub const ESR: usize = 35;
    pub const FAR: usize = 36;
    /// 0: synchronous exception, 1: IRQ.
    pub const KIND: usize = 37;
    pub const NREGS: usize = 38;
    /// Byte offset of the vector registers inside the frame.
    pub const FP_OFFSET: usize = NREGS * 8;
    /// v0..v31 as 64 words, then FPCR and FPSR.
    pub const NFP: usize = 66;
}

/// aarch64 user state.
#[derive(Clone)]
#[repr(C, align(16))]
pub struct Aarch64Frame {
    /// General registers and trap information, indexed by [`a64`].
    pub regs: [u64; a64::NREGS],
    /// v0..v31 (two words each), FPCR, FPSR.
    pub fp: [u64; a64::NFP],
}

impl UserFrame for Aarch64Frame {
    const ARCH: Arch = Arch::Aarch64;
    const SYSCALL_INSN_LEN: u64 = 4;
    const RET_ADDR_ON_STACK: bool = false;
    const RED_ZONE: u64 = 0;

    fn new_user(entry: u64, sp: u64) -> Self {
        let mut f = Aarch64Frame { regs: [0; a64::NREGS], fp: [0; a64::NFP] };
        f.regs[a64::PC] = entry;
        f.regs[a64::SP] = sp;
        f
    }
    fn pc(&self) -> u64 {
        self.regs[a64::PC]
    }
    fn set_pc(&mut self, pc: u64) {
        self.regs[a64::PC] = pc;
    }
    fn sp(&self) -> u64 {
        self.regs[a64::SP]
    }
    fn set_sp(&mut self, sp: u64) {
        self.regs[a64::SP] = sp;
    }
    fn tls(&self) -> u64 {
        self.regs[a64::TPIDR]
    }
    fn set_tls(&mut self, tls: u64) {
        self.regs[a64::TPIDR] = tls;
    }
    fn syscall_nr(&self) -> u64 {
        self.regs[8]
    }
    fn syscall_args(&self) -> [u64; 6] {
        let r = &self.regs;
        [r[0], r[1], r[2], r[3], r[4], r[5]]
    }
    fn set_ret(&mut self, v: u64) {
        self.regs[0] = v;
    }
    fn set_args(&mut self, a0: u64, a1: u64, a2: u64) {
        self.regs[0] = a0;
        self.regs[1] = a1;
        self.regs[2] = a2;
    }
    fn set_link(&mut self, ra: u64) {
        self.regs[a64::LR] = ra;
    }
    fn trap(&self) -> Trap {
        if self.regs[a64::KIND] == 1 {
            return Trap::Irq;
        }
        let (esr, far) = (self.regs[a64::ESR], self.regs[a64::FAR]);
        let fault = |signo| Trap::Fault { signo, addr: self.regs[a64::PC] };
        match esr >> 26 {
            0x15 => Trap::Syscall,
            0x20 => Trap::PageFault { addr: far, write: false, exec: true },
            0x24 => Trap::PageFault { addr: far, write: esr & (1 << 6) != 0, exec: false },
            0x22 | 0x26 => Trap::Fault { signo: crate::abi::SIGBUS, addr: far },
            0x2c => fault(crate::abi::SIGFPE),
            0x3c | 0x30 | 0x32 | 0x34 => fault(crate::abi::SIGTRAP),
            _ => fault(crate::abi::SIGILL),
        }
    }
    fn to_words(&self) -> Vec<u64> {
        let mut w = self.regs.to_vec();
        w.extend_from_slice(&self.fp);
        w
    }
    fn restore_words(&mut self, w: &[u64]) -> bool {
        if w.len() < a64::NREGS + a64::NFP {
            return false;
        }
        self.regs.copy_from_slice(&w[..a64::NREGS]);
        // keep only the condition flags: EL0t, interrupts enabled
        self.regs[a64::PSTATE] &= 0xf000_0000;
        self.fp.copy_from_slice(&w[a64::NREGS..a64::NREGS + a64::NFP]);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_layouts_match_the_assembly_offsets() {
        assert_eq!(core::mem::offset_of!(X86Frame, fx), x86::FX_OFFSET);
        assert_eq!(x86::FX_OFFSET % 16, 0);
        assert_eq!(core::mem::offset_of!(Aarch64Frame, fp), a64::FP_OFFSET);
        assert_eq!(a64::FP_OFFSET % 16, 0);
    }

    #[test]
    fn x86_syscall_arguments_follow_the_linux_abi() {
        let mut f = X86Frame::new_user(0x1000, 0x2000);
        f.regs[x86::RAX] = 1;
        f.regs[x86::RDI] = 10;
        f.regs[x86::RSI] = 11;
        f.regs[x86::RDX] = 12;
        f.regs[x86::R10] = 13;
        f.regs[x86::R8] = 14;
        f.regs[x86::R9] = 15;
        assert_eq!(f.syscall_nr(), 1);
        assert_eq!(f.syscall_args(), [10, 11, 12, 13, 14, 15]);
        f.set_ret(7);
        assert_eq!(f.regs[x86::RAX], 7);
        assert_eq!((f.pc(), f.sp()), (0x1000, 0x2000));
        f.set_tls(0x99);
        assert_eq!(f.tls(), 0x99);
    }

    #[test]
    fn aarch64_syscall_arguments_follow_the_linux_abi() {
        let mut f = Aarch64Frame::new_user(0x1000, 0x2000);
        f.regs[8] = 64;
        for i in 0..6 {
            f.regs[i] = 20 + i as u64;
        }
        assert_eq!(f.syscall_nr(), 64);
        assert_eq!(f.syscall_args(), [20, 21, 22, 23, 24, 25]);
        f.set_ret(3);
        assert_eq!(f.regs[0], 3);
        f.set_link(0x77);
        assert_eq!(f.regs[a64::LR], 0x77);
        f.set_args(1, 2, 3);
        assert_eq!(&f.regs[..3], &[1, 2, 3]);
    }

    #[test]
    fn x86_traps_decode() {
        let mut f = X86Frame::new_user(0x1000, 0);
        f.regs[x86::VECTOR] = x86::VEC_SYSCALL;
        assert_eq!(f.trap(), Trap::Syscall);
        f.regs[x86::VECTOR] = 14;
        f.regs[x86::ERROR] = 0x6;
        f.regs[x86::CR2] = 0xdead;
        assert_eq!(f.trap(), Trap::PageFault { addr: 0xdead, write: true, exec: false });
        f.regs[x86::ERROR] = 0x14;
        assert_eq!(f.trap(), Trap::PageFault { addr: 0xdead, write: false, exec: true });
        f.regs[x86::VECTOR] = 32;
        assert_eq!(f.trap(), Trap::Irq);
        f.regs[x86::VECTOR] = 6;
        assert_eq!(f.trap(), Trap::Fault { signo: crate::abi::SIGILL, addr: 0x1000 });
        f.regs[x86::VECTOR] = 0;
        assert_eq!(f.trap(), Trap::Fault { signo: crate::abi::SIGFPE, addr: 0x1000 });
        f.regs[x86::VECTOR] = 3;
        assert_eq!(f.trap(), Trap::Fault { signo: crate::abi::SIGTRAP, addr: 0x1000 });
        f.regs[x86::VECTOR] = 17;
        assert_eq!(f.trap(), Trap::Fault { signo: crate::abi::SIGBUS, addr: 0x1000 });
        f.regs[x86::VECTOR] = 13;
        assert_eq!(f.trap(), Trap::Fault { signo: crate::abi::SIGSEGV, addr: 0 });
    }

    #[test]
    fn aarch64_traps_decode() {
        let mut f = Aarch64Frame::new_user(0x1000, 0);
        f.regs[a64::ESR] = 0x15 << 26;
        assert_eq!(f.trap(), Trap::Syscall);
        f.regs[a64::ESR] = (0x24 << 26) | (1 << 6);
        f.regs[a64::FAR] = 0xbeef;
        assert_eq!(f.trap(), Trap::PageFault { addr: 0xbeef, write: true, exec: false });
        f.regs[a64::ESR] = 0x20 << 26;
        assert_eq!(f.trap(), Trap::PageFault { addr: 0xbeef, write: false, exec: true });
        f.regs[a64::ESR] = 0x3c << 26;
        assert_eq!(f.trap(), Trap::Fault { signo: crate::abi::SIGTRAP, addr: 0x1000 });
        f.regs[a64::ESR] = 0x26 << 26;
        assert_eq!(f.trap(), Trap::Fault { signo: crate::abi::SIGBUS, addr: 0xbeef });
        f.regs[a64::ESR] = 0x2c << 26;
        assert_eq!(f.trap(), Trap::Fault { signo: crate::abi::SIGFPE, addr: 0x1000 });
        f.regs[a64::ESR] = 0;
        assert_eq!(f.trap(), Trap::Fault { signo: crate::abi::SIGILL, addr: 0x1000 });
        f.regs[a64::KIND] = 1;
        assert_eq!(f.trap(), Trap::Irq);
    }

    #[test]
    fn signal_frames_round_trip_and_sanitize() {
        let mut f = X86Frame::new_user(0x1234, 0x5678);
        f.regs[x86::RBX] = 42;
        f.fx.0[100] = 9;
        let mut w = f.to_words();
        // user code tries to gain IOPL and clear IF
        w[x86::RFLAGS] = 0x3000 | 1;
        let mut g = X86Frame::new_user(0, 0);
        assert!(g.restore_words(&w));
        assert_eq!(g.regs[x86::RBX], 42);
        assert_eq!(g.regs[x86::RFLAGS], 0x203);
        assert_eq!(g.fx.0[100], 9);
        // non-canonical addresses would fault in the kernel on the way out
        w[x86::RIP] = 0xffff_8000_0000_0000;
        w[x86::FS_BASE] = 1 << 47;
        assert!(g.restore_words(&w));
        assert_eq!((g.pc(), g.tls()), (0, 0));
        assert!(!g.restore_words(&w[..10]));

        let mut a = Aarch64Frame::new_user(0x1234, 0x5678);
        a.regs[5] = 99;
        a.fp[3] = 7;
        let mut w = a.to_words();
        w[a64::PSTATE] = 0x8000_03c5; // N flag, but also EL1h with interrupts masked
        let mut b = Aarch64Frame::new_user(0, 0);
        assert!(b.restore_words(&w));
        assert_eq!((b.regs[5], b.fp[3], b.regs[a64::PSTATE]), (99, 7, 0x8000_0000));
        assert!(!b.restore_words(&w[..10]));
    }
}
