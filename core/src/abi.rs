//! Linux user ABI constants and structure layouts.
//!
//! Structures are written field by field into byte buffers, so no layout is
//! taken on trust from the compiler, and the two architectures' differences
//! (`struct stat`, `O_*` flags, `epoll_event` packing) are explicit.

use alloc::vec::Vec;

use crate::arch::Arch;

#[allow(missing_docs)]
mod consts {
    pub const SIGHUP: i32 = 1;
    pub const SIGINT: i32 = 2;
    pub const SIGQUIT: i32 = 3;
    pub const SIGILL: i32 = 4;
    pub const SIGTRAP: i32 = 5;
    pub const SIGABRT: i32 = 6;
    pub const SIGBUS: i32 = 7;
    pub const SIGFPE: i32 = 8;
    pub const SIGKILL: i32 = 9;
    pub const SIGUSR1: i32 = 10;
    pub const SIGSEGV: i32 = 11;
    pub const SIGUSR2: i32 = 12;
    pub const SIGPIPE: i32 = 13;
    pub const SIGALRM: i32 = 14;
    pub const SIGTERM: i32 = 15;
    pub const SIGCHLD: i32 = 17;
    pub const SIGCONT: i32 = 18;
    pub const SIGSTOP: i32 = 19;
    pub const SIGTSTP: i32 = 20;
    pub const SIGTTIN: i32 = 21;
    pub const SIGTTOU: i32 = 22;
    pub const SIGURG: i32 = 23;
    pub const SIGWINCH: i32 = 28;
    pub const NSIG: i32 = 64;

    pub const SIG_DFL: u64 = 0;
    pub const SIG_IGN: u64 = 1;
    pub const SA_NOCLDSTOP: u64 = 1;
    pub const SA_NOCLDWAIT: u64 = 2;
    pub const SA_SIGINFO: u64 = 4;
    pub const SA_RESTORER: u64 = 0x0400_0000;
    pub const SA_ONSTACK: u64 = 0x0800_0000;
    pub const SA_RESTART: u64 = 0x1000_0000;
    pub const SA_NODEFER: u64 = 0x4000_0000;
    pub const SA_RESETHAND: u64 = 0x8000_0000;
    pub const SS_ONSTACK: u64 = 1;
    pub const SS_DISABLE: u64 = 2;
    pub const MINSIGSTKSZ: u64 = 2048;

    pub const O_ACCMODE: u32 = 3;
    pub const O_WRONLY: u32 = 1;
    pub const O_RDWR: u32 = 2;
    pub const O_CREAT: u32 = 0o100;
    pub const O_EXCL: u32 = 0o200;
    pub const O_NOCTTY: u32 = 0o400;
    pub const O_TRUNC: u32 = 0o1000;
    pub const O_APPEND: u32 = 0o2000;
    pub const O_NONBLOCK: u32 = 0o4000;
    pub const O_CLOEXEC: u32 = 0o2000000;
    pub const O_PATH: u32 = 0o10000000;

    pub const AT_FDCWD: i32 = -100;
    pub const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
    pub const AT_REMOVEDIR: u32 = 0x200;
    pub const AT_SYMLINK_FOLLOW: u32 = 0x400;
    pub const AT_EMPTY_PATH: u32 = 0x1000;

    pub const S_IFMT: u32 = 0o170000;
    pub const S_IFSOCK: u32 = 0o140000;
    pub const S_IFLNK: u32 = 0o120000;
    pub const S_IFREG: u32 = 0o100000;
    pub const S_IFBLK: u32 = 0o060000;
    pub const S_IFDIR: u32 = 0o040000;
    pub const S_IFCHR: u32 = 0o020000;
    pub const S_IFIFO: u32 = 0o010000;

    pub const DT_FIFO: u8 = 1;
    pub const DT_CHR: u8 = 2;
    pub const DT_BLK: u8 = 6;
    pub const DT_DIR: u8 = 4;
    pub const DT_REG: u8 = 8;
    pub const DT_LNK: u8 = 10;
    pub const DT_SOCK: u8 = 12;

