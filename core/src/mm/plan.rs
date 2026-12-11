//! Carving up RAM at boot: which ranges are free, and where the heap goes.
//!
//! This runs before the heap exists, so it works in fixed-size arrays.

use super::{page_down, page_up};

/// Most free ranges a plan can hold.
pub const MAX_RANGES: usize = 32;

/// The boot memory plan.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// `[start, end)` of the kernel heap.
    pub heap: (u64, u64),
    ranges: [(u64, u64); MAX_RANGES],
    count: usize,
}

impl Plan {
    /// Free ranges for the frame allocator, page aligned.
    pub fn free(&self) -> &[(u64, u64)] {
        &self.ranges[..self.count]
    }
}

struct Ranges {
    r: [(u64, u64); MAX_RANGES],
    n: usize,
}

impl Ranges {
    fn push(&mut self, s: u64, e: u64) -> Option<()> {
        if s < e {
            *self.r.get_mut(self.n)? = (s, e);
            self.n += 1;
        }
        Some(())
    }
}

/// Subtract the `reserved` ranges from the `ram` ranges, then take the heap
/// (`heap_size` bytes, page aligned) from the start of the largest free
/// range. Returns `None` when no range can hold the heap (or memory is
/// fragmented beyond [`MAX_RANGES`]).
pub fn plan(ram: &[(u64, u64)], reserved: &[(u64, u64)], heap_size: u64) -> Option<Plan> {
    let mut free = Ranges { r: [(0, 0); MAX_RANGES], n: 0 };
    for &(s, e) in ram {
        free.push(page_up(s), page_down(e))?;
    }
    for &(rs, re) in reserved {
        let (rs, re) = (page_down(rs), page_up(re));
        let mut next = Ranges { r: [(0, 0); MAX_RANGES], n: 0 };
        for &(s, e) in &free.r[..free.n] {
            if re <= s || rs >= e {
                next.push(s, e)?;
            } else {
                next.push(s, rs.max(s))?;
                next.push(re.min(e), e)?;
            }
        }
        free = next;
    }
    let heap_size = page_up(heap_size);
    let i = (0..free.n).filter(|&i| free.r[i].1 - free.r[i].0 >= heap_size).max_by_key(|&i| free.r[i].1 - free.r[i].0)?;
    let heap = (free.r[i].0, free.r[i].0 + heap_size);
    free.r[i].0 = heap.1;
    let mut out = Ranges { r: [(0, 0); MAX_RANGES], n: 0 };
    for &(s, e) in &free.r[..free.n] {
        out.push(s, e)?;
    }
    Some(Plan { heap, ranges: out.r, count: out.n })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_ranges_are_cut_out_and_the_heap_comes_from_the_largest() {
        let ram = [(0x1000, 0x9f000), (0x10_0000, 0x800_0000)];
        let reserved = [(0x10_0000, 0x30_0123), (0x700_0000, 0x7ff_ffff), (0, 0)];
        let p = plan(&ram, &reserved, 0x10_0000).unwrap();
        assert_eq!(p.heap, (0x30_1000, 0x40_1000));
        assert_eq!(p.free(), [(0x1000, 0x9f000), (0x40_1000, 0x700_0000)]);
    }

    #[test]
    fn a_reservation_in_the_middle_splits_a_range() {
        let p = plan(&[(0, 0x10_0000)], &[(0x4000, 0x8000)], 0x2000).unwrap();
        assert_eq!(p.heap, (0x8000, 0xa000));
        assert_eq!(p.free(), [(0, 0x4000), (0xa000, 0x10_0000)]);
        // a reservation covering a whole range removes it
        let p = plan(&[(0, 0x4000), (0x8000, 0x10000)], &[(0, 0x5000)], 0x1000).unwrap();
        assert_eq!((p.heap, p.free()), ((0x8000, 0x9000), &[(0x9000, 0x10000)][..]));
    }

    #[test]
    fn no_room_for_the_heap() {
        assert_eq!(plan(&[(0, 0x4000)], &[], 0x8000), None);
        assert_eq!(plan(&[(0x10, 0x20)], &[], 0x1000), None);
        // the heap may use a range up entirely
        let p = plan(&[(0, 0x4000)], &[], 0x4000).unwrap();
        assert_eq!((p.heap, p.free().len()), ((0, 0x4000), 0));
    }

    #[test]
    fn too_many_fragments_is_a_failure_not_a_panic() {
        let ram: [(u64, u64); MAX_RANGES + 1] = core::array::from_fn(|i| (i as u64 * 0x10000, i as u64 * 0x10000 + 0x4000));
        assert_eq!(plan(&ram, &[], 0x1000), None);
        let holes: [(u64, u64); MAX_RANGES] = core::array::from_fn(|i| (i as u64 * 0x2000 + 0x1000, i as u64 * 0x2000 + 0x2000));
        assert_eq!(plan(&[(0, 0x100_0000)], &holes, 0x1000), None);
    }
}
