// SPDX-License-Identifier: MIT
//! The driver model (clean-room spec 01): buses, device records, drivers,
//! binding, and the resources a binding hands its driver.
//!
//! Everything here is portable and tested on the host against a fake HAL.
//! The kernel crate supplies a [`crate::hal::DevIo`] for the real register
//! accesses and barriers.
//!
//! The safety argument rests on one rule (DM-12): every resource handle
//! carries the liveness of the binding that created it and checks it at
//! each use, so a handle that outlives its binding, wherever it was copied,
//! fails with [`DevError::Gone`] instead of touching hardware or memory
//! that has been given back.

pub mod arm;
mod life;
pub mod model;
pub mod platform;
pub mod regs;
mod res;

pub use life::Quiesce;
pub use model::{BindCx, Bound, DevId, DeviceModel, Driver, Env, Record, Released, State, UnbindCx};
pub use res::{DmaBuf, IrqHandle, RegWindow};

use alloc::string::String;
use alloc::vec::Vec;

use crate::hal::IrqSpec;
use crate::irq::IrqError;

/// Why a driver-model operation failed. Errors are values, never panics.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DevError {
    /// no registered driver matches the device
    NoDriver,
    /// the driver's bind operation failed for this reason
    BindFailed(&'static str),
    /// an access or request lies outside the resource
    OutOfRange,
    /// an access is not naturally aligned
    Misaligned,
    /// the resource (or an overlapping one) is granted to another binding
    AlreadyGranted,
    /// the binding the handle came from has ended or is ending
    Gone,
    /// no memory (frames or heap) for the request
    NoMemory,
    /// more than one contiguous frame was asked for
    TooLarge,
    /// the HAL refused a register access outside declared device memory
    Refused,
    /// a wait ran past its time limit
    Timeout,
    /// the device reported an error or behaved outside its specification
    Io,
    /// the device or driver does not support the operation
    Unsupported,
    /// a queue has no room for the request
    QueueFull,
    /// the operation is not valid in the record's current state
    BadState,
    /// the interrupt could not be resolved, configured or registered
    Irq(IrqError),
}

/// Result of a driver-model operation.
pub type DevResult<T> = Result<T, DevError>;

/// The kinds of bus.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bus {
    /// devices described by the device tree or a fixed platform table
    Platform,
    /// devices found through a virtio transport
    Virtio,
}

/// A device identity a driver declares it supports (DM-8).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Id {
    /// a device-tree compatibility string, compared exactly
    Compatible(&'static str),
    /// a virtio device type number
    Virtio(u32),
}

/// What a bus knows about a device for matching.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Identity {
    /// compatibility strings, most specific first
    Compatible(Vec<String>),
    /// a virtio device type
    Virtio(u32),
}

impl Identity {
    /// How well `id` matches: `Some(0)` for the most specific identity,
    /// larger for less specific ones, `None` for no match.
    pub fn rank(&self, id: &Id) -> Option<usize> {
        match (self, id) {
            (Identity::Compatible(list), Id::Compatible(c)) => list.iter().position(|s| s == c),
            (Identity::Virtio(t), Id::Virtio(u)) => (t == u).then_some(0),
            _ => None,
        }
    }
    /// The bus this identity belongs to.
    pub fn bus(&self) -> Bus {
        match self {
            Identity::Compatible(_) => Bus::Platform,
            Identity::Virtio(_) => Bus::Virtio,
        }
    }
}

/// A resource described in a device record.
#[derive(Clone, Debug)]
pub enum Resource {
    /// a physical range of device registers: `(base, length)`
    Window(u64, u64),
    /// an interrupt, as firmware describes it; the machine's irq domain
    /// turns it into a controller line when a driver requests it
    Irq(IrqSpec),
    /// access to a register window owned by the parent device's binding
    /// (for example the transport a virtio device sits on)
    Delegated(RegWindow),
}

impl PartialEq for Resource {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Resource::Window(a, b), Resource::Window(c, d)) => (a, b) == (c, d),
            (Resource::Irq(a), Resource::Irq(b)) => a == b,
            (Resource::Delegated(a), Resource::Delegated(b)) => (a.base(), a.len()) == (b.base(), b.len()),
            _ => false,
        }
    }
}