    pub const F_DUPFD: u64 = 0;
    pub const F_GETFD: u64 = 1;
    pub const F_SETFD: u64 = 2;
    pub const F_GETFL: u64 = 3;
    pub const F_SETFL: u64 = 4;
    pub const F_DUPFD_CLOEXEC: u64 = 1030;
    pub const FD_CLOEXEC: u64 = 1;

    pub const MAP_SHARED: u64 = 1;
    pub const MAP_PRIVATE: u64 = 2;
    pub const MAP_FIXED: u64 = 0x10;
    pub const MAP_ANONYMOUS: u64 = 0x20;
    pub const MAP_FIXED_NOREPLACE: u64 = 0x10_0000;
    pub const MREMAP_MAYMOVE: u64 = 1;
    pub const MADV_DONTNEED: u64 = 4;
    pub const MADV_FREE: u64 = 8;

    pub const CLONE_VM: u64 = 0x100;
    pub const CLONE_FS: u64 = 0x200;
    pub const CLONE_FILES: u64 = 0x400;
    pub const CLONE_SIGHAND: u64 = 0x800;
    pub const CLONE_PIDFD: u64 = 0x1000;
    pub const CLONE_VFORK: u64 = 0x4000;
    pub const CLONE_THREAD: u64 = 0x10000;
    pub const CLONE_SETTLS: u64 = 0x80000;
    pub const CLONE_PARENT_SETTID: u64 = 0x10_0000;
    pub const CLONE_CHILD_CLEARTID: u64 = 0x20_0000;
    pub const CLONE_CHILD_SETTID: u64 = 0x100_0000;

    pub const FUTEX_WAIT: u64 = 0;
    pub const FUTEX_WAKE: u64 = 1;
    pub const FUTEX_WAIT_BITSET: u64 = 9;
    pub const FUTEX_WAKE_BITSET: u64 = 10;
    pub const FUTEX_PRIVATE: u64 = 128;
    pub const FUTEX_CLOCK_REALTIME: u64 = 256;

    pub const WNOHANG: u64 = 1;
    pub const WEXITED: u64 = 4;
    pub const WNOWAIT: u64 = 0x0100_0000;

    pub const CLOCK_REALTIME: u64 = 0;
    pub const CLOCK_MONOTONIC: u64 = 1;
    pub const CLOCK_PROCESS_CPUTIME_ID: u64 = 2;
    pub const CLOCK_THREAD_CPUTIME_ID: u64 = 3;
    pub const CLOCK_MONOTONIC_RAW: u64 = 4;
    pub const CLOCK_REALTIME_COARSE: u64 = 5;
    pub const CLOCK_MONOTONIC_COARSE: u64 = 6;
    pub const CLOCK_BOOTTIME: u64 = 7;
    pub const TIMER_ABSTIME: u64 = 1;

    pub const TCGETS: u64 = 0x5401;
    pub const TCSETS: u64 = 0x5402;
    pub const TCSETSW: u64 = 0x5403;
    pub const TCSETSF: u64 = 0x5404;
    pub const TIOCSCTTY: u64 = 0x540e;
    pub const TIOCGPGRP: u64 = 0x540f;
    pub const TIOCSPGRP: u64 = 0x5410;
    pub const TIOCGWINSZ: u64 = 0x5413;
    pub const TIOCSWINSZ: u64 = 0x5414;
    pub const FIONREAD: u64 = 0x541b;
    /// block device: logical block size, as a 32-bit integer
    pub const BLKSSZGET: u64 = 0x1268;
    /// block device: whether it is read-only, as a 32-bit integer
    pub const BLKROGET: u64 = 0x125e;
    /// block device: size in bytes, as a 64-bit integer
    pub const BLKGETSIZE64: u64 = 0x8008_1272;
    pub const FIONBIO: u64 = 0x5421;
    pub const FIONCLEX: u64 = 0x5450;
    pub const FIOCLEX: u64 = 0x5451;

