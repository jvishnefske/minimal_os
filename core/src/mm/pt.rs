//! Four-level page tables for x86_64 and aarch64 (4 KiB pages, 48-bit VA).
//!
//! Both architectures index each level with nine address bits, so one walker
//! serves both; only the entry encoding differs. Tables are reached through
//! [`PhysMem`], which makes the walker testable on the host with a fake
//! memory.

use super::{FrameAlloc, PAGE};
use crate::arch::Arch;
use crate::errno::KResult;
use crate::hal::PhysMem;

/// User access rights of a page (`PROT_*` bits).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Prot(pub u8);

impl Prot {
    /// No access; the frame is kept (`PROT_NONE`).
    pub const NONE: Prot = Prot(0);
    /// Read only.
    pub const R: Prot = Prot(1);
    /// Read and write.
    pub const RW: Prot = Prot(3);
    /// Read and execute.
    pub const RX: Prot = Prot(5);

    /// From a `PROT_*` argument.
    pub fn from_bits(b: u64) -> Prot {
        Prot((b & 7) as u8)
    }
    /// Readable.
    pub fn r(self) -> bool {
        self.0 & 1 != 0
    }
    /// Writable.
    pub fn w(self) -> bool {
        self.0 & 2 != 0
    }
    /// Executable.
    pub fn x(self) -> bool {
        self.0 & 4 != 0
    }
    /// True when `self` grants everything `want` asks for.
    pub fn allows(self, want: Prot) -> bool {
        self.0 & want.0 == want.0
    }
}

const X86_P: u64 = 1;
const X86_RW: u64 = 2;
const X86_US: u64 = 4;
const X86_NX: u64 = 1 << 63;
/// Software bit: a `PROT_NONE` page whose frame is retained (not present).
const X86_RETAINED: u64 = 1 << 9;
const X86_ADDR: u64 = 0x000f_ffff_ffff_f000;

const A64_VALID: u64 = 1;
const A64_TABLE_OR_PAGE: u64 = 2;
const A64_AP_EL0: u64 = 1 << 6;
const A64_AP_RO: u64 = 1 << 7;
const A64_SH_INNER: u64 = 3 << 8;
const A64_AF: u64 = 1 << 10;
const A64_NG: u64 = 1 << 11;
const A64_PXN: u64 = 1 << 53;
const A64_UXN: u64 = 1 << 54;
/// Software bit: a `PROT_NONE` page whose frame is retained (invalid entry).
const A64_RETAINED: u64 = 1 << 58;
const A64_ADDR: u64 = 0x0000_ffff_ffff_f000;

/// Encode a leaf entry mapping `pa` for user mode with `prot`.
pub fn leaf(arch: Arch, pa: u64, prot: Prot) -> u64 {
    match arch {
        Arch::X86_64 => {
            if prot == Prot::NONE {
                return pa | X86_RETAINED;
            }
            let mut e = pa | X86_P | X86_US;
            if prot.w() {
                e |= X86_RW;
            }
            if !prot.x() {
                e |= X86_NX;
            }
            e
        }
        Arch::Aarch64 => {
            if prot == Prot::NONE {
                return pa | A64_RETAINED;
            }
            // memory attribute index 0 (normal, write-back) is set up at boot
            let mut e = pa | A64_VALID | A64_TABLE_OR_PAGE | A64_AF | A64_SH_INNER | A64_NG | A64_AP_EL0 | A64_PXN;
            if !prot.w() {
                e |= A64_AP_RO;
            }
            if !prot.x() {
                e |= A64_UXN;
            }
            e
        }
    }
}

/// Decode a leaf entry: the frame and its rights, or `None` if empty.
pub fn decode_leaf(arch: Arch, e: u64) -> Option<(u64, Prot)> {
    match arch {
        Arch::X86_64 => {
            if e & X86_P != 0 {
                let mut p = 1;
                if e & X86_RW != 0 {
                    p |= 2;
                }
                if e & X86_NX == 0 {
                    p |= 4;
                }
                Some((e & X86_ADDR, Prot(p)))
            } else if e & X86_RETAINED != 0 {
                Some((e & X86_ADDR, Prot::NONE))
            } else {
                None
            }
        }
        Arch::Aarch64 => {
            if e & A64_VALID != 0 {
                let mut p = 1;
                if e & A64_AP_RO == 0 {
                    p |= 2;
                }
                if e & A64_UXN == 0 {
                    p |= 4;
                }
                Some((e & A64_ADDR, Prot(p)))
            } else if e & A64_RETAINED != 0 {
                Some((e & A64_ADDR, Prot::NONE))
            } else {
                None
            }
        }
    }
}

