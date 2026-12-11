//! The physical frame allocator: a bitmap over one span of RAM.

use alloc::vec;
use alloc::vec::Vec;

use super::PAGE;
use crate::errno::{Errno, KResult};

/// Hands out 4 KiB physical frames.
pub struct FrameAlloc {
    /// physical address of frame 0 of the bitmap
    base: u64,
    /// one bit per frame, set when free
    bits: Vec<u64>,
    free: usize,
    total: usize,
    /// word to start searching at
    hint: usize,
}

impl FrameAlloc {
    /// An allocator covering `[lo, hi)` with every frame in use; hand it
    /// memory with [`FrameAlloc::add_free`].
    pub fn new(lo: u64, hi: u64) -> Self {
        let base = lo & !(PAGE - 1);
        let frames = hi.saturating_sub(base).div_ceil(PAGE) as usize;
        FrameAlloc { base, bits: vec![0; frames.div_ceil(64)], free: 0, total: 0, hint: 0 }
    }

    /// Mark the whole frames inside `[start, end)` as free.
    pub fn add_free(&mut self, start: u64, end: u64) {
        let mut pa = super::page_up(start);
        while pa + PAGE <= end {
            if let Some((w, b)) = self.index(pa)
                && self.bits[w] & (1 << b) == 0
            {
                self.bits[w] |= 1 << b;
                self.free += 1;
                self.total += 1;
            }
            pa += PAGE;
        }
    }

    fn index(&self, pa: u64) -> Option<(usize, u32)> {
        let n = pa.checked_sub(self.base)? / PAGE;
        let w = (n / 64) as usize;
        (w < self.bits.len()).then_some((w, (n % 64) as u32))
    }

    /// Take a frame. Its contents are whatever was there before.
    pub fn alloc(&mut self) -> KResult<u64> {
        let n = self.bits.len();
        for i in 0..n {
            let w = (self.hint + i) % n;
            if self.bits[w] != 0 {
                let b = self.bits[w].trailing_zeros();
                self.bits[w] &= !(1 << b);
                self.free -= 1;
                self.hint = w;
                return Ok(self.base + (w as u64 * 64 + b as u64) * PAGE);
            }
        }
        Err(Errno::ENOMEM)
    }

    /// Give a frame back. Freeing a frame twice, or one the allocator does
    /// not manage, is ignored.
    pub fn free(&mut self, pa: u64) {
        if let Some((w, b)) = self.index(pa)
            && self.bits[w] & (1 << b) == 0
        {
            self.bits[w] |= 1 << b;
            self.free += 1;
            self.hint = self.hint.min(w);
        }
    }

    /// Frames currently free.
    pub fn free_frames(&self) -> usize {
        self.free
    }

    /// Frames the allocator manages.
    pub fn total_frames(&self) -> usize {
        self.total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_each_frame_once_and_reuses_freed_ones() {
        let mut f = FrameAlloc::new(0x10_0000, 0x10_0000 + 200 * PAGE);
        assert_eq!(f.alloc(), Err(Errno::ENOMEM));
        // partial pages at either end are not usable
        f.add_free(0x10_0800, 0x10_0000 + 100 * PAGE + 5);
        assert_eq!((f.free_frames(), f.total_frames()), (99, 99));
        let mut got = Vec::new();
        while let Ok(pa) = f.alloc() {
            assert_eq!(pa % PAGE, 0);
            assert!((0x10_1000..0x10_0000 + 100 * PAGE).contains(&pa));
            got.push(pa);
        }
        got.sort_unstable();
        got.dedup();
        assert_eq!(got.len(), 99);
        f.free(got[70]);
        f.free(got[70]); // double free is ignored
        f.free(0x5000); // not ours
        f.free(0x9999_0000_0000);
        assert_eq!(f.free_frames(), 1);
        assert_eq!(f.alloc(), Ok(got[70]));
    }

    #[test]
    fn adding_the_same_range_twice_counts_once() {
        let mut f = FrameAlloc::new(0, 64 * PAGE);
        f.add_free(0, 8 * PAGE);
        f.add_free(4 * PAGE, 12 * PAGE);
        assert_eq!(f.free_frames(), 12);
    }
}
