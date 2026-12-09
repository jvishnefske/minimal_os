//! Freestanding runtime symbols.
//!
//! The init binary links with `-nostdlib -nostartfiles -static`, so no libc
//! provides the symbols that rustc/LLVM and `compiler_builtins` expect on a
//! `*-linux-gnu` target. Without these the link fails with undefined
//! references to `memset`, `memcpy` and `getauxval`.
//!
//! The memory routines use volatile accesses so LLVM's loop-idiom pass cannot
//! turn their bodies back into calls to themselves.

use core::ptr::{read_volatile, write_volatile};

/// # Safety
/// `dest` must be valid for `n` byte writes.
#[no_mangle]
pub unsafe extern "C" fn memset(dest: *mut u8, c: i32, n: usize) -> *mut u8 {
    let mut i = 0;
    while i < n {
        write_volatile(dest.add(i), c as u8);
        i += 1;
    }
    dest
}

/// # Safety
/// `src` must be valid for `n` byte reads, `dest` for `n` byte writes, and the
/// two regions must not overlap.
#[no_mangle]
pub unsafe extern "C" fn memcpy(dest: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    let mut i = 0;
    while i < n {
        write_volatile(dest.add(i), read_volatile(src.add(i)));
        i += 1;
    }
    dest
}

/// # Safety
/// `src` must be valid for `n` byte reads and `dest` for `n` byte writes; the
/// regions may overlap.
#[no_mangle]
pub unsafe extern "C" fn memmove(dest: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    if (dest as usize) <= (src as usize) {
        return memcpy(dest, src, n);
    }
    let mut i = n;
    while i > 0 {
        i -= 1;
        write_volatile(dest.add(i), read_volatile(src.add(i)));
    }
    dest
}

/// # Safety
/// `a` and `b` must be valid for `n` byte reads.
#[no_mangle]
pub unsafe extern "C" fn memcmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    let mut i = 0;
    while i < n {
        let x = read_volatile(a.add(i));
        let y = read_volatile(b.add(i));
        if x != y {
            return x as i32 - y as i32;
        }
        i += 1;
    }
    0
}

/// # Safety
/// `a` and `b` must be valid for `n` byte reads.
#[no_mangle]
pub unsafe extern "C" fn bcmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    memcmp(a, b, n)
}

/// Referenced by the aarch64 CPU-feature constructors in `compiler_builtins`
/// (`init_have_lse_atomics`, `__init_cpu_features`). With `-nostartfiles`
/// those constructors never run, and reporting no auxv entries makes any
/// caller fall back to the baseline ARMv8.0 code paths.
#[no_mangle]
pub extern "C" fn getauxval(_type: u64) -> u64 {
    0
}
