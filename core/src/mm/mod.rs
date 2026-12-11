//! Memory management: physical frames, page tables and user address spaces.

pub mod aspace;
pub mod blob;
pub mod frame;
pub mod plan;
pub mod pt;

pub use aspace::{AddressSpace, Mm, Vma, VmaKind};
pub use blob::Blob;
pub use frame::FrameAlloc;
pub use pt::Prot;

/// Page size on both architectures.
pub const PAGE: u64 = 4096;

/// Round down to a page boundary.
pub const fn page_down(a: u64) -> u64 {
    a & !(PAGE - 1)
}

/// Round up to a page boundary (saturating at the top of the address space).
pub const fn page_up(a: u64) -> u64 {
    match a.checked_add(PAGE - 1) {
        Some(v) => v & !(PAGE - 1),
        None => u64::MAX & !(PAGE - 1),
    }
}
