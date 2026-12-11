//! User address spaces: a set of mappings (VMAs) over a page table.
//!
//! Pages are populated on demand: anonymous pages are zero-filled and
//! file-backed pages copied from the file's [`Blob`] the first time they are
//! touched, either by a user-mode fault or by the kernel reading or writing
//! user memory (which walks the page table in software, so a bad user
//! pointer is an `EFAULT`, never a kernel fault).

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::pt::{self, Prot};
use super::{Blob, FrameAlloc, PAGE, page_down, page_up};
use crate::arch::Arch;
use crate::errno::{Errno, KResult};
use crate::hal::PhysMem;

/// One past the highest user address (the same on both architectures).
pub const USER_END: u64 = 0x7fff_ffff_f000;
/// Top of the main thread's stack.
pub const STACK_TOP: u64 = 0x7fff_fff0_0000;
/// Size reserved for the main thread's stack (populated on demand).
pub const STACK_SIZE: u64 = 8 << 20;
/// Address of the signal-return trampoline page.
pub const SIGTRAMP: u64 = 0x7fff_fff0_0000;
/// `mmap` without a fixed address allocates downwards from here.
pub const MMAP_TOP: u64 = 0x7f00_0000_0000;
/// ... and never below this.
pub const MMAP_MIN: u64 = 0x10_0000_0000;

/// What backs a mapping.
#[derive(Clone)]
pub enum VmaKind {
    /// Zero-filled memory.
    Anon,
    /// A private copy of file contents.
    File {
        /// the file's bytes at the time of the mapping
        blob: Blob,
        /// file offset of the mapping's first byte
        offset: u64,
        /// file offset past which the mapping reads zeros (end of an ELF
        /// segment's file part, or the file's length)
        limit: u64,
    },
}

/// A contiguous mapping with one protection and one backing.
#[derive(Clone)]
pub struct Vma {
    /// end address (exclusive, page aligned); the start is the map key
    pub end: u64,
    /// access rights
    pub prot: Prot,
    /// backing
    pub kind: VmaKind,
    /// name shown in `/proc/self/maps` (`[stack]`, `[heap]`, a path)
    pub label: &'static str,
}

/// Physical memory plus the frame allocator: what address-space operations
/// need to populate and release pages.
pub struct Mm<'a> {
    /// physical memory access
    pub mem: &'a mut dyn PhysMem,
    /// the frame allocator
    pub frames: &'a mut FrameAlloc,
}

/// Why a user access cannot be satisfied.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Segv {
    /// nothing is mapped at the address (`SEGV_MAPERR`)
    NotMapped,
    /// the mapping does not allow the access (`SEGV_ACCERR`)
    Denied,
    /// no frame could be allocated
    OutOfMemory,
}

/// A user address space.
pub struct AddressSpace {
    /// page-table format
    pub arch: Arch,
    /// physical address of the top-level table
    pub root: u64,
    vmas: BTreeMap<u64, Vma>,
    /// lowest address of the heap (`brk`)
    pub brk_start: u64,
    /// current program break
    pub brk: u64,
    /// Set when a mapping was removed or changed: the TLB must be flushed
    /// before user code runs in this space again.
    pub dirty: bool,
}

impl AddressSpace {
    /// An empty address space.
    pub fn new(arch: Arch, mm: &mut Mm, kernel_root: u64) -> KResult<Self> {
        let root = pt::new_root(arch, mm.mem, mm.frames, kernel_root)?;
        Ok(AddressSpace { arch, root, vmas: BTreeMap::new(), brk_start: 0, brk: 0, dirty: true })
    }

    /// The mapping containing `addr`, with its start address.
    pub fn find(&self, addr: u64) -> Option<(u64, &Vma)> {
        let (&start, vma) = self.vmas.range(..=addr).next_back()?;
        (addr < vma.end).then_some((start, vma))
    }

    /// All mappings, ascending.
    pub fn vmas(&self) -> impl Iterator<Item = (u64, &Vma)> {
        self.vmas.iter().map(|(&s, v)| (s, v))
    }