    pub const POLLIN: u16 = 1;
    pub const POLLPRI: u16 = 2;
    pub const POLLOUT: u16 = 4;
    pub const POLLERR: u16 = 8;
    pub const POLLHUP: u16 = 0x10;
    pub const POLLNVAL: u16 = 0x20;
    pub const POLLRDHUP: u16 = 0x2000;

    pub const EPOLL_CTL_ADD: u64 = 1;
    pub const EPOLL_CTL_DEL: u64 = 2;
    pub const EPOLL_CTL_MOD: u64 = 3;
    pub const EPOLLET: u32 = 1 << 31;
    pub const EPOLLONESHOT: u32 = 1 << 30;

    pub const AT_NULL: u64 = 0;
    pub const AT_PHDR: u64 = 3;
    pub const AT_PHENT: u64 = 4;
    pub const AT_PHNUM: u64 = 5;
    pub const AT_PAGESZ: u64 = 6;
    pub const AT_ENTRY: u64 = 9;
    pub const AT_UID: u64 = 11;
    pub const AT_EUID: u64 = 12;
    pub const AT_GID: u64 = 13;
    pub const AT_EGID: u64 = 14;
    pub const AT_HWCAP: u64 = 16;
    pub const AT_CLKTCK: u64 = 17;
    pub const AT_SECURE: u64 = 23;
    pub const AT_RANDOM: u64 = 25;
    pub const AT_HWCAP2: u64 = 26;
    pub const AT_EXECFN: u64 = 31;

    pub const ARCH_SET_FS: u64 = 0x1002;
    pub const ARCH_GET_FS: u64 = 0x1003;
    pub const PR_SET_NAME: u64 = 15;
    pub const PR_GET_NAME: u64 = 16;
    /// `prctl` option: copy the auxiliary vector out.
    pub const PR_GET_AUXV: u64 = 0x4155_5856;

    pub const RENAME_NOREPLACE: u64 = 1;
    pub const LINUX_REBOOT_MAGIC1: u64 = 0xfee1_dead;
    pub const LINUX_REBOOT_CMD_RESTART: u64 = 0x0123_4567;
    pub const LINUX_REBOOT_CMD_HALT: u64 = 0xcdef_0123;
    pub const LINUX_REBOOT_CMD_POWER_OFF: u64 = 0x4321_fedc;

    pub const AF_UNIX: u64 = 1;
    pub const AF_INET: u64 = 2;
    pub const AF_INET6: u64 = 10;
    pub const SOCK_STREAM: u64 = 1;
    pub const SOCK_DGRAM: u64 = 2;
    pub const SOCK_NONBLOCK: u64 = 0o4000;
    pub const SOCK_CLOEXEC: u64 = 0o2000000;
    pub const MSG_PEEK: u64 = 2;
    pub const MSG_DONTWAIT: u64 = 0x40;
    pub const SHUT_RD: u64 = 0;
    pub const SHUT_WR: u64 = 1;
    pub const SOL_SOCKET: u64 = 1;
    pub const SO_TYPE: u64 = 3;
    pub const SO_ERROR: u64 = 4;
}
pub use consts::*;

/// `O_DIRECTORY`, which differs between the architectures.
pub fn o_directory(arch: Arch) -> u32 {
    match arch {
        Arch::X86_64 => 0o200000,
        Arch::Aarch64 => 0o40000,
    }
}

/// `O_NOFOLLOW`, which differs between the architectures.
pub fn o_nofollow(arch: Arch) -> u32 {
    match arch {
        Arch::X86_64 => 0o400000,
        Arch::Aarch64 => 0o100000,
    }
}

/// `O_LARGEFILE`: always on for 64-bit processes, reported by `F_GETFL`.
pub fn o_largefile(arch: Arch) -> u32 {
    match arch {
        Arch::X86_64 => 0o100000,
        Arch::Aarch64 => 0o400000,
    }
}

/// A time as seconds and nanoseconds.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, PartialOrd, Ord)]
pub struct Timespec {
    /// seconds
    pub sec: i64,
    /// nanoseconds, `0..1_000_000_000`
    pub nsec: i64,
}

