//! Carving up RAM at boot: which ranges are free, and where the heap goes.

use alloc::vec::Vec;

use super::{page_down, page_up};

/// The boot memory plan.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// `[start, end)` of the kernel heap.
    pub heap: (u64, u64),
    /// Free ranges for the frame allocator, page aligned, ascending.
    pub free: Vec<(u64, u64)>,
}

/// Subtract the `reserved` ranges from the `ram` ranges, then take the heap
/// (`heap_size` bytes, page aligned) from the start of the largest free
/// range. Returns `None` when no range can hold the heap.
pub fn plan(ram: &[(u64, u64)], reserved: &[(u64, u64)], heap_size: u64) -> Option<Plan> {
    let mut free: Vec<(u64, u64)> = ram.iter().map(|&(s, e)| (page_up(s), page_down(e))).filter(|&(s, e)| s < e).collect();
    for &(rs, re) in reserved {
        let (rs, re) = (page_down(rs), page_up(re));
        let mut next = Vec::new();
        for (s, e) in free {
            if re <= s || rs >= e {
                next.push((s, e));
                continue;
            }
            if s < rs {
                next.push((s, rs));
            }
            if re < e {
                next.push((re, e));
            }
        }
        free = next;
    }
    free.sort_unstable();
    let heap_size = page_up(heap_size);
    let i = (0..free.len()).filter(|&i| free[i].1 - free[i].0 >= heap_size).max_by_key(|&i| free[i].1 - free[i].0)?;
    let heap = (free[i].0, free[i].0 + heap_size);
    free[i].0 = heap.1;
    free.retain(|&(s, e)| s < e);
    Some(Plan { heap, free })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_ranges_are_cut_out_and_the_heap_comes_from_the_largest() {
        let ram = [(0x1000, 0x9f000), (0x10_0000, 0x800_0000)];
        let reserved = [(0x10_0000, 0x30_0123), (0x700_0000, 0x7ff_ffff)];
        let p = plan(&ram, &reserved, 0x10_0000).unwrap();
        assert_eq!(p.heap, (0x30_1000, 0x40_1000));
        assert_eq!(p.free, [(0x1000, 0x9f000), (0x40_1000, 0x700_0000)]);
    }

    #[test]
    fn a_reservation_in_the_middle_splits_a_range() {
        let p = plan(&[(0, 0x10_0000)], &[(0x4000, 0x8000)], 0x2000).unwrap();
        assert_eq!(p.heap, (0x8000, 0xa000));
        assert_eq!(p.free, [(0, 0x4000), (0xa000, 0x10_0000)]);
    }

    #[test]
    fn no_room_for_the_heap() {
        assert_eq!(plan(&[(0, 0x4000)], &[], 0x8000), None);
        assert_eq!(plan(&[(0x10, 0x20)], &[], 0x1000), None);
        // the heap may use a range up entirely
        let p = plan(&[(0, 0x4000)], &[], 0x4000).unwrap();
        assert_eq!((p.heap, p.free.len()), ((0, 0x4000), 0));
    }
}