    /// Split the mapping that spans `at`, if any, so that `at` is a boundary.
    fn split_at(&mut self, at: u64) {
        let Some((&start, vma)) = self.vmas.range_mut(..at).next_back() else { return };
        if vma.end <= at {
            return;
        }
        let mut hi = vma.clone();
        vma.end = at;
        if let VmaKind::File { offset, .. } = &mut hi.kind {
            *offset += at - start;
        }
        self.vmas.insert(at, hi);
    }

    fn check_range(start: u64, len: u64) -> KResult<u64> {
        if !start.is_multiple_of(PAGE) || len == 0 {
            return Err(Errno::EINVAL);
        }
        let end = start.checked_add(page_up(len)).ok_or(Errno::ENOMEM)?;
        if end > USER_END { Err(Errno::ENOMEM) } else { Ok(end) }
    }

    /// Lowest address of a free gap of `len` bytes, searching downwards from
    /// [`MMAP_TOP`].
    fn find_free(&self, len: u64) -> KResult<u64> {
        let mut top = MMAP_TOP;
        for (&start, vma) in self.vmas.range(..MMAP_TOP).rev() {
            let gap_lo = vma.end.max(MMAP_MIN);
            if gap_lo < top && top - gap_lo >= len {
                return Ok(top - len);
            }
            top = top.min(start);
            if top <= MMAP_MIN {
                return Err(Errno::ENOMEM);
            }
        }
        if top - MMAP_MIN >= len { Ok(top - len) } else { Err(Errno::ENOMEM) }
    }

    /// True when nothing is mapped in `[start, end)`.
    fn is_free(&self, start: u64, end: u64) -> bool {
        self.vmas.range(..end).next_back().is_none_or(|(_, v)| v.end <= start)
    }

    /// Create a mapping of `len` bytes. With `fixed`, it replaces whatever
    /// was mapped at that address (`MAP_FIXED`); otherwise a free range is
    /// chosen. Returns the start address.
    pub fn map(&mut self, mm: &mut Mm, fixed: Option<u64>, len: u64, prot: Prot, kind: VmaKind, label: &'static str) -> KResult<u64> {
        if len == 0 {
            return Err(Errno::EINVAL);
        }
        let len = page_up(len);
        let start = match fixed {
            Some(a) => {
                Self::check_range(a, len)?;
                self.unmap(mm, a, len)?;
                a
            }
            None => self.find_free(len)?,
        };
        self.vmas.insert(start, Vma { end: start + len, prot, kind, label });
        Ok(start)
    }

    fn release(&mut self, mm: &mut Mm, start: u64, end: u64) {
        let mut freed = Vec::new();
        pt::unmap_range(self.arch, mm.mem, self.root, start, end, &mut |_, pa| freed.push(pa));
        for pa in freed {
            mm.frames.free(pa);
        }
        self.dirty = true;
    }

    /// Remove the mappings in `[start, start + len)` and free their frames.
    pub fn unmap(&mut self, mm: &mut Mm, start: u64, len: u64) -> KResult<()> {
        let end = Self::check_range(start, len)?;
        self.split_at(start);
        self.split_at(end);
        let keys: Vec<u64> = self.vmas.range(start..end).map(|(&k, _)| k).collect();
        if keys.is_empty() {
            return Ok(());
        }
        for k in keys {
            self.vmas.remove(&k);
        }
        self.release(mm, start, end);
        Ok(())
    }

    /// Change the protection of `[start, start + len)`; the whole range must
    /// be mapped (`ENOMEM` otherwise, as on Linux).
    pub fn protect(&mut self, mm: &mut Mm, start: u64, len: u64, prot: Prot) -> KResult<()> {
        if len == 0 {
            return if start.is_multiple_of(PAGE) { Ok(()) } else { Err(Errno::EINVAL) };
        }
        let end = Self::check_range(start, len)?;
        let mut at = start;
        while at < end {
            at = self.find(at).ok_or(Errno::ENOMEM)?.1.end;
        }
        self.split_at(start);
        self.split_at(end);
        for (_, vma) in self.vmas.range_mut(start..end) {
            vma.prot = prot;
        }
        pt::protect_range(self.arch, mm.mem, self.root, start, end, prot);
        self.dirty = true;
        Ok(())
    }

    /// Drop the pages of `[start, start + len)` so that they read as fresh
    /// (zero, or file contents) again: `madvise(MADV_DONTNEED)`.
    pub fn discard(&mut self, mm: &mut Mm, start: u64, len: u64) -> KResult<()> {
        let end = Self::check_range(start, len)?;
        self.release(mm, start, end);
        Ok(())
    }