fn table_entry(arch: Arch, pa: u64) -> u64 {
    match arch {
        Arch::X86_64 => pa | X86_P | X86_RW | X86_US,
        Arch::Aarch64 => pa | A64_VALID | A64_TABLE_OR_PAGE,
    }
}

fn table_addr(arch: Arch, e: u64) -> Option<u64> {
    match arch {
        Arch::X86_64 => (e & X86_P != 0).then_some(e & X86_ADDR),
        Arch::Aarch64 => (e & 3 == 3).then_some(e & A64_ADDR),
    }
}

fn index(va: u64, level: u32) -> u64 {
    (va >> (12 + 9 * level)) & 511
}

/// Allocate an empty top-level table. On x86_64 the kernel half (entries
/// 256..512) is copied from `kernel_root`, so the kernel stays mapped while
/// the process's table is active; aarch64 keeps the kernel in `TTBR1`.
pub fn new_root(arch: Arch, mem: &mut dyn PhysMem, frames: &mut FrameAlloc, kernel_root: u64) -> KResult<u64> {
    let root = frames.alloc()?;
    mem.zero_frame(root);
    if arch == Arch::X86_64 && kernel_root != 0 {
        for i in 256..512 {
            let e = mem.read_u64(kernel_root + i * 8);
            mem.write_u64(root + i * 8, e);
        }
    }
    Ok(root)
}

/// Map the page at `va` to frame `pa`, allocating intermediate tables.
pub fn map(arch: Arch, mem: &mut dyn PhysMem, frames: &mut FrameAlloc, root: u64, va: u64, pa: u64, prot: Prot) -> KResult<()> {
    let mut table = root;
    for level in (1..4).rev() {
        let epa = table + index(va, level) * 8;
        let e = mem.read_u64(epa);
        table = match table_addr(arch, e) {
            Some(t) => t,
            None => {
                let t = frames.alloc()?;
                mem.zero_frame(t);
                mem.write_u64(epa, table_entry(arch, t));
                t
            }
        };
    }
    mem.write_u64(table + index(va, 0) * 8, leaf(arch, pa, prot));
    Ok(())
}

/// The frame and rights mapped at `va`, if any.
pub fn lookup(arch: Arch, mem: &dyn PhysMem, root: u64, va: u64) -> Option<(u64, Prot)> {
    let mut table = root;
    for level in (1..4).rev() {
        table = table_addr(arch, mem.read_u64(table + index(va, level) * 8))?;
    }
    decode_leaf(arch, mem.read_u64(table + index(va, 0) * 8))
}

type Visitor<'a> = &'a mut dyn FnMut(&mut dyn PhysMem, u64, u64, u64);

/// Call `f(mem, entry address, va, entry)` for every non-empty leaf entry in
/// `[start, end)`, skipping absent subtrees.
#[allow(clippy::too_many_arguments)]
fn visit(arch: Arch, mem: &mut dyn PhysMem, table: u64, level: u32, base: u64, start: u64, end: u64, f: Visitor) {
    let span = 1u64 << (12 + 9 * level);
    let first = if start > base { (start - base) / span } else { 0 };
    for i in first..512 {
        let va = base + i * span;
        if va >= end {
            break;
        }
        let epa = table + i * 8;
        let e = mem.read_u64(epa);
        if e == 0 {
            continue;
        }
        if level == 0 {
            f(mem, epa, va, e);
        } else if let Some(next) = table_addr(arch, e) {
            visit(arch, mem, next, level - 1, va, start, end, f);
        }
    }
}

/// Remove every mapping in `[start, end)`, calling `freed(va, pa)` for each
/// frame that was mapped. Intermediate tables stay.
pub fn unmap_range(arch: Arch, mem: &mut dyn PhysMem, root: u64, start: u64, end: u64, freed: &mut dyn FnMut(u64, u64)) {
    visit(arch, mem, root, 3, 0, start, end, &mut |mem, epa, va, e| {
        if let Some((pa, _)) = decode_leaf(arch, e) {
            mem.write_u64(epa, 0);
            freed(va, pa);
        }
    });
}

