//! ELF64 executables: the headers the loader needs.

use alloc::vec::Vec;

use crate::arch::Arch;
use crate::errno::{Errno, KResult};

/// A loadable segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    /// file offset of the segment's first byte
    pub offset: u64,
    /// virtual address of the segment's first byte
    pub vaddr: u64,
    /// bytes taken from the file
    pub filesz: u64,
    /// bytes in memory (the rest is zero)
    pub memsz: u64,
    /// `PF_X` (1), `PF_W` (2), `PF_R` (4)
    pub flags: u32,
}

/// What the loader needs to know about an executable.
#[derive(Debug, PartialEq, Eq)]
pub struct Image {
    /// entry point
    pub entry: u64,
    /// `PT_LOAD` segments, in file order
    pub segments: Vec<Segment>,
    /// virtual address of the program headers (`AT_PHDR`), 0 if not mapped
    pub phdr: u64,
    /// size of one program header (`AT_PHENT`)
    pub phent: u64,
    /// number of program headers (`AT_PHNUM`)
    pub phnum: u64,
}

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;
const ET_EXEC: u16 = 2;
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;

fn u16_at(d: &[u8], o: usize) -> KResult<u16> {
    Ok(u16::from_le_bytes(d.get(o..o.checked_add(2).ok_or(Errno::ENOEXEC)?).ok_or(Errno::ENOEXEC)?.try_into().map_err(|_| Errno::ENOEXEC)?))
}
fn u32_at(d: &[u8], o: usize) -> KResult<u32> {
    Ok(u32::from_le_bytes(d.get(o..o.checked_add(4).ok_or(Errno::ENOEXEC)?).ok_or(Errno::ENOEXEC)?.try_into().map_err(|_| Errno::ENOEXEC)?))
}
fn u64_at(d: &[u8], o: usize) -> KResult<u64> {
    Ok(u64::from_le_bytes(d.get(o..o.checked_add(8).ok_or(Errno::ENOEXEC)?).ok_or(Errno::ENOEXEC)?.try_into().map_err(|_| Errno::ENOEXEC)?))
}

/// Parse a static, non-PIE ELF64 executable for `arch`. Anything else
/// (wrong machine, dynamically linked, position independent, truncated) is
/// `ENOEXEC`.
pub fn parse(data: &[u8], arch: Arch) -> KResult<Image> {
    if data.get(..4) != Some(b"\x7fELF") || data.get(4) != Some(&2) || data.get(5) != Some(&1) {
        return Err(Errno::ENOEXEC);
    }
    let machine = match arch {
        Arch::X86_64 => EM_X86_64,
        Arch::Aarch64 => EM_AARCH64,
    };
    if u16_at(data, 16)? != ET_EXEC || u16_at(data, 18)? != machine {
        return Err(Errno::ENOEXEC);
    }
    let entry = u64_at(data, 24)?;
    let phoff = u64_at(data, 32)?;
    let phent = u16_at(data, 54)? as u64;
    let phnum = u16_at(data, 56)? as u64;
    if phent < 56 || phnum == 0 || phnum > 128 {
        return Err(Errno::ENOEXEC);
    }
    let mut segments = Vec::new();
    let mut phdr = 0;
    // the program header table's end (at most 128 entries of 64 KiB each:
    // only the addition can overflow)
    let phend = phoff.checked_add(phent * phnum).ok_or(Errno::ENOEXEC)?;
    for i in 0..phnum {
        let o = usize::try_from(phoff + i * phent).map_err(|_| Errno::ENOEXEC)?;
        // the 56 bytes of an `Elf64_Phdr`; the fields sit at fixed offsets
        let ph = data.get(o..).and_then(|d| d.get(..56)).ok_or(Errno::ENOEXEC)?;
        let ty = u32_at(ph, 0)?;
        let seg = Segment { flags: u32_at(ph, 4)?, offset: u64_at(ph, 8)?, vaddr: u64_at(ph, 16)?, filesz: u64_at(ph, 32)?, memsz: u64_at(ph, 40)? };
        match ty {
            PT_INTERP | PT_DYNAMIC => return Err(Errno::ENOEXEC),
            PT_PHDR => phdr = seg.vaddr,
            PT_LOAD => {
                let file_end = seg.offset.checked_add(seg.filesz).ok_or(Errno::ENOEXEC)?;
                let mem_end = seg.vaddr.checked_add(seg.memsz).ok_or(Errno::ENOEXEC)?;
                if seg.filesz > seg.memsz
                    || file_end > data.len() as u64
                    || mem_end > crate::mm::aspace::MMAP_MIN
                    || seg.vaddr < crate::mm::PAGE
                    || seg.offset % crate::mm::PAGE != seg.vaddr % crate::mm::PAGE
                {
                    return Err(Errno::ENOEXEC);
                }
                if phdr == 0 && seg.offset <= phoff && phend <= file_end {
                    phdr = seg.vaddr + (phoff - seg.offset);
                }
                segments.push(seg);
            }
            _ => {}
        }
    }
    if segments.is_empty() {
        return Err(Errno::ENOEXEC);
    }
    Ok(Image { entry, segments, phdr, phent, phnum })
}

/// Builds small ELF files for tests.
#[cfg(test)]
pub mod build {
    use super::*;

