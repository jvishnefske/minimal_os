// SPDX-License-Identifier: MIT
//! Typed device registers (clean-room spec 04, part C).
//!
//! [`registers!`](crate::registers) describes a device's registers once: one
//! zero-sized type per register, carrying its offset, its value type (and
//! so its width) and whether it can be read, written or both. The typed
//! accessors on [`RegWindow`] then refuse, at compile time, to read a
//! write-only register or write a read-only one (RG-2). All accesses go
//! through the window's bounds and liveness checks, so this stays safe
//! code (RG-6).

use super::life::Quiesce;
use super::{DevError, DevResult, RegWindow};
use crate::hal::{DevIo, Width};

/// A register's value type: a plain integer or a bit-field type.
pub trait RegValue: Copy {
    /// The access width.
    const WIDTH: Width;
    /// From the raw register bits.
    fn from_raw(raw: u64) -> Self;
    /// To the raw register bits.
    fn to_raw(self) -> u64;
}

macro_rules! int_value {
    ($($t:ty => $w:ident),*) => {$(
        impl RegValue for $t {
            const WIDTH: Width = Width::$w;
            fn from_raw(raw: u64) -> Self {
                raw as $t
            }
            fn to_raw(self) -> u64 {
                self as u64
            }
        }
    )*};
}
int_value!(u8 => W8, u16 => W16, u32 => W32, u64 => W64);

/// Make a [`bitfield!`](crate::bitfield) type usable as a register value.
#[macro_export]
macro_rules! reg_value {
    ($t:ty, $raw:ty) => {
        impl $crate::dev::regs::RegValue for $t {
            const WIDTH: $crate::hal::Width = <$raw as $crate::dev::regs::RegValue>::WIDTH;
            fn from_raw(raw: u64) -> Self {
                Self(raw as $raw)
            }
            fn to_raw(self) -> u64 {
                self.0 as u64
            }
        }
    };
}

/// A register: where it is and what it holds.
pub trait Register {
    /// Offset in the register window (of element 0, for an array).
    const OFFSET: u64;
    /// The value type.
    type Value: RegValue;
}

/// A register that can be read.
pub trait Readable: Register {}
/// A register that can be written.
pub trait Writable: Register {}

/// An array of identical registers at `OFFSET + STRIDE * index` (RG-5).
pub trait RegArray: Register {
    /// Number of elements.
    const COUNT: usize;
    /// Distance between elements in bytes.
    const STRIDE: u64;
}

