//! The portable core of minimal_os.
//!
//! Everything that does not need a privileged instruction lives here, in safe
//! Rust, so that it runs under `cargo test` on the host: the ELF loader, the
//! page-table and address-space logic, the frame allocator, the tmpfs and the
//! cpio unpacker, pipes, the tty line discipline, tasks, signals, futexes, the
//! scheduler and the Linux syscall layer for x86_64 and aarch64.
//!
//! The kernel binary supplies a [`hal::Hal`] (console, clock, interrupt
//! controller, physical memory access) and a loop that alternates between
//! [`kernel::Kernel::schedule`] and "enter user mode until the next trap".

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

pub mod abi;
pub mod arch;
pub mod bits;
pub mod block;
pub mod cmdline;
pub mod cpio;
pub mod dev;
pub mod elf;
pub mod errno;
pub mod fdt;
pub mod fs;
pub mod hal;
pub mod ioctl;
pub mod irq;
pub mod kernel;
pub mod mm;
pub mod nr;
pub mod pipe;
pub mod pvh;
pub mod slab;
pub mod sock;
pub mod syscall;
pub mod task;
pub mod tty;
pub mod virtio;

#[cfg(test)]
mod tests;
#[cfg(test)]
pub mod testutil;
