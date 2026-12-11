//! The kernel heap: a `linked_list_allocator` heap behind a lock that is only
//! ever taken on the one CPU with interrupts handled outside the kernel.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr::NonNull;

use linked_list_allocator::Heap;

struct KernelHeap(UnsafeCell<Heap>);

// SAFETY: the kernel runs on one CPU and never allocates in an interrupt
// handler (interrupts are only taken from user mode or in the idle loop, and
// their handlers do not allocate), so the heap is never entered twice.
unsafe impl Sync for KernelHeap {}

#[global_allocator]
static HEAP: KernelHeap = KernelHeap(UnsafeCell::new(Heap::empty()));

// SAFETY: allocation and deallocation are delegated to `Heap`, which hands
// out non-overlapping blocks of the region given to `init`; see the `Sync`
// impl for why the unsynchronized access is sound.
unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: exclusive access, as argued on the `Sync` impl.
        let heap = unsafe { &mut *self.0.get() };
        heap.allocate_first_fit(layout).map_or(core::ptr::null_mut(), NonNull::as_ptr)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: exclusive access as above; `ptr` came from `alloc` with
        // this layout (the `GlobalAlloc` contract), so it is non-null.
        unsafe { (*self.0.get()).deallocate(NonNull::new_unchecked(ptr), layout) };
    }
}

/// Give the heap its memory.
///
/// # Safety
/// `[start, start + size)` must be mapped, writable, unused by anything else
/// and stay that way forever; call this once, before the first allocation.
pub unsafe fn init(start: usize, size: usize) {
    // SAFETY: the caller's contract is exactly `Heap::init`'s.
    unsafe { (*HEAP.0.get()).init(start as *mut u8, size) };
}
