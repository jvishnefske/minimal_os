// SPDX-License-Identifier: MIT
//! Resource handles: register windows, DMA memory and interrupts.
//!
//! Every method checks the binding's liveness first (DM-12), then the
//! bounds, and only then reaches the HAL. The `*_quiesce` variants are for
//! a driver's unbind operation, which holds a [`Quiesce`] token.

use alloc::sync::Arc;

use super::life::{Life, Quiesce};
use super::{DevError, DevResult};
use crate::hal::{Barrier, DevIo, Width};
use crate::irq::{IrqId, Line};
use crate::mm::PAGE;

/// A window of device registers (DM-16). Copies share the binding's
/// liveness, so a copy kept anywhere stops working when the binding ends.
#[derive(Clone, Debug)]
pub struct RegWindow {
    base: u64,
    len: u64,
    life: Arc<Life>,
}

impl RegWindow {
    pub(crate) fn new(base: u64, len: u64, life: Arc<Life>) -> Self {
        RegWindow { base, len, life }
    }

    /// The same window, used by another binding that sits on this one.
    pub(crate) fn relife(&self, life: Arc<Life>) -> Self {
        RegWindow { base: self.base, len: self.len, life }
    }

    /// Physical address of the window.
    pub fn base(&self) -> u64 {
        self.base
    }

    /// Length of the window in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the window is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether the binding this handle came from is still live.
    pub fn is_live(&self) -> bool {
        self.life.live()
    }

    fn addr(&self, q: Option<&Quiesce>, off: u64, w: Width) -> DevResult<u64> {
        self.life.check(q)?;
        if !off.is_multiple_of(w.bytes()) {
            return Err(DevError::Misaligned);
        }
        match off.checked_add(w.bytes()) {
            Some(end) if end <= self.len => Ok(self.base + off),
            _ => Err(DevError::OutOfRange),
        }
    }

    pub(super) fn do_read<H: DevIo>(&self, io: &mut H, q: Option<&Quiesce>, off: u64, w: Width) -> DevResult<u64> {
        let pa = self.addr(q, off, w)?;
        io.mmio_read(pa, w).ok_or(DevError::Refused)
    }

    pub(super) fn do_write<H: DevIo>(&self, io: &mut H, q: Option<&Quiesce>, off: u64, w: Width, v: u64) -> DevResult<()> {
        let pa = self.addr(q, off, w)?;
        if v > w.max() {
            return Err(DevError::OutOfRange);
        }
        if io.mmio_write(pa, w, v) { Ok(()) } else { Err(DevError::Refused) }
    }

    /// Read the register of width `w` at offset `off`.
    pub fn read<H: DevIo>(&self, io: &mut H, off: u64, w: Width) -> DevResult<u64> {
        self.do_read(io, None, off, w)
    }

    /// Write the register of width `w` at offset `off`. A value wider than
    /// the access is refused, not truncated.
    pub fn write<H: DevIo>(&self, io: &mut H, off: u64, w: Width, v: u64) -> DevResult<()> {
        self.do_write(io, None, off, w, v)
    }

    /// [`RegWindow::read`] from the binding's unbind operation.
    pub fn read_quiesce<H: DevIo>(&self, io: &mut H, q: &Quiesce, off: u64, w: Width) -> DevResult<u64> {
        self.do_read(io, Some(q), off, w)
    }

    /// [`RegWindow::write`] from the binding's unbind operation.
    pub fn write_quiesce<H: DevIo>(&self, io: &mut H, q: &Quiesce, off: u64, w: Width, v: u64) -> DevResult<()> {
        self.do_write(io, Some(q), off, w, v)
    }

    /// Issue a barrier (DM-19), if the binding is live (or quiescing with
    /// `q`): drivers order DMA writes before the register write that tells
    /// the device to look, and the device's "done" before reading its data.
    pub fn barrier<H: DevIo>(&self, io: &mut H, q: Option<&Quiesce>, kind: Barrier) -> DevResult<()> {
        self.life.check(q)?;
        io.barrier(kind);
        Ok(())
    }
}

