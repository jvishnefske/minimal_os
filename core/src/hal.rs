//! What the portable core needs from the machine.

use crate::arch::UserFrame;

/// Access to physical memory through the kernel's linear mapping.
///
/// Addresses are physical; the core only passes addresses of frames it got
/// from the frame allocator or found in a page table it built.
pub trait PhysMem {
    /// Copy `buf.len()` bytes from physical address `pa`.
    fn read(&self, pa: u64, buf: &mut [u8]);
    /// Copy `data` to physical address `pa`.
    fn write(&mut self, pa: u64, data: &[u8]);
    /// Zero the 4 KiB frame at `pa`.
    fn zero_frame(&mut self, pa: u64) {
        self.write(pa, &[0u8; 4096]);
    }
    /// Read a little-endian word (a page-table entry).
    fn read_u64(&self, pa: u64) -> u64 {
        let mut b = [0u8; 8];
        self.read(pa, &mut b);
        u64::from_le_bytes(b)
    }
    /// Write a little-endian word (a page-table entry).
    fn write_u64(&mut self, pa: u64, v: u64) {
        self.write(pa, &v.to_le_bytes());
    }
}

/// The machine underneath the kernel: console, clocks and physical memory.
pub trait Hal: PhysMem {
    /// The register frame of this machine's user mode.
    type Frame: UserFrame;

    /// Write bytes to the console (serial port).
    fn console_write(&mut self, bytes: &[u8]);
    /// A received console byte, if one is waiting.
    fn console_read(&mut self) -> Option<u8>;
    /// Nanoseconds since boot, monotonic.
    fn now_ns(&self) -> u64;
    /// Wall-clock time at boot, in nanoseconds since the Unix epoch.
    fn boot_epoch_ns(&self) -> u64;
    /// A word of boot entropy (not cryptographic; see the limitations).
    fn entropy(&mut self) -> u64;
    /// `AT_HWCAP` and `AT_HWCAP2` for the auxiliary vector.
    fn hwcap(&self) -> (u64, u64) {
        (0, 0)
    }
}