/// Describe registers. Each line is
/// `NAME: ACCESS VALUE = OFFSET;` or, for an array,
/// `NAME: ACCESS VALUE = OFFSET [COUNT, STRIDE];` with ACCESS one of `R`,
/// `W`, `RW` and VALUE an integer type or a type given to
/// [`reg_value!`](crate::reg_value).
#[macro_export]
macro_rules! registers {
    ($($(#[$m:meta])* $vis:vis $name:ident : $acc:ident $val:ty = $off:literal $([$count:literal, $stride:literal])?;)*) => {$(
        $(#[$m])*
        #[derive(Clone, Copy, Debug)]
        $vis struct $name;
        impl $crate::dev::regs::Register for $name {
            const OFFSET: u64 = $off;
            type Value = $val;
        }
        $crate::registers!(@acc $acc $name);
        $(impl $crate::dev::regs::RegArray for $name {
            const COUNT: usize = $count;
            const STRIDE: u64 = $stride;
        })?
    )*};
    (@acc R $name:ident) => {
        impl $crate::dev::regs::Readable for $name {}
    };
    (@acc W $name:ident) => {
        impl $crate::dev::regs::Writable for $name {}
    };
    (@acc RW $name:ident) => {
        impl $crate::dev::regs::Readable for $name {}
        impl $crate::dev::regs::Writable for $name {}
    };
}

fn element<R: RegArray>(index: usize) -> DevResult<u64> {
    if index >= R::COUNT {
        return Err(DevError::OutOfRange);
    }
    R::STRIDE.checked_mul(index as u64).and_then(|o| o.checked_add(R::OFFSET)).ok_or(DevError::OutOfRange)
}

impl RegWindow {
    fn get_inner<R: Readable, H: DevIo>(&self, io: &mut H, q: Option<&Quiesce>, off: u64) -> DevResult<R::Value> {
        self.do_read(io, q, off, R::Value::WIDTH).map(R::Value::from_raw)
    }

    fn set_inner<R: Writable, H: DevIo>(&self, io: &mut H, q: Option<&Quiesce>, off: u64, v: R::Value) -> DevResult<()> {
        self.do_write(io, q, off, R::Value::WIDTH, v.to_raw())
    }

    fn poll_inner<R: Readable, H: DevIo>(
        &self,
        io: &mut H,
        q: Option<&Quiesce>,
        timeout_ns: u64,
        mut done: impl FnMut(R::Value) -> bool,
    ) -> DevResult<R::Value> {
        let start = io.clock_ns();
        loop {
            let v = self.get_inner::<R, H>(io, q, R::OFFSET)?;
            if done(v) {
                return Ok(v);
            }
            if io.clock_ns().saturating_sub(start) >= timeout_ns {
                return Err(DevError::Timeout);
            }
        }
    }

    /// Read a register.
    pub fn get<R: Readable, H: DevIo>(&self, io: &mut H) -> DevResult<R::Value> {
        self.get_inner::<R, H>(io, None, R::OFFSET)
    }

    /// Write a register.
    pub fn set<R: Writable, H: DevIo>(&self, io: &mut H, v: R::Value) -> DevResult<()> {
        self.set_inner::<R, H>(io, None, R::OFFSET, v)
    }

    /// Read a register, change its fields and write it back: one read and
    /// one write with nothing in between (RG-3). Returns the value written.
    pub fn modify<R: Readable + Writable, H: DevIo>(&self, io: &mut H, f: impl FnOnce(R::Value) -> R::Value) -> DevResult<R::Value> {
        let v = f(self.get_inner::<R, H>(io, None, R::OFFSET)?);
        self.set_inner::<R, H>(io, None, R::OFFSET, v)?;
        Ok(v)
    }

    /// Read a register until `done` holds or `timeout_ns` of the HAL clock
    /// pass (RG-4). Returns the value that satisfied `done`, or `Timeout`.
    pub fn poll<R: Readable, H: DevIo>(&self, io: &mut H, timeout_ns: u64, done: impl FnMut(R::Value) -> bool) -> DevResult<R::Value> {
        self.poll_inner::<R, H>(io, None, timeout_ns, done)
    }

    /// Read element `index` of a register array.
    pub fn get_at<R: Readable + RegArray, H: DevIo>(&self, io: &mut H, index: usize) -> DevResult<R::Value> {
        self.get_inner::<R, H>(io, None, element::<R>(index)?)
    }

    /// Write element `index` of a register array.
    pub fn set_at<R: Writable + RegArray, H: DevIo>(&self, io: &mut H, index: usize, v: R::Value) -> DevResult<()> {
        self.set_inner::<R, H>(io, None, element::<R>(index)?, v)
    }

    /// [`RegWindow::get`] from the binding's unbind operation.
    pub fn get_quiesce<R: Readable, H: DevIo>(&self, io: &mut H, q: &Quiesce) -> DevResult<R::Value> {
        self.get_inner::<R, H>(io, Some(q), R::OFFSET)
    }

    /// [`RegWindow::set`] from the binding's unbind operation.
    pub fn set_quiesce<R: Writable, H: DevIo>(&self, io: &mut H, q: &Quiesce, v: R::Value) -> DevResult<()> {
        self.set_inner::<R, H>(io, Some(q), R::OFFSET, v)
    }

    /// [`RegWindow::poll`] from the binding's unbind operation.
    pub fn poll_quiesce<R: Readable, H: DevIo>(&self, io: &mut H, q: &Quiesce, timeout_ns: u64, done: impl FnMut(R::Value) -> bool) -> DevResult<R::Value> {
        self.poll_inner::<R, H>(io, Some(q), timeout_ns, done)
    }
}
