// SPDX-License-Identifier: MIT
//! virtio over MMIO (clean-room spec 02): the modern MMIO transport, device
//! initialisation and feature negotiation, configuration space, split
//! virtqueues, and the platform driver that turns each virtio-mmio slot
//! into a record on the virtio bus.
//!
//! Register offsets, status and feature bit numbers, and structure layouts
//! are those of OASIS "Virtual I/O Device (VIRTIO) Version 1.2".

pub mod mmio;
pub mod queue;

pub use mmio::{MmioDriver, Transport};
pub use queue::{Chain, Done, SplitQueue};

/// Device status bits (VIRTIO 1.2, "Device Status Field").
pub mod status {
    /// the guest has noticed the device
    pub const ACKNOWLEDGE: u32 = 1;
    /// the guest knows how to drive the device
    pub const DRIVER: u32 = 2;
    /// the driver is set up and ready to drive the device
    pub const DRIVER_OK: u32 = 4;
    /// feature negotiation is complete
    pub const FEATURES_OK: u32 = 8;
    /// the device hit an error it cannot recover from without a reset
    pub const DEVICE_NEEDS_RESET: u32 = 64;
    /// the guest has given up on the device
    pub const FAILED: u32 = 128;
}

/// Transport-level feature bits (VIRTIO 1.2, "Reserved Feature Bits").
pub mod feature {
    /// indirect descriptors (not implemented)
    pub const RING_INDIRECT_DESC: u32 = 28;
    /// event-index notification suppression (not implemented)
    pub const RING_EVENT_IDX: u32 = 29;
    /// a modern (version 1 or later) device
    pub const VERSION_1: u32 = 32;
    /// packed virtqueues (not implemented)
    pub const RING_PACKED: u32 = 34;
}

/// Device type numbers (VIRTIO 1.2, "Device Types").
pub mod device_type {
    /// no device in this slot
    pub const NONE: u32 = 0;
    /// network card
    pub const NET: u32 = 1;
    /// block device
    pub const BLOCK: u32 = 2;
    /// console
    pub const CONSOLE: u32 = 3;
    /// entropy source
    pub const ENTROPY: u32 = 4;
}

/// The bit for feature number `n` in a 64-bit feature set.
pub const fn bit(n: u32) -> u64 {
    1 << n
}