    /// Make the page at `page` present and return its frame.
    fn populate(&mut self, mm: &mut Mm, page: u64) -> Result<u64, Segv> {
        let (start, vma) = self.find(page).ok_or(Segv::NotMapped)?;
        let pa = mm.frames.alloc().map_err(|_| Segv::OutOfMemory)?;
        mm.mem.zero_frame(pa);
        if let VmaKind::File { blob, offset, limit } = &vma.kind {
            let off = offset + (page - start);
            let data = blob.as_slice();
            let end = (*limit).min(data.len() as u64).min(off + PAGE);
            if off < end {
                mm.mem.write(pa, &data[off as usize..end as usize]);
            }
        }
        let prot = vma.prot;
        if pt::map(self.arch, mm.mem, mm.frames, self.root, page, pa, prot).is_err() {
            mm.frames.free(pa);
            return Err(Segv::OutOfMemory);
        }
        if prot.x() {
            // aarch64 needs its instruction cache synchronized
            self.dirty = true;
        }
        Ok(pa)
    }

    /// Resolve a user-mode fault at `addr`. `Ok` means the access can be
    /// retried.
    pub fn fault(&mut self, mm: &mut Mm, addr: u64, write: bool, exec: bool) -> Result<(), Segv> {
        let (_, vma) = self.find(addr).ok_or(Segv::NotMapped)?;
        let prot = vma.prot;
        if (write && !prot.w()) || (exec && !prot.x()) || (!write && !exec && !prot.r()) {
            return Err(Segv::Denied);
        }
        let page = page_down(addr);
        match pt::lookup(self.arch, mm.mem, self.root, page) {
            Some((pa, have)) => {
                // present with stale rights (or a spurious fault): refresh
                if have != prot {
                    pt::map(self.arch, mm.mem, mm.frames, self.root, page, pa, prot).map_err(|_| Segv::OutOfMemory)?;
                }
                self.dirty = true;
                Ok(())
            }
            None => self.populate(mm, page).map(|_| ()),
        }
    }

    /// The frame behind `page` for a kernel access needing `want`.
    fn frame_for(&mut self, mm: &mut Mm, page: u64, want: Prot) -> KResult<u64> {
        let (_, vma) = self.find(page).ok_or(Errno::EFAULT)?;
        if !vma.prot.allows(want) {
            return Err(Errno::EFAULT);
        }
        match pt::lookup(self.arch, mm.mem, self.root, page) {
            Some((pa, _)) => Ok(pa),
            None => self.populate(mm, page).map_err(|e| if e == Segv::OutOfMemory { Errno::ENOMEM } else { Errno::EFAULT }),
        }
    }

    /// Copy from user memory at `addr` into `buf`.
    pub fn read(&mut self, mm: &mut Mm, addr: u64, buf: &mut [u8]) -> KResult<()> {
        let mut done = 0;
        while done < buf.len() {
            let a = addr.checked_add(done as u64).ok_or(Errno::EFAULT)?;
            let n = ((PAGE - a % PAGE) as usize).min(buf.len() - done);
            let pa = self.frame_for(mm, page_down(a), Prot::R)?;
            mm.mem.read(pa + a % PAGE, &mut buf[done..done + n]);
            done += n;
        }
        Ok(())
    }

    /// Copy `data` to user memory at `addr`.
    pub fn write(&mut self, mm: &mut Mm, addr: u64, data: &[u8]) -> KResult<()> {
        let mut done = 0;
        while done < data.len() {
            let a = addr.checked_add(done as u64).ok_or(Errno::EFAULT)?;
            let n = ((PAGE - a % PAGE) as usize).min(data.len() - done);
            let pa = self.frame_for(mm, page_down(a), Prot(2))?;
            mm.mem.write(pa + a % PAGE, &data[done..done + n]);
            done += n;
        }
        Ok(())
    }