impl Timespec {
    /// From nanoseconds.
    pub fn from_ns(ns: u64) -> Self {
        Timespec { sec: (ns / 1_000_000_000) as i64, nsec: (ns % 1_000_000_000) as i64 }
    }
    /// To nanoseconds; `None` for a negative or malformed value (`EINVAL`
    /// to the caller). A valid value beyond `u64::MAX` nanoseconds (some
    /// 584 years) saturates, as Linux takes any valid `timespec` as a
    /// timeout: std passes `Duration::MAX`-sized ones to mean "forever".
    pub fn to_ns(self) -> Option<u64> {
        if self.sec < 0 || !(0..1_000_000_000).contains(&self.nsec) {
            return None;
        }
        Some((self.sec as u64).saturating_mul(1_000_000_000).saturating_add(self.nsec as u64))
    }
    /// The 16-byte `struct __kernel_timespec`.
    pub fn to_bytes(self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&self.sec.to_le_bytes());
        b[8..].copy_from_slice(&self.nsec.to_le_bytes());
        b
    }
    /// From a `struct __kernel_timespec`.
    pub fn from_bytes(b: &[u8; 16]) -> Self {
        Timespec { sec: i64::from_le_bytes(b[..8].try_into().unwrap_or([0; 8])), nsec: i64::from_le_bytes(b[8..].try_into().unwrap_or([0; 8])) }
    }
}

/// File metadata, independent of any user structure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stat {
    /// inode number
    pub ino: u64,
    /// type and permission bits
    pub mode: u32,
    /// link count
    pub nlink: u32,
    /// owner
    pub uid: u32,
    /// group
    pub gid: u32,
    /// device number of a device node (`major << 8 | minor`)
    pub rdev: u32,
    /// size in bytes
    pub size: u64,
    /// last access
    pub atime: Timespec,
    /// last modification
    pub mtime: Timespec,
    /// last status change
    pub ctime: Timespec,
}

/// A little-endian structure under construction.
#[derive(Default)]
pub struct Packer(pub Vec<u8>);

#[allow(missing_docs)]
impl Packer {
    pub fn u8(mut self, v: u8) -> Self {
        self.0.push(v);
        self
    }
    pub fn u16(mut self, v: u16) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u32(mut self, v: u32) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(mut self, v: u64) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn i64(self, v: i64) -> Self {
        self.u64(v as u64)
    }
    pub fn bytes(mut self, v: &[u8]) -> Self {
        self.0.extend_from_slice(v);
        self
    }
    /// Zero-fill up to `len` bytes in total.
    pub fn pad_to(mut self, len: usize) -> Self {
        if self.0.len() < len {
            self.0.resize(len, 0);
        }
        self
    }
    pub fn done(self) -> Vec<u8> {
        self.0
    }
}

impl Stat {
    /// `struct stat` for `arch` (144 bytes on x86_64, 128 on aarch64).
    pub fn to_stat(&self, arch: Arch) -> Vec<u8> {
        let blocks = self.size.div_ceil(512);
        let times = |p: Packer| p.i64(self.atime.sec).i64(self.atime.nsec).i64(self.mtime.sec).i64(self.mtime.nsec).i64(self.ctime.sec).i64(self.ctime.nsec);
        match arch {
            Arch::X86_64 => {
                let p = Packer::default().u64(1).u64(self.ino).u64(self.nlink as u64).u32(self.mode).u32(self.uid).u32(self.gid).u32(0);
                let p = p.u64(self.rdev as u64).u64(self.size).u64(4096).u64(blocks);
                times(p).pad_to(144).done()
            }
            Arch::Aarch64 => {
                let p = Packer::default().u64(1).u64(self.ino).u32(self.mode).u32(self.nlink).u32(self.uid).u32(self.gid);
                let p = p.u64(self.rdev as u64).u64(0).u64(self.size).u32(4096).u32(0).u64(blocks);
                times(p).pad_to(128).done()
            }
        }
    }