    /// A static executable for `arch` with the given segments
    /// `(vaddr, flags, contents, memsz)`; the program headers sit in the
    /// first page, which the first segment covers when its `vaddr` is page
    /// aligned and its contents start at file offset 0x1000.
    pub fn exe(arch: Arch, entry: u64, segs: &[(u64, u32, &[u8], u64)]) -> Vec<u8> {
        let mut out = alloc::vec![0u8; 0x1000];
        out[..4].copy_from_slice(b"\x7fELF");
        out[4] = 2;
        out[5] = 1;
        out[6] = 1;
        out[16..18].copy_from_slice(&ET_EXEC.to_le_bytes());
        let m = if arch == Arch::X86_64 { EM_X86_64 } else { EM_AARCH64 };
        out[18..20].copy_from_slice(&m.to_le_bytes());
        out[24..32].copy_from_slice(&entry.to_le_bytes());
        out[32..40].copy_from_slice(&64u64.to_le_bytes());
        out[54..56].copy_from_slice(&56u16.to_le_bytes());
        out[56..58].copy_from_slice(&(segs.len() as u16).to_le_bytes());
        for (i, (vaddr, flags, data, memsz)) in segs.iter().enumerate() {
            let offset = out.len() as u64;
            let o = 64 + i * 56;
            out[o..o + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
            out[o + 4..o + 8].copy_from_slice(&flags.to_le_bytes());
            out[o + 8..o + 16].copy_from_slice(&offset.to_le_bytes());
            out[o + 16..o + 24].copy_from_slice(&vaddr.to_le_bytes());
            out[o + 32..o + 40].copy_from_slice(&(data.len() as u64).to_le_bytes());
            out[o + 40..o + 48].copy_from_slice(&memsz.to_le_bytes());
            out.extend_from_slice(data);
            while !out.len().is_multiple_of(0x1000) {
                out.push(0);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_static_executable_parses() {
        let elf = build::exe(Arch::X86_64, 0x40_1000, &[(0x40_1000, 5, b"code", 4), (0x40_2000, 6, b"data", 0x3000)]);
        let img = parse(&elf, Arch::X86_64).unwrap();
        assert_eq!(img.entry, 0x40_1000);
        assert_eq!(img.segments.len(), 2);
        assert_eq!(img.segments[1], Segment { offset: 0x2000, vaddr: 0x40_2000, filesz: 4, memsz: 0x3000, flags: 6 });
        assert_eq!((img.phent, img.phnum, img.phdr), (56, 2, 0));
    }

    #[test]
    fn phdr_address_comes_from_the_segment_that_holds_the_headers() {
        let mut elf = build::exe(Arch::Aarch64, 0x40_1000, &[(0x40_1000, 5, b"code", 4)]);
        // make the segment start at file offset 0 so it covers the headers
        elf[64 + 8..64 + 16].copy_from_slice(&0u64.to_le_bytes());
        elf[64 + 16..64 + 24].copy_from_slice(&0x40_0000u64.to_le_bytes());
        elf[64 + 32..64 + 40].copy_from_slice(&0x1004u64.to_le_bytes());
        elf[64 + 40..64 + 48].copy_from_slice(&0x1004u64.to_le_bytes());
        assert_eq!(parse(&elf, Arch::Aarch64).unwrap().phdr, 0x40_0040);
    }

    #[test]
    fn everything_else_is_enoexec() {
        let good = build::exe(Arch::X86_64, 0x40_1000, &[(0x40_1000, 5, b"code", 4)]);
        assert_eq!(parse(&good, Arch::Aarch64), Err(Errno::ENOEXEC), "wrong machine");
        assert_eq!(parse(b"#!/bin/sh\n", Arch::X86_64), Err(Errno::ENOEXEC));
        assert_eq!(parse(&good[..100], Arch::X86_64), Err(Errno::ENOEXEC), "truncated");
        let mut pie = good.clone();
        pie[16] = 3; // ET_DYN
        assert_eq!(parse(&pie, Arch::X86_64), Err(Errno::ENOEXEC));
        let mut dynamic = good.clone();
        dynamic[64] = 3; // PT_INTERP
        assert_eq!(parse(&dynamic, Arch::X86_64), Err(Errno::ENOEXEC));
        let mut big = good.clone();
        big[64 + 32..64 + 40].copy_from_slice(&0x10_0000u64.to_le_bytes()); // filesz past the file
        assert_eq!(parse(&big, Arch::X86_64), Err(Errno::ENOEXEC));
        let mut none = good.clone();
        none[64] = 4; // PT_NOTE only
        assert_eq!(parse(&none, Arch::X86_64), Err(Errno::ENOEXEC));
        let mut misaligned = good.clone();
        misaligned[64 + 16..64 + 24].copy_from_slice(&0x40_1004u64.to_le_bytes());
        assert_eq!(parse(&misaligned, Arch::X86_64), Err(Errno::ENOEXEC));
        let mut nophdr = good.clone();
        nophdr[56] = 0;
        assert_eq!(parse(&nophdr, Arch::X86_64), Err(Errno::ENOEXEC));
        let mut be = good;
        be[5] = 2;
        assert_eq!(parse(&be, Arch::X86_64), Err(Errno::ENOEXEC));
    }

    /// Found by the `elf` fuzz target: a program header offset near the top
    /// of the address space overflowed computing where the table and its
    /// fields end.
    #[test]
    fn huge_program_header_offsets_are_enoexec() {
        let good = build::exe(Arch::X86_64, 0x40_1000, &[(0x40_1000, 5, b"code", 4)]);
        for phoff in [u64::MAX, u64::MAX - 8, u64::MAX - 56, u64::MAX - 0x1000] {
            let mut elf = good.clone();
            elf[32..40].copy_from_slice(&phoff.to_le_bytes());
            assert_eq!(parse(&elf, Arch::X86_64), Err(Errno::ENOEXEC), "phoff {phoff:#x}");
        }
        // a table that starts in the file but runs past its end
        let mut elf = good;
        let phoff = elf.len() as u64 - 20;
        elf[32..40].copy_from_slice(&phoff.to_le_bytes());
        assert_eq!(parse(&elf, Arch::X86_64), Err(Errno::ENOEXEC));
    }
}