    /// A NUL-terminated string at `addr`, without the NUL; `ENAMETOOLONG`
    /// past `max` bytes.
    pub fn read_cstr(&mut self, mm: &mut Mm, addr: u64, max: usize) -> KResult<Vec<u8>> {
        let mut out = Vec::new();
        let mut a = addr;
        loop {
            let n = (PAGE - a % PAGE) as usize;
            let mut chunk = [0u8; PAGE as usize];
            self.read(mm, a, &mut chunk[..n])?;
            if let Some(i) = chunk[..n].iter().position(|&b| b == 0) {
                out.extend_from_slice(&chunk[..i]);
                return if out.len() > max { Err(Errno::ENAMETOOLONG) } else { Ok(out) };
            }
            out.extend_from_slice(&chunk[..n]);
            if out.len() > max {
                return Err(Errno::ENAMETOOLONG);
            }
            a = a.checked_add(n as u64).ok_or(Errno::EFAULT)?;
        }
    }

    /// `brk(2)`: move the program break, returning the (possibly unchanged)
    /// break.
    pub fn set_brk(&mut self, mm: &mut Mm, new: u64) -> u64 {
        if new < self.brk_start || new > MMAP_MIN {
            return self.brk;
        }
        let (old_end, new_end) = (page_up(self.brk), page_up(new));
        if new_end > old_end {
            if !self.is_free(old_end, new_end) {
                return self.brk;
            }
            self.vmas.insert(old_end, Vma { end: new_end, prot: Prot::RW, kind: VmaKind::Anon, label: "[heap]" });
        } else if new_end < old_end && self.unmap(mm, new_end, old_end - new_end).is_err() {
            return self.brk;
        }
        self.brk = new;
        self.brk
    }

    /// `mremap(2)` for a range inside one mapping: shrink or grow in place,
    /// or move (`may_move`) keeping the populated pages.
    pub fn remap(&mut self, mm: &mut Mm, old: u64, old_len: u64, new_len: u64, may_move: bool) -> KResult<u64> {
        let old_end = Self::check_range(old, old_len)?;
        let (old_len, new_len) = (page_up(old_len), page_up(new_len));
        if new_len == 0 {
            return Err(Errno::EINVAL);
        }
        let (_, vma) = self.find(old).ok_or(Errno::EFAULT)?;
        if vma.end < old_end {
            return Err(Errno::EFAULT);
        }
        if new_len <= old_len {
            if new_len < old_len {
                self.unmap(mm, old + new_len, old_len - new_len)?;
            }
            return Ok(old);
        }
        self.split_at(old);
        self.split_at(old_end);
        let vma = self.vmas.get(&old).ok_or(Errno::EFAULT)?.clone();
        let grown_end = old.checked_add(new_len).ok_or(Errno::ENOMEM)?;
        if grown_end <= USER_END && self.is_free(old_end, grown_end) {
            if let Some(v) = self.vmas.get_mut(&old) {
                v.end = grown_end;
            }
            return Ok(old);
        }
        if !may_move {
            return Err(Errno::ENOMEM);
        }
        let new = self.find_free(new_len)?;
        let mut pages = Vec::new();
        pt::unmap_range(self.arch, mm.mem, self.root, old, old_end, &mut |va, pa| pages.push((va, pa)));
        self.vmas.remove(&old);
        self.vmas.insert(new, Vma { end: new + new_len, ..vma });
        for (va, pa) in pages {
            if pt::map(self.arch, mm.mem, mm.frames, self.root, new + (va - old), pa, vma.prot).is_err() {
                mm.frames.free(pa);
                return Err(Errno::ENOMEM);
            }
        }
        self.dirty = true;
        Ok(new)
    }

    /// A full copy of this address space (`fork`): same mappings, every
    /// populated page duplicated.
    pub fn fork(&mut self, mm: &mut Mm, kernel_root: u64) -> KResult<AddressSpace> {
        let mut child = AddressSpace::new(self.arch, mm, kernel_root)?;
        child.vmas = self.vmas.clone();
        child.brk_start = self.brk_start;
        child.brk = self.brk;
        let mut pages = Vec::new();
        pt::for_each(self.arch, mm.mem, self.root, 0, USER_END, &mut |va, pa, prot| pages.push((va, pa, prot)));
        let mut buf = [0u8; PAGE as usize];
        for (va, pa, prot) in pages {
            let copy = match mm.frames.alloc() {
                Ok(f) => f,
                Err(e) => {
                    child.destroy(mm);
                    return Err(e);
                }
            };
            mm.mem.read(pa, &mut buf);
            mm.mem.write(copy, &buf);
            if let Err(e) = pt::map(self.arch, mm.mem, mm.frames, child.root, va, copy, prot) {
                mm.frames.free(copy);
                child.destroy(mm);
                return Err(e);
            }
        }
        Ok(child)
    }