    /// `struct statx` (256 bytes, the same everywhere).
    pub fn to_statx(&self) -> Vec<u8> {
        let ts = |p: Packer, t: Timespec| p.i64(t.sec).u32(t.nsec as u32).u32(0);
        // STATX_BASIC_STATS: type, mode, nlink, uid, gid, atime, mtime, ctime, ino, size, blocks
        let p = Packer::default().u32(0x7ff).u32(4096).u64(0).u32(self.nlink).u32(self.uid).u32(self.gid).u16(self.mode as u16).u16(0);
        let p = p.u64(self.ino).u64(self.size).u64(self.size.div_ceil(512)).u64(0);
        let p = ts(ts(ts(ts(p, self.atime), Timespec::default()), self.ctime), self.mtime);
        p.u32(self.rdev >> 8).u32(self.rdev & 0xff).u32(0).u32(1).pad_to(256).done()
    }
}

/// One `struct linux_dirent64` record.
pub fn dirent64(ino: u64, off: i64, dtype: u8, name: &[u8]) -> Vec<u8> {
    let len = (19 + name.len() + 1).next_multiple_of(8);
    Packer::default().u64(ino).i64(off).u16(len as u16).u8(dtype).bytes(name).pad_to(len).done()
}

/// The `d_type` for a mode.
pub fn dtype(mode: u32) -> u8 {
    match mode & S_IFMT {
        S_IFDIR => DT_DIR,
        S_IFLNK => DT_LNK,
        S_IFCHR => DT_CHR,
        S_IFBLK => DT_BLK,
        S_IFIFO => DT_FIFO,
        S_IFSOCK => DT_SOCK,
        _ => DT_REG,
    }
}

/// Reads little-endian fields out of a user structure.
pub struct Unpacker<'a>(pub &'a [u8]);