/// Call `f(va, pa, prot)` for every page mapped in `[start, end)`.
pub fn for_each(arch: Arch, mem: &mut dyn PhysMem, root: u64, start: u64, end: u64, f: &mut dyn FnMut(u64, u64, Prot)) {
    visit(arch, mem, root, 3, 0, start, end, &mut |_, _, va, e| {
        if let Some((pa, prot)) = decode_leaf(arch, e) {
            f(va, pa, prot);
        }
    });
}

/// Change the rights of every page mapped in `[start, end)`.
pub fn protect_range(arch: Arch, mem: &mut dyn PhysMem, root: u64, start: u64, end: u64, prot: Prot) {
    visit(arch, mem, root, 3, 0, start, end, &mut |mem, epa, _, e| {
        if let Some((pa, _)) = decode_leaf(arch, e) {
            mem.write_u64(epa, leaf(arch, pa, prot));
        }
    });
}

fn free_level(arch: Arch, mem: &mut dyn PhysMem, frames: &mut FrameAlloc, table: u64, level: u32) {
    // the kernel half of an x86_64 root is shared with every other root
    let n = if level == 3 && arch == Arch::X86_64 { 256 } else { 512 };
    if level > 0 {
        for i in 0..n {
            if let Some(next) = table_addr(arch, mem.read_u64(table + i * 8)) {
                free_level(arch, mem, frames, next, level - 1);
            }
        }
    }
    frames.free(table);
}

/// Free the root and every user-half table below it. Leaf frames must have
/// been unmapped (and freed) first.
pub fn free_tables(arch: Arch, mem: &mut dyn PhysMem, frames: &mut FrameAlloc, root: u64) {
    free_level(arch, mem, frames, root, 3);
}