    /// Free every frame and table of this address space.
    pub fn destroy(mut self, mm: &mut Mm) {
        self.release(mm, 0, USER_END);
        pt::free_tables(self.arch, mm.mem, mm.frames, self.root);
        self.vmas.clear();
    }

    /// The text of `/proc/self/maps`.
    pub fn maps(&self) -> String {
        let mut s = String::new();
        for (start, v) in self.vmas() {
            let p = v.prot;
            let off = match &v.kind {
                VmaKind::File { offset, .. } => *offset,
                VmaKind::Anon => 0,
            };
            s.push_str(&format!(
                "{:08x}-{:08x} {}{}{}p {:08x} 00:00 0 {}\n",
                start,
                v.end,
                if p.r() { 'r' } else { '-' },
                if p.w() { 'w' } else { '-' },
                if p.x() { 'x' } else { '-' },
                off,
                v.label
            ));
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::FakeMem;

    struct World {
        mem: FakeMem,
        frames: FrameAlloc,
    }

    impl World {
        fn new() -> World {
            let mut frames = FrameAlloc::new(0x100_0000, 0x200_0000);
            frames.add_free(0x100_0000, 0x200_0000);
            World { mem: FakeMem::default(), frames }
        }
        fn mm(&mut self) -> Mm<'_> {
            Mm { mem: &mut self.mem, frames: &mut self.frames }
        }
    }

    fn space(w: &mut World) -> AddressSpace {
        AddressSpace::new(Arch::X86_64, &mut w.mm(), 0).unwrap()
    }

    #[test]
    fn anonymous_memory_is_zero_and_holds_what_is_written() {
        let mut w = World::new();
        let mut s = space(&mut w);
        let free0 = w.frames.free_frames();
        let a = s.map(&mut w.mm(), None, 3 * PAGE + 1, Prot::RW, VmaKind::Anon, "").unwrap();
        assert_eq!(a, MMAP_TOP - 4 * PAGE);
        assert_eq!(w.frames.free_frames(), free0, "nothing is populated before it is touched");
        let mut buf = [1u8; 16];
        s.read(&mut w.mm(), a + PAGE - 8, &mut buf).unwrap();
        assert_eq!(buf, [0; 16]);
        s.write(&mut w.mm(), a + PAGE - 3, b"hello!").unwrap();
        let mut back = [0u8; 6];
        s.read(&mut w.mm(), a + PAGE - 3, &mut back).unwrap();
        assert_eq!(&back, b"hello!");
        // a second mapping goes below the first
        let b = s.map(&mut w.mm(), None, PAGE, Prot::RW, VmaKind::Anon, "").unwrap();
        assert_eq!(b, a - PAGE);
        // a hole is reused
        s.unmap(&mut w.mm(), a + PAGE, PAGE).unwrap();
        assert_eq!(s.map(&mut w.mm(), None, PAGE, Prot::R, VmaKind::Anon, "").unwrap(), a + PAGE);
    }

    #[test]
    fn bad_pointers_are_efault_not_a_crash() {
        let mut w = World::new();
        let mut s = space(&mut w);
        let a = s.map(&mut w.mm(), Some(0x40_0000), PAGE, Prot::R, VmaKind::Anon, "").unwrap();
        let mut b = [0u8; 4];
        assert_eq!(s.read(&mut w.mm(), 0x1000, &mut b), Err(Errno::EFAULT));
        assert_eq!(s.read(&mut w.mm(), a + PAGE - 2, &mut b), Err(Errno::EFAULT), "runs off the end");
        assert_eq!(s.write(&mut w.mm(), a, b"x"), Err(Errno::EFAULT), "read-only mapping");
        assert_eq!(s.read(&mut w.mm(), u64::MAX - 1, &mut b), Err(Errno::EFAULT));
        assert_eq!(s.map(&mut w.mm(), Some(0x40_0001), PAGE, Prot::R, VmaKind::Anon, ""), Err(Errno::EINVAL));
        assert_eq!(s.map(&mut w.mm(), Some(USER_END), PAGE, Prot::R, VmaKind::Anon, ""), Err(Errno::ENOMEM));
        assert_eq!(s.map(&mut w.mm(), None, 0, Prot::R, VmaKind::Anon, ""), Err(Errno::EINVAL));
    }

    #[test]
    fn file_mappings_read_the_file_then_zeros_past_the_limit() {
        let mut w = World::new();
        let mut s = space(&mut w);
        let mut data = alloc::vec![0u8; 6000];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let kind = VmaKind::File { blob: Blob::from(data.clone()), offset: 0x100, limit: 5000 };
        let a = s.map(&mut w.mm(), Some(0x60_0000), 2 * PAGE, Prot::RW, kind, "/bin/x").unwrap();
        let mut got = alloc::vec![0u8; 2 * PAGE as usize];
        s.read(&mut w.mm(), a, &mut got).unwrap();
        assert!(got[..4744] == data[0x100..5000]);
        assert!(got[4744..].iter().all(|&b| b == 0), "bss after the file part");
        // splitting keeps the file offset of the upper half right
        s.protect(&mut w.mm(), a + PAGE, PAGE, Prot::R).unwrap();
        s.discard(&mut w.mm(), a, 2 * PAGE).unwrap();
        let mut b = [0u8; 4];
        s.read(&mut w.mm(), a + PAGE, &mut b).unwrap();
        assert_eq!(&b, &data[0x100 + 4096..0x100 + 4100]);
        assert!(s.maps().contains("00600000-00601000 rw-p 00000100 00:00 0 /bin/x\n"));
        assert!(s.maps().contains("00601000-00602000 r--p 00001100 00:00 0 /bin/x\n"));
    }

    #[test]
    fn faults_populate_or_report_the_reason() {
        let mut w = World::new();
        let mut s = space(&mut w);
        let a = s.map(&mut w.mm(), Some(0x50_0000), 2 * PAGE, Prot::R, VmaKind::Anon, "").unwrap();
        assert_eq!(s.fault(&mut w.mm(), 0x1234, false, false), Err(Segv::NotMapped));
        assert_eq!(s.fault(&mut w.mm(), a + 5, true, false), Err(Segv::Denied));
        assert_eq!(s.fault(&mut w.mm(), a + 5, false, true), Err(Segv::Denied));
        assert_eq!(s.fault(&mut w.mm(), a + 5, false, false), Ok(()));
        assert!(pt::lookup(s.arch, &w.mem, s.root, a).is_some());
        // PROT_NONE keeps the frame but denies everything
        s.write(&mut w.mm(), a, b"").unwrap();
        s.protect(&mut w.mm(), a, PAGE, Prot::NONE).unwrap();
        assert_eq!(s.fault(&mut w.mm(), a, false, false), Err(Segv::Denied));
        // upgrading rights is seen by the next fault on the present page
        s.protect(&mut w.mm(), a, PAGE, Prot::RW).unwrap();
        assert_eq!(s.fault(&mut w.mm(), a, true, false), Ok(()));
        assert_eq!(pt::lookup(s.arch, &w.mem, s.root, a).unwrap().1, Prot::RW);
        // mprotect over a hole fails
        assert_eq!(s.protect(&mut w.mm(), a, 3 * PAGE, Prot::R), Err(Errno::ENOMEM));
        assert_eq!(s.protect(&mut w.mm(), a, 0, Prot::R), Ok(()));
        assert_eq!(s.protect(&mut w.mm(), a + 1, 0, Prot::R), Err(Errno::EINVAL));
    }

    #[test]
    fn protect_none_then_back_keeps_the_data() {
        let mut w = World::new();
        let mut s = space(&mut w);
        let a = s.map(&mut w.mm(), None, PAGE, Prot::RW, VmaKind::Anon, "").unwrap();
        s.write(&mut w.mm(), a, b"keep").unwrap();
        s.protect(&mut w.mm(), a, PAGE, Prot::NONE).unwrap();
        let mut b = [0u8; 4];
        assert_eq!(s.read(&mut w.mm(), a, &mut b), Err(Errno::EFAULT));
        s.protect(&mut w.mm(), a, PAGE, Prot::R).unwrap();
        s.read(&mut w.mm(), a, &mut b).unwrap();
        assert_eq!(&b, b"keep");
    }

    #[test]
    fn unmap_frees_frames_and_splits_mappings() {
        let mut w = World::new();
        let mut s = space(&mut w);
        let a = s.map(&mut w.mm(), None, 8 * PAGE, Prot::RW, VmaKind::Anon, "").unwrap();
        for i in 0..8 {
            s.write(&mut w.mm(), a + i * PAGE, &[i as u8]).unwrap();
        }
        let before = w.frames.free_frames();
        s.unmap(&mut w.mm(), a + 2 * PAGE, 3 * PAGE).unwrap();
        assert_eq!(w.frames.free_frames(), before + 3);
        assert!(s.find(a + 2 * PAGE).is_none() && s.find(a + 4 * PAGE).is_none());
        assert_eq!(s.find(a + PAGE).unwrap().0, a);
        assert_eq!(s.find(a + 5 * PAGE).unwrap().0, a + 5 * PAGE);
        let mut b = [0u8; 1];
        s.read(&mut w.mm(), a + 7 * PAGE, &mut b).unwrap();
        assert_eq!(b[0], 7);
        assert!(s.dirty);
        // unmapping nothing is fine; a misaligned start is not
        s.unmap(&mut w.mm(), 0x7000_0000, PAGE).unwrap();
        assert_eq!(s.unmap(&mut w.mm(), a + 1, PAGE), Err(Errno::EINVAL));
        assert_eq!(s.vmas().count(), 2);
    }

    #[test]
    fn fork_copies_pages_and_destroy_returns_every_frame() {
        let mut w = World::new();
        let start = w.frames.free_frames();
        let mut s = space(&mut w);
        let a = s.map(&mut w.mm(), None, 2 * PAGE, Prot::RW, VmaKind::Anon, "").unwrap();
        s.write(&mut w.mm(), a, b"parent").unwrap();
        s.brk_start = 0x80_0000;
        s.brk = 0x80_0000;
        let mut c = s.fork(&mut w.mm(), 0).unwrap();
        c.write(&mut w.mm(), a, b"child!").unwrap();
        let mut b = [0u8; 6];
        s.read(&mut w.mm(), a, &mut b).unwrap();
        assert_eq!(&b, b"parent");
        c.read(&mut w.mm(), a, &mut b).unwrap();
        assert_eq!(&b, b"child!");
        assert_eq!(c.brk, 0x80_0000);
        c.destroy(&mut w.mm());
        s.destroy(&mut w.mm());
        assert_eq!(w.frames.free_frames(), start);
    }

    #[test]
    fn fork_without_memory_fails_cleanly() {
        let mut w = World::new();
        let mut s = space(&mut w);
        let a = s.map(&mut w.mm(), None, 4 * PAGE, Prot::RW, VmaKind::Anon, "").unwrap();
        for i in 0..4 {
            s.write(&mut w.mm(), a + i * PAGE, b"x").unwrap();
        }
        // leave too few frames for the copy
        let mut hold = Vec::new();
        while w.frames.free_frames() > 3 {
            hold.push(w.frames.alloc().unwrap());
        }
        assert!(s.fork(&mut w.mm(), 0).is_err());
        assert_eq!(w.frames.free_frames(), 3, "the partial child was released");
        while w.frames.alloc().is_ok() {}
        let b = s.map(&mut w.mm(), None, PAGE, Prot::RW, VmaKind::Anon, "").unwrap();
        assert_eq!(s.write(&mut w.mm(), b, b"x"), Err(Errno::ENOMEM));
        assert_eq!(s.fault(&mut w.mm(), b, true, false), Err(Segv::OutOfMemory));
    }

    #[test]
    fn brk_grows_and_shrinks_the_heap() {
        let mut w = World::new();
        let mut s = space(&mut w);
        s.brk_start = 0x80_0000;
        s.brk = 0x80_0000;
        assert_eq!(s.set_brk(&mut w.mm(), 0), 0x80_0000);
        assert_eq!(s.set_brk(&mut w.mm(), 0x80_2800), 0x80_2800);
        s.write(&mut w.mm(), 0x80_2000, b"heap").unwrap();
        assert!(s.maps().contains("[heap]"));
        assert_eq!(s.set_brk(&mut w.mm(), 0x80_0800), 0x80_0800);
        assert_eq!(s.write(&mut w.mm(), 0x80_2000, b"heap"), Err(Errno::EFAULT));
        // something in the way: the break does not move
        s.map(&mut w.mm(), Some(0x80_4000), PAGE, Prot::R, VmaKind::Anon, "").unwrap();
        assert_eq!(s.set_brk(&mut w.mm(), 0x80_8000), 0x80_0800);
    }

    #[test]
    fn remap_grows_in_place_or_moves_with_its_pages() {
        let mut w = World::new();
        let mut s = space(&mut w);
        let a = s.map(&mut w.mm(), Some(0x2000_0000), 2 * PAGE, Prot::RW, VmaKind::Anon, "").unwrap();
        s.write(&mut w.mm(), a + PAGE, b"data").unwrap();
        // room after it: grows in place
        assert_eq!(s.remap(&mut w.mm(), a, 2 * PAGE, 4 * PAGE, false), Ok(a));
        // blocked: cannot grow without moving
        s.map(&mut w.mm(), Some(a + 4 * PAGE), PAGE, Prot::R, VmaKind::Anon, "").unwrap();
        assert_eq!(s.remap(&mut w.mm(), a, 4 * PAGE, 8 * PAGE, false), Err(Errno::ENOMEM));
        let b = s.remap(&mut w.mm(), a, 4 * PAGE, 8 * PAGE, true).unwrap();
        assert_ne!(b, a);
        let mut buf = [0u8; 4];
        s.read(&mut w.mm(), b + PAGE, &mut buf).unwrap();
        assert_eq!(&buf, b"data");
        assert!(s.find(a).is_none());
        // shrinking unmaps the tail
        assert_eq!(s.remap(&mut w.mm(), b, 8 * PAGE, PAGE, false), Ok(b));
        assert!(s.find(b + PAGE).is_none());
        assert_eq!(s.remap(&mut w.mm(), b, PAGE, 0, true), Err(Errno::EINVAL));
        assert_eq!(s.remap(&mut w.mm(), 0x3000_0000, PAGE, 2 * PAGE, true), Err(Errno::EFAULT));
    }

    #[test]
    fn c_strings_are_read_across_pages_with_a_limit() {
        let mut w = World::new();
        let mut s = space(&mut w);
        let a = s.map(&mut w.mm(), None, 2 * PAGE, Prot::RW, VmaKind::Anon, "").unwrap();
        s.write(&mut w.mm(), a + PAGE - 3, b"abcdef\0").unwrap();
        assert_eq!(s.read_cstr(&mut w.mm(), a + PAGE - 3, 100).unwrap(), b"abcdef");
        assert_eq!(s.read_cstr(&mut w.mm(), a + PAGE - 3, 4), Err(Errno::ENAMETOOLONG));
        s.write(&mut w.mm(), a, &[b'x'; 2 * PAGE as usize]).unwrap();
        assert_eq!(s.read_cstr(&mut w.mm(), a, 1 << 20), Err(Errno::EFAULT), "unterminated");
        assert_eq!(s.read_cstr(&mut w.mm(), a, 100), Err(Errno::ENAMETOOLONG));
    }

    #[test]
    fn the_address_space_can_fill_up() {
        let mut w = World::new();
        let mut s = space(&mut w);
        assert_eq!(s.map(&mut w.mm(), None, MMAP_TOP, Prot::R, VmaKind::Anon, ""), Err(Errno::ENOMEM));
        let big = MMAP_TOP - MMAP_MIN - PAGE;
        s.map(&mut w.mm(), None, big, Prot::NONE, VmaKind::Anon, "").unwrap();
        assert_eq!(s.map(&mut w.mm(), None, 2 * PAGE, Prot::R, VmaKind::Anon, ""), Err(Errno::ENOMEM));
        assert_eq!(s.map(&mut w.mm(), None, PAGE, Prot::R, VmaKind::Anon, ""), Ok(MMAP_MIN));
        assert_eq!(s.map(&mut w.mm(), None, PAGE, Prot::R, VmaKind::Anon, ""), Err(Errno::ENOMEM));
    }
}