#[allow(missing_docs)]
impl Unpacker<'_> {
    fn take<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0u8; N];
        let n = N.min(self.0.len());
        out[..n].copy_from_slice(&self.0[..n]);
        self.0 = &self.0[n..];
        out
    }
    pub fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.take())
    }
    pub fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.take())
    }
    pub fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.take())
    }
    pub fn i64(&mut self) -> i64 {
        self.u64() as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Stat {
        Stat {
            ino: 42,
            mode: S_IFREG | 0o644,
            nlink: 2,
            uid: 1000,
            gid: 100,
            rdev: 0x0501,
            size: 1025,
            atime: Timespec { sec: 10, nsec: 11 },
            mtime: Timespec { sec: 20, nsec: 21 },
            ctime: Timespec { sec: 30, nsec: 31 },
        }
    }

    fn u64_at(b: &[u8], o: usize) -> u64 {
        u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
    }
    fn u32_at(b: &[u8], o: usize) -> u32 {
        u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
    }

    #[test]
    fn x86_64_stat_layout() {
        let b = sample().to_stat(Arch::X86_64);
        assert_eq!(b.len(), 144);
        assert_eq!(u64_at(&b, 8), 42);
        assert_eq!(u64_at(&b, 16), 2, "st_nlink is 64-bit and precedes st_mode");
        assert_eq!(u32_at(&b, 24), S_IFREG | 0o644);
        assert_eq!((u32_at(&b, 28), u32_at(&b, 32)), (1000, 100));
        assert_eq!(u64_at(&b, 40), 0x0501);
        assert_eq!(u64_at(&b, 48), 1025);
        assert_eq!((u64_at(&b, 56), u64_at(&b, 64)), (4096, 3));
        assert_eq!((u64_at(&b, 72), u64_at(&b, 80), u64_at(&b, 88), u64_at(&b, 104), u64_at(&b, 112)), (10, 11, 20, 30, 31));
    }

    #[test]
    fn aarch64_stat_layout() {
        let b = sample().to_stat(Arch::Aarch64);
        assert_eq!(b.len(), 128);
        assert_eq!(u32_at(&b, 16), S_IFREG | 0o644, "st_mode precedes the 32-bit st_nlink");
        assert_eq!(u32_at(&b, 20), 2);
        assert_eq!((u32_at(&b, 24), u32_at(&b, 28)), (1000, 100));
        assert_eq!(u64_at(&b, 32), 0x0501);
        assert_eq!(u64_at(&b, 48), 1025);
        assert_eq!(u32_at(&b, 56), 4096);
        assert_eq!((u64_at(&b, 64), u64_at(&b, 72), u64_at(&b, 88), u64_at(&b, 104)), (3, 10, 20, 30));
    }

    #[test]
    fn statx_layout() {
        let b = sample().to_statx();
        assert_eq!(b.len(), 256);
        assert_eq!(u32_at(&b, 0), 0x7ff);
        assert_eq!((u32_at(&b, 16), u32_at(&b, 20), u32_at(&b, 24)), (2, 1000, 100));
        assert_eq!(u16::from_le_bytes([b[28], b[29]]), (S_IFREG | 0o644) as u16);
        assert_eq!((u64_at(&b, 32), u64_at(&b, 40), u64_at(&b, 48)), (42, 1025, 3));
        assert_eq!((u64_at(&b, 64), u32_at(&b, 72)), (10, 11), "atime");
        assert_eq!((u64_at(&b, 96), u32_at(&b, 104)), (30, 31), "ctime");
        assert_eq!((u64_at(&b, 112), u32_at(&b, 120)), (20, 21), "mtime");
        assert_eq!((u32_at(&b, 128), u32_at(&b, 132)), (5, 1), "rdev major, minor");
    }

    #[test]
    fn dirent_records_are_aligned_and_terminated() {
        let d = dirent64(7, 3, DT_DIR, b"sub");
        assert_eq!(d.len(), 24);
        assert_eq!(u64_at(&d, 0), 7);
        assert_eq!(u64_at(&d, 8), 3);
        assert_eq!(u16::from_le_bytes([d[16], d[17]]), 24);
        assert_eq!(d[18], DT_DIR);
        assert_eq!(&d[19..23], b"sub\0");
        assert_eq!(dirent64(1, 1, DT_REG, b"12345").len(), 32);
        assert_eq!(dtype(S_IFLNK | 0o777), DT_LNK);
        assert_eq!(dtype(S_IFCHR), DT_CHR);
        assert_eq!(dtype(S_IFBLK), DT_BLK);
        assert_eq!(dtype(S_IFIFO), DT_FIFO);
        assert_eq!(dtype(S_IFSOCK), DT_SOCK);
        assert_eq!(dtype(S_IFREG), DT_REG);
    }

    #[test]
    fn timespec_conversions() {
        let t = Timespec::from_ns(3_000_000_005);
        assert_eq!(t, Timespec { sec: 3, nsec: 5 });
        assert_eq!(t.to_ns(), Some(3_000_000_005));
        assert_eq!(Timespec::from_bytes(&t.to_bytes()), t);
        assert_eq!(Timespec { sec: -1, nsec: 0 }.to_ns(), None);
        assert_eq!(Timespec { sec: 0, nsec: 1_000_000_000 }.to_ns(), None);
        assert_eq!(Timespec { sec: i64::MAX, nsec: 0 }.to_ns(), Some(u64::MAX));
        assert_eq!(Timespec { sec: 18_446_744_073, nsec: 709_551_615 }.to_ns(), Some(u64::MAX));
        assert_eq!(Timespec { sec: 18_446_744_074, nsec: 0 }.to_ns(), Some(u64::MAX));
    }

    #[test]
    fn open_flags_differ_by_architecture() {
        assert_eq!(o_directory(Arch::X86_64), 0o200000);
        assert_eq!(o_directory(Arch::Aarch64), 0o40000);
        assert_eq!(o_nofollow(Arch::X86_64), 0o400000);
        assert_eq!(o_nofollow(Arch::Aarch64), 0o100000);
        assert_ne!(o_largefile(Arch::X86_64), o_largefile(Arch::Aarch64));
    }

    #[test]
    fn unpacker_reads_fields_and_tolerates_short_input() {
        let bytes = Packer::default().u16(7).u32(9).u64(11).i64(-2).done();
        let mut u = Unpacker(&bytes);
        assert_eq!((u.u16(), u.u32(), u.u64(), u.i64()), (7, 9, 11, -2));
        assert_eq!(u.u64(), 0);
    }
}