/// Bytes one page-table level-0 table maps (2 MiB).
pub const TABLE_SPAN: u64 = 512 * PAGE;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::FakeMem;

    fn setup() -> (FakeMem, FrameAlloc) {
        let mut frames = FrameAlloc::new(0x10_0000, 0x50_0000);
        frames.add_free(0x10_0000, 0x50_0000);
        (FakeMem::default(), frames)
    }

    #[test]
    fn leaf_entries_round_trip_on_both_architectures() {
        for arch in [Arch::X86_64, Arch::Aarch64] {
            for bits in 0..8u8 {
                let prot = Prot(bits);
                let e = leaf(arch, 0x1234_5000, prot);
                let (pa, got) = decode_leaf(arch, e).unwrap();
                assert_eq!(pa, 0x1234_5000);
                // any access implies read on these MMUs
                let want = if bits == 0 { Prot::NONE } else { Prot(bits | 1) };
                assert_eq!(got, want, "{arch:?} {bits}");
            }
            assert_eq!(decode_leaf(arch, 0), None);
        }
    }

    #[test]
    fn hardware_bits_are_what_the_mmu_expects() {
        // x86: present, user, writable, NX for data
        let e = leaf(Arch::X86_64, 0x2000, Prot::RW);
        assert_eq!(e, 0x2000 | 1 | 2 | 4 | (1 << 63));
        assert_eq!(leaf(Arch::X86_64, 0x2000, Prot::RX), 0x2000 | 1 | 4);
        // PROT_NONE is not present to the MMU on either architecture
        assert_eq!(leaf(Arch::X86_64, 0x2000, Prot::NONE) & 1, 0);
        assert_eq!(leaf(Arch::Aarch64, 0x2000, Prot::NONE) & 1, 0);
        // aarch64: valid page, AF, EL0 access, never executable in EL1
        let e = leaf(Arch::Aarch64, 0x2000, Prot::RX);
        assert_eq!(e & 3, 3);
        assert_ne!(e & (1 << 10), 0);
        assert_ne!(e & (1 << 6), 0);
        assert_ne!(e & (1 << 7), 0, "read-only");
        assert_ne!(e & (1 << 53), 0, "PXN");
        assert_eq!(e & (1 << 54), 0, "executable at EL0");
        assert_ne!(leaf(Arch::Aarch64, 0x2000, Prot::RW) & (1 << 54), 0, "UXN on data");
    }

    #[test]
    fn map_lookup_unmap() {
        for arch in [Arch::X86_64, Arch::Aarch64] {
            let (mut mem, mut frames) = setup();
            let root = new_root(arch, &mut mem, &mut frames, 0).unwrap();
            let before = frames.free_frames();
            assert_eq!(lookup(arch, &mem, root, 0x40_0000), None);
            map(arch, &mut mem, &mut frames, root, 0x40_0000, 0xaaa000, Prot::RX).unwrap();
            map(arch, &mut mem, &mut frames, root, 0x40_1000, 0xbbb000, Prot::RW).unwrap();
            map(arch, &mut mem, &mut frames, root, 0x7fff_ffff_e000, 0xccc000, Prot::RW).unwrap();
            // three tables for the first address, three more for the far one
            assert_eq!(before - frames.free_frames(), 6);
            assert_eq!(lookup(arch, &mem, root, 0x40_0000), Some((0xaaa000, Prot::RX)));
            assert_eq!(lookup(arch, &mem, root, 0x40_1000), Some((0xbbb000, Prot::RW)));
            assert_eq!(lookup(arch, &mem, root, 0x40_2000), None);

            let mut seen = alloc::vec::Vec::new();
            for_each(arch, &mut mem, root, 0, 0x8000_0000_0000, &mut |va, pa, p| seen.push((va, pa, p)));
            assert_eq!(seen.len(), 3);
            assert_eq!(seen[2], (0x7fff_ffff_e000, 0xccc000, Prot::RW));

            protect_range(arch, &mut mem, root, 0x40_0000, 0x40_2000, Prot::NONE);
            assert_eq!(lookup(arch, &mem, root, 0x40_1000), Some((0xbbb000, Prot::NONE)));
            protect_range(arch, &mut mem, root, 0x40_1000, 0x40_2000, Prot::R);
            assert_eq!(lookup(arch, &mem, root, 0x40_1000), Some((0xbbb000, Prot::R)));

            let mut freed = alloc::vec::Vec::new();
            unmap_range(arch, &mut mem, root, 0x40_1000, 0x7fff_ffff_f000, &mut |va, pa| freed.push((va, pa)));
            assert_eq!(freed, [(0x40_1000, 0xbbb000), (0x7fff_ffff_e000, 0xccc000)]);
            assert_eq!(lookup(arch, &mem, root, 0x40_0000), Some((0xaaa000, Prot::NONE)));
            unmap_range(arch, &mut mem, root, 0, 0x8000_0000_0000, &mut |_, _| {});
            free_tables(arch, &mut mem, &mut frames, root);
            assert_eq!(frames.free_frames(), before + 1, "every table frame is back");
        }
    }

    #[test]
    fn x86_roots_share_the_kernel_half() {
        let (mut mem, mut frames) = setup();
        let kroot = frames.alloc().unwrap();
        mem.zero_frame(kroot);
        mem.write_u64(kroot + 256 * 8, 0x1111_1003);
        mem.write_u64(kroot + 511 * 8, 0x2222_2003);
        mem.write_u64(kroot, 0x3333_3003); // identity map used during boot only
        let root = new_root(Arch::X86_64, &mut mem, &mut frames, kroot).unwrap();
        assert_eq!(mem.read_u64(root + 256 * 8), 0x1111_1003);
        assert_eq!(mem.read_u64(root + 511 * 8), 0x2222_2003);
        assert_eq!(mem.read_u64(root), 0);
        let free = frames.free_frames();
        // freeing the user tables must not follow the shared kernel entries
        free_tables(Arch::X86_64, &mut mem, &mut frames, root);
        assert_eq!(frames.free_frames(), free + 1);
        let a = new_root(Arch::Aarch64, &mut mem, &mut frames, kroot).unwrap();
        assert_eq!(mem.read_u64(a + 256 * 8), 0);
    }

    #[test]
    fn running_out_of_frames_is_enomem() {
        let mut frames = FrameAlloc::new(0x10_0000, 0x10_2000);
        frames.add_free(0x10_0000, 0x10_2000);
        let mut mem = FakeMem::default();
        let root = new_root(Arch::X86_64, &mut mem, &mut frames, 0).unwrap();
        assert_eq!(map(Arch::X86_64, &mut mem, &mut frames, root, 0x1000, 0x5000, Prot::R), Err(crate::errno::Errno::ENOMEM));
        assert_eq!(Prot::from_bits(0xff), Prot(7));
        assert!(Prot::RW.allows(Prot::R) && !Prot::R.allows(Prot::RW));
    }
}