/// Memory shared with a device for DMA (DM-17): one zeroed frame from the
/// frame allocator, of which the first `len` bytes are in use. Not `Clone`:
/// ownership says who may touch the buffer (a queue holds it while the
/// device does, spec 02 VM-16). The frame goes back to the allocator when
/// the binding is released, never when the handle is dropped.
#[derive(Debug)]
pub struct DmaBuf {
    pa: u64,
    len: usize,
    life: Arc<Life>,
}

impl DmaBuf {
    pub(crate) fn new(pa: u64, len: usize, life: Arc<Life>) -> Self {
        DmaBuf { pa, len, life }
    }

    /// The physical address to give to the device.
    pub fn phys(&self) -> u64 {
        self.pa
    }

    /// The bytes in use.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no bytes are in use.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Change the bytes in use, within the frame.
    pub fn set_len(&mut self, len: usize) -> DevResult<()> {
        if len as u64 > PAGE {
            return Err(DevError::OutOfRange);
        }
        self.len = len;
        Ok(())
    }

    /// Whether the binding this buffer came from is still live.
    pub fn is_live(&self) -> bool {
        self.life.live()
    }

    fn range(&self, q: Option<&Quiesce>, off: usize, n: usize) -> DevResult<u64> {
        self.life.check(q)?;
        match off.checked_add(n) {
            Some(end) if end <= self.len => Ok(self.pa + off as u64),
            _ => Err(DevError::OutOfRange),
        }
    }

    /// Copy bytes out of the buffer at `off`.
    pub fn read<H: DevIo>(&self, io: &H, off: usize, out: &mut [u8]) -> DevResult<()> {
        let pa = self.range(None, off, out.len())?;
        io.read(pa, out);
        Ok(())
    }

    /// Copy bytes into the buffer at `off`.
    pub fn write<H: DevIo>(&mut self, io: &mut H, off: usize, data: &[u8]) -> DevResult<()> {
        let pa = self.range(None, off, data.len())?;
        io.write(pa, data);
        Ok(())
    }

    /// [`DmaBuf::read`] from the binding's unbind operation.
    pub fn read_quiesce<H: DevIo>(&self, io: &H, q: &Quiesce, off: usize, out: &mut [u8]) -> DevResult<()> {
        let pa = self.range(Some(q), off, out.len())?;
        io.read(pa, out);
        Ok(())
    }

    /// Fill the bytes in use with zeros.
    pub fn zero<H: DevIo>(&mut self, io: &mut H) -> DevResult<()> {
        let pa = self.range(None, 0, self.len)?;
        io.write(pa, &alloc::vec![0u8; self.len]);
        Ok(())
    }
}

/// A device's interrupt, requested during bind (DM-18): the registration
/// in the kernel's dispatch table and the controller line behind it. The
/// model frees the registration and masks the line when the binding ends.
#[derive(Clone, Debug)]
pub struct IrqHandle {
    id: IrqId,
    line: Line,
    life: Arc<Life>,
}

impl IrqHandle {
    pub(crate) fn new(id: IrqId, line: Line, life: Arc<Life>) -> Self {
        IrqHandle { id, line, life }
    }

    /// The registration in the dispatch table.
    pub fn id(&self) -> IrqId {
        self.id
    }

    /// The controller line and its trigger mode.
    pub fn line(&self) -> Line {
        self.line
    }

    /// Unmask or mask the line at the interrupt controller. On an
    /// edge-triggered line, unmask before the device is allowed to
    /// interrupt: an edge that arrives while the line is masked may be
    /// lost.
    pub fn set_enabled<H: DevIo>(&self, io: &mut H, on: bool) -> DevResult<()> {
        self.life.check(None)?;
        io.irq_set_enabled(self.line.number, on);
        Ok(())
    }
}
