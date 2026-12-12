// SPDX-License-Identifier: MIT
//! ioctl request numbers (clean-room spec 04, part A).
//!
//! The generic layout that user-space programs for x86_64 and aarch64 Linux
//! use, as the `ioctl(2)` documentation describes it: from the low bit, an
//! 8-bit command number, an 8-bit type byte naming the subsystem, a 14-bit
//! argument size and a 2-bit data direction. Legacy requests (most terminal
//! ioctls) predate the layout and are plain numbers that happen to decode
//! as "no data, size 0".

/// Which way the argument's bytes travel.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dir {
    /// no data
    None = 0,
    /// user to kernel ("write" from the caller's point of view)
    Write = 1,
    /// kernel to user
    Read = 2,
    /// both ways
    ReadWrite = 3,
}

const NR_BITS: u32 = 8;
const TYPE_BITS: u32 = 8;
const SIZE_BITS: u32 = 14;
const NR_SHIFT: u32 = 0;
const TYPE_SHIFT: u32 = NR_SHIFT + NR_BITS;
const SIZE_SHIFT: u32 = TYPE_SHIFT + TYPE_BITS;
const DIR_SHIFT: u32 = SIZE_SHIFT + SIZE_BITS;

/// The largest argument size the layout can describe.
pub const MAX_SIZE: usize = (1 << SIZE_BITS) - 1;

/// The parts of a request number.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Parts {
    /// data direction
    pub dir: Dir,
    /// argument size in bytes
    pub size: usize,
    /// subsystem type byte
    pub ty: u8,
    /// command number within the subsystem
    pub nr: u8,
}

/// Build a request number, or `None` when `size` does not fit its field.
pub const fn try_request(dir: Dir, ty: u8, nr: u8, size: usize) -> Option<u32> {
    if size > MAX_SIZE {
        return None;
    }
    Some(((dir as u32) << DIR_SHIFT) | ((size as u32) << SIZE_SHIFT) | ((ty as u32) << TYPE_SHIFT) | ((nr as u32) << NR_SHIFT))
}

/// Build a request number. In a constant, a size that does not fit is a
/// compile-time error.
pub const fn request(dir: Dir, ty: u8, nr: u8, size: usize) -> u32 {
    match try_request(dir, ty, nr, size) {
        Some(r) => r,
        None => panic!("ioctl argument size does not fit the request number"),
    }
}

/// A request with no argument data.
pub const fn none(ty: u8, nr: u8) -> u32 {
    request(Dir::None, ty, nr, 0)
}

/// A request whose argument of type `T` the kernel fills in.
pub const fn read<T>(ty: u8, nr: u8) -> u32 {
    request(Dir::Read, ty, nr, core::mem::size_of::<T>())
}

/// A request whose argument of type `T` the kernel reads.
pub const fn write<T>(ty: u8, nr: u8) -> u32 {
    request(Dir::Write, ty, nr, core::mem::size_of::<T>())
}

/// A request whose argument of type `T` travels both ways.
pub const fn read_write<T>(ty: u8, nr: u8) -> u32 {
    request(Dir::ReadWrite, ty, nr, core::mem::size_of::<T>())
}

/// Split a request number into its parts. The `ioctl` system call passes
/// the request as a C `unsigned int`, so only the low 32 bits count.
pub const fn split(req: u64) -> Parts {
    let r = req as u32;
    let dir = match r >> DIR_SHIFT {
        0 => Dir::None,
        1 => Dir::Write,
        2 => Dir::Read,
        _ => Dir::ReadWrite,
    };
    Parts { dir, size: ((r >> SIZE_SHIFT) & ((1 << SIZE_BITS) - 1)) as usize, ty: (r >> TYPE_SHIFT) as u8, nr: (r >> NR_SHIFT) as u8 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi;

    #[test]
    fn build_then_split_round_trips() {
        for dir in [Dir::None, Dir::Write, Dir::Read, Dir::ReadWrite] {
            for size in [0, 1, 8, MAX_SIZE] {
                for (ty, nr) in [(0, 0), (b'T', 0x30), (0xff, 0xff)] {
                    let r = request(dir, ty, nr, size);
                    assert_eq!(split(r as u64), Parts { dir, size, ty, nr });
                }
            }
        }
        assert_eq!(try_request(Dir::Read, 1, 1, MAX_SIZE + 1), None);
        // the upper half of a 64-bit argument is ignored, as by the syscall
        assert_eq!(split(0xffff_ffff_0000_5401), split(0x5401));
    }

    #[test]
    #[should_panic(expected = "does not fit")]
    fn oversized_argument_is_refused() {
        request(Dir::Write, 0, 0, core::hint::black_box(1 << 14));
    }

    // Request numbers as user-space programs on x86_64 and aarch64 Linux
    // pass them (observed values, not taken from any kernel source).
    #[test]
    fn known_requests_are_reproduced() {
        // TIOCGPTN: read an unsigned int, type 'T', number 0x30
        assert_eq!(read::<u32>(b'T', 0x30), 0x8004_5430);
        // TIOCSPTLCK: write an int, 'T', 0x31
        assert_eq!(write::<i32>(b'T', 0x31), 0x4004_5431);
        // BLKGETSIZE64: read a 64-bit size, type 0x12, number 114
        assert_eq!(read::<u64>(0x12, 114), 0x8008_1272);
        // BLKSSZGET: no data, type 0x12, number 104
        assert_eq!(none(0x12, 104), 0x1268);
        // TCGETS2: read a 44-byte termios2, 'T', 0x2a
        assert_eq!(read::<[u8; 44]>(b'T', 0x2a), 0x802c_542a);
        assert_eq!(read_write::<[u8; 16]>(b'X', 1), 0xc010_5801);
    }

    #[test]
    fn legacy_terminal_constants_keep_their_values() {
        // these predate the layout; they decode as "no data", nothing more
        assert_eq!((abi::TCGETS, abi::TIOCGWINSZ, abi::FIONREAD, abi::FIOCLEX), (0x5401, 0x5413, 0x541b, 0x5451));
        assert_eq!(split(abi::TCGETS), Parts { dir: Dir::None, size: 0, ty: b'T', nr: 1 });
    }
}
