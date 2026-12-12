// SPDX-License-Identifier: MIT
//! The virtio-mmio register block, the transport operations a device-type
//! driver uses (identification, initialisation, features, configuration
//! space, queue setup, reset), and the platform driver that binds each
//! virtio-mmio slot (VM-1, VM-3, VM-4).
//!
//! Offsets are those of the "MMIO Device Register Layout" table of VIRTIO
//! 1.2; every register is 32 bits wide and little-endian.

use alloc::boxed::Box;
use alloc::format;
use alloc::sync::Arc;
use alloc::vec;
use core::sync::atomic::{AtomicU32, Ordering};

use super::queue::SplitQueue;
use super::{bit, feature, status};
use crate::dev::regs::Writable;
use crate::dev::{BindCx, Bound, DevError, DevResult, Driver, Id, Identity, IrqHandle, Quiesce, RegWindow, Resource, UnbindCx};
use crate::hal::{DevIo, Width};
use crate::irq::IrqReturn;
use crate::mm::PAGE;

crate::registers! {
    /// reads as the little-endian bytes "virt"
    pub MagicValue: R u32 = 0x000;
    /// transport version: 2 for the modern interface, 1 for legacy
    pub Version: R u32 = 0x004;
    /// device type; 0 for an empty slot
    pub DeviceId: R u32 = 0x008;
    /// subsystem vendor
    pub VendorId: R u32 = 0x00c;
    /// 32 bits of the offered features, chosen by `DeviceFeaturesSel`
    pub DeviceFeatures: R u32 = 0x010;
    /// selects which 32 offered feature bits `DeviceFeatures` shows
    pub DeviceFeaturesSel: W u32 = 0x014;
    /// 32 bits of the accepted features, chosen by `DriverFeaturesSel`
    pub DriverFeatures: W u32 = 0x020;
    /// selects which 32 accepted feature bits `DriverFeatures` takes
    pub DriverFeaturesSel: W u32 = 0x024;
    /// selects the queue the queue registers below refer to
    pub QueueSel: W u32 = 0x030;
    /// largest size the selected queue supports; 0 if it does not exist
    pub QueueNumMax: R u32 = 0x034;
    /// size the driver chose for the selected queue
    pub QueueNum: W u32 = 0x038;
    /// whether the selected queue is in use
    pub QueueReady: RW u32 = 0x044;
    /// written with a queue index when new buffers are available
    pub QueueNotify: W u32 = 0x050;
    /// why the device raised its interrupt
    pub InterruptStatus: R u32 = 0x060;
    /// acknowledges the interrupt causes written
    pub InterruptAck: W u32 = 0x064;
    /// device status bits
    pub Status: RW u32 = 0x070;
    /// descriptor table address, low 32 bits
    pub QueueDescLow: W u32 = 0x080;
    /// descriptor table address, high 32 bits
    pub QueueDescHigh: W u32 = 0x084;
    /// driver area address, low 32 bits
    pub QueueDriverLow: W u32 = 0x090;
    /// driver area address, high 32 bits
    pub QueueDriverHigh: W u32 = 0x094;
    /// device area address, low 32 bits
    pub QueueDeviceLow: W u32 = 0x0a0;
    /// device area address, high 32 bits
    pub QueueDeviceHigh: W u32 = 0x0a4;
    /// changes whenever the device changes its configuration space
    pub ConfigGeneration: R u32 = 0x0fc;
}

/// The value of [`MagicValue`].
pub const MAGIC: u32 = 0x7472_6976;
/// The modern transport version, the only one supported (VM-3).
pub const VERSION_MODERN: u32 = 2;
/// Where the device-specific configuration space starts.
pub const CONFIG: u64 = 0x100;
/// The register block's size as described by the platform.
pub const REGION: u64 = 0x200;

/// Interrupt cause: the device used a buffer of some queue.
pub const INT_USED_RING: u32 = 1;
/// Interrupt cause: the device changed its configuration (or its status:
/// this is how it reports that it needs a reset).
pub const INT_CONFIG: u32 = 2;

/// How long a reset may take to read back.
pub const RESET_TIMEOUT_NS: u64 = 100_000_000;
/// How often a configuration read is retried when the generation counter
/// keeps changing before it is reported as an I/O error.
pub const CONFIG_RETRIES: usize = 16;

/// Feature bits a device-type driver may ask for: the device-specific
/// ranges of the standard (0 to 23 and 50 and up). Transport features are
/// chosen by the transport alone (VM-6).
pub const DEVICE_FEATURES: u64 = 0x00ff_ffff | !((1u64 << 50) - 1);

/// The largest queue whose three areas each fit in one frame (VM-10): the
/// descriptor table takes 16 bytes per entry, the driver area 6 + 2n and
/// the device area 6 + 8n bytes, so the table is the limit.
pub const QUEUE_LIMIT: u32 = (PAGE / 16) as u32;

/// What [`identify`] found in a slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ident {
    /// transport version
    pub version: u32,
    /// device type (0 for an empty slot)
    pub device_type: u32,
    /// subsystem vendor
    pub vendor: u32,
}

fn wr<R: Writable<Value = u32>, H: DevIo>(w: &RegWindow, io: &mut H, q: Option<&Quiesce>, v: u32) -> DevResult<()> {
    match q {
        Some(q) => w.set_quiesce::<R, H>(io, q, v),
        None => w.set::<R, H>(io, v),
    }
}

/// Read the identification registers (VM-3). `BindFailed` if the magic
/// value is wrong.
pub fn identify<H: DevIo>(win: &RegWindow, io: &mut H) -> DevResult<Ident> {
    if win.get::<MagicValue, H>(io)? != MAGIC {
        return Err(DevError::BindFailed("not a virtio-mmio device"));
    }
    let version = win.get::<Version, H>(io)?;
    let device_type = win.get::<DeviceId, H>(io)?;
    let vendor = win.get::<VendorId, H>(io)?;
    Ok(Ident { version, device_type, vendor })
}

/// Write zero to the status register and wait until it reads back as zero
/// (VM-5, VM-19). After this the device no longer uses any queue memory.
pub fn reset<H: DevIo>(win: &RegWindow, io: &mut H, q: Option<&Quiesce>) -> DevResult<()> {
    wr::<Status, H>(win, io, q, 0)?;
    match q {
        Some(q) => win.poll_quiesce::<Status, H>(io, q, RESET_TIMEOUT_NS, |s| s == 0),
        None => win.poll::<Status, H>(io, RESET_TIMEOUT_NS, |s| s == 0),
    }?;
    Ok(())
}

/// Whether the device reports that it needs a reset (VM-7).
pub fn needs_reset<H: DevIo>(win: &RegWindow, io: &mut H) -> DevResult<bool> {
    Ok(win.get::<Status, H>(io)? & status::DEVICE_NEEDS_RESET != 0)
}

/// Read the interrupt causes and acknowledge them (VM-18). After this the
/// device has withdrawn its request, unless something new happened since
/// the read: that raises the line again.
pub fn ack_interrupt<H: DevIo>(win: &RegWindow, io: &mut H) -> DevResult<u32> {
    let causes = win.get::<InterruptStatus, H>(io)?;
    if causes != 0 {
        win.set::<InterruptAck, H>(io, causes)?;
    }
    Ok(causes)
}

/// What a device's interrupt handler has seen since the driver last asked
/// (VM-18): the union of the causes it acknowledged. The handler only
/// acknowledges and notes; the task that waits for the device reads the
/// used ring when it finds a notice here, and never otherwise.
#[derive(Clone, Debug, Default)]
pub struct Notice(Arc<AtomicU32>);

impl Notice {
    /// Take the causes seen since the last call; 0 when the device has not
    /// interrupted.
    pub fn take(&self) -> u32 {
        self.0.swap(0, Ordering::SeqCst)
    }

    fn add(&self, causes: u32) {
        self.0.fetch_or(causes, Ordering::SeqCst);
    }
}

/// One virtio device's transport, held by its device-type driver.
#[derive(Debug)]
pub struct Transport {
    win: RegWindow,
    status: u32,
    features: u64,
    queues_live: bool,
}

impl Transport {
    /// Steps 1 to 4 of the initialisation sequence: identify, reset,
    /// acknowledge, negotiate features. `wanted` are the device-type
    /// features the driver implements; the accepted set is those the device
    /// offers, plus the modern-device feature, and nothing else (VM-6). On
    /// failure after the reset the failure bit is set (VM-5).
    pub fn init<H: DevIo>(win: RegWindow, io: &mut H, wanted: u64) -> DevResult<Self> {
        let id = identify(&win, io)?;
        if id.version != VERSION_MODERN {
            return Err(DevError::Unsupported);
        }
        reset(&win, io, None)?;
        let mut t = Transport { win, status: 0, features: 0, queues_live: false };
        match t.negotiate(io, wanted) {
            Ok(()) => Ok(t),
            Err(e) => {
                t.fail(io);
                Err(e)
            }
        }
    }

    fn add_status<H: DevIo>(&mut self, io: &mut H, bits: u32) -> DevResult<()> {
        self.status |= bits;
        self.win.set::<Status, H>(io, self.status)
    }

    fn negotiate<H: DevIo>(&mut self, io: &mut H, wanted: u64) -> DevResult<()> {
        self.add_status(io, status::ACKNOWLEDGE)?;
        self.add_status(io, status::DRIVER)?;
        let mut offered = 0u64;
        for sel in 0..2u32 {
            self.win.set::<DeviceFeaturesSel, H>(io, sel)?;
            offered |= u64::from(self.win.get::<DeviceFeatures, H>(io)?) << (32 * sel);
        }
        if offered & bit(feature::VERSION_1) == 0 {
            io.log(format_args!("virtio: device does not offer the modern-device feature"));
            return Err(DevError::Unsupported);
        }
        let accept = offered & ((wanted & DEVICE_FEATURES) | bit(feature::VERSION_1));
        for sel in 0..2u32 {
            self.win.set::<DriverFeaturesSel, H>(io, sel)?;
            self.win.set::<DriverFeatures, H>(io, (accept >> (32 * sel)) as u32)?;
        }
        self.add_status(io, status::FEATURES_OK)?;
        if self.win.get::<Status, H>(io)? & status::FEATURES_OK == 0 {
            io.log(format_args!("virtio: device refused features {accept:#x}"));
            return Err(DevError::Refused);
        }
        self.features = accept;
        Ok(())
    }

    /// The accepted features.
    pub fn features(&self) -> u64 {
        self.features
    }

    /// Whether feature number `n` was accepted.
    pub fn has(&self, n: u32) -> bool {
        self.features & bit(n) != 0
    }

    /// The register window.
    pub fn window(&self) -> &RegWindow {
        &self.win
    }

    /// Read one configuration field at `off` (VM-8, VM-9). A 64-bit field is
    /// read as two 32-bit halves, low first, as the standard requires of
    /// MMIO configuration accesses; the generation counter is checked
    /// around the read.
    pub fn config<H: DevIo>(&self, io: &mut H, off: u64, w: Width) -> DevResult<u64> {
        self.config_consistent(io, |io, c| c.field(io, off, w))
    }

    /// Run `read` until the generation counter is the same before and after
    /// it (VM-8), at most [`CONFIG_RETRIES`] times. `read` gets a reader for
    /// fields of the configuration space.
    pub fn config_consistent<H: DevIo, T>(&self, io: &mut H, mut read: impl FnMut(&mut H, &ConfigReader<'_>) -> DevResult<T>) -> DevResult<T> {
        let reader = ConfigReader { win: &self.win };
        for _ in 0..CONFIG_RETRIES {
            let before = self.win.get::<ConfigGeneration, H>(io)?;
            let v = read(io, &reader)?;
            if self.win.get::<ConfigGeneration, H>(io)? == before {
                return Ok(v);
            }
        }
        io.log(format_args!("virtio: configuration kept changing"));
        Err(DevError::Io)
    }

    /// Set up queue `index` (VM-10, VM-11): choose its size, give it three
    /// zeroed frames from the binding's DMA memory, tell the device where
    /// they are and mark it ready.
    pub fn queue<H: DevIo, S, P>(&mut self, cx: &mut BindCx<'_, H, S>, index: u16) -> DevResult<SplitQueue<P>> {
        let win = &self.win;
        win.set::<QueueSel, H>(cx.io(), u32::from(index))?;
        if win.get::<QueueReady, H>(cx.io())? != 0 {
            return Err(DevError::BadState);
        }
        let max = win.get::<QueueNumMax, H>(cx.io())?;
        let size = queue_size(max).ok_or(DevError::Unsupported)?;
        let desc = cx.dma(16 * size as usize)?;
        let avail = cx.dma(6 + 2 * size as usize)?;
        let used = cx.dma(6 + 8 * size as usize)?;
        self.queues_live = true;
        let io = cx.io();
        win.set::<QueueNum, H>(io, u32::from(size))?;
        let halves = |pa: u64| (pa as u32, (pa >> 32) as u32);
        let (lo, hi) = halves(desc.phys());
        win.set::<QueueDescLow, H>(io, lo)?;
        win.set::<QueueDescHigh, H>(io, hi)?;
        let (lo, hi) = halves(avail.phys());
        win.set::<QueueDriverLow, H>(io, lo)?;
        win.set::<QueueDriverHigh, H>(io, hi)?;
        let (lo, hi) = halves(used.phys());
        win.set::<QueueDeviceLow, H>(io, lo)?;
        win.set::<QueueDeviceHigh, H>(io, hi)?;
        win.set::<QueueReady, H>(io, 1)?;
        Ok(SplitQueue::new(win.clone(), index, size, desc, avail, used))
    }

    /// Step 6: the driver is ready; requests may be made from now on.
    pub fn ready<H: DevIo>(&mut self, io: &mut H) -> DevResult<()> {
        self.add_status(io, status::DRIVER_OK)
    }

    /// Give up on the device during bind (VM-5): set the failure bit, and if
    /// any queue memory was handed to the device, reset it so the memory
    /// can be released.
    pub fn fail<H: DevIo>(&mut self, io: &mut H) {
        let _ = self.add_status(io, status::FAILED);
        if self.queues_live && reset(&self.win, io, None).is_ok() {
            self.queues_live = false;
        }
    }

    /// Reset the device from the unbind operation (VM-19) or after it
    /// broke, so it stops using queue memory.
    pub fn stop<H: DevIo>(&mut self, io: &mut H, q: Option<&Quiesce>) -> DevResult<()> {
        reset(&self.win, io, q)?;
        self.queues_live = false;
        self.status = 0;
        Ok(())
    }

    /// Request the device's interrupt, resource `res` of the record being
    /// bound, under `name` (VM-18). The handler reads the interrupt status
    /// and acknowledges it, which makes the device release its line before
    /// the controller's end-of-interrupt, records the causes in the
    /// [`Notice`] and wakes whoever waits; an interrupt that finds no cause
    /// is reported as not the device's. The line is still masked: enable it
    /// with the handle before the device is told the driver is ready.
    pub fn interrupt<H: DevIo + 'static, S>(&self, cx: &mut BindCx<'_, H, S>, res: usize, name: &str) -> DevResult<(IrqHandle, Notice)> {
        let notice = Notice::default();
        let (win, seen) = (self.win.clone(), notice.clone());
        let irq = cx.request_irq(
            res,
            name,
            Box::new(move |io: &mut H| match ack_interrupt(&win, io) {
                Ok(0) | Err(_) => IrqReturn::None,
                Ok(causes) => {
                    seen.add(causes);
                    IrqReturn::Wake
                }
            }),
        )?;
        Ok((irq, notice))
    }
}

/// The size to give a queue whose maximum is `max` (VM-10): the largest
/// power of two no larger than `max` or [`QUEUE_LIMIT`]; `None` when the
/// queue does not exist.
pub fn queue_size(max: u32) -> Option<u16> {
    let cap = max.min(QUEUE_LIMIT);
    if cap == 0 { None } else { u16::try_from(1u32 << (31 - cap.leading_zeros())).ok() }
}

/// Reads configuration fields inside [`Transport::config_consistent`].
pub struct ConfigReader<'a> {
    win: &'a RegWindow,
}

impl ConfigReader<'_> {
    /// One little-endian field at offset `off` of the configuration space.
    pub fn field<H: DevIo>(&self, io: &mut H, off: u64, w: Width) -> DevResult<u64> {
        let at = CONFIG.checked_add(off).ok_or(DevError::OutOfRange)?;
        Ok(match w {
            Width::W8 => self.win.read(io, at, w)?,
            Width::W16 => u64::from(u16::from_le(self.win.read(io, at, w)? as u16)),
            Width::W32 => u64::from(u32::from_le(self.win.read(io, at, w)? as u32)),
            Width::W64 => {
                let lo = u32::from_le(self.win.read(io, at, Width::W32)? as u32);
                let hi = u32::from_le(self.win.read(io, at + 4, Width::W32)? as u32);
                u64::from(lo) | (u64::from(hi) << 32)
            }
        })
    }
}

/// The platform driver for virtio-mmio slots. The compatibility string is
/// the one QEMU writes into the `virt` machine's device tree (VM-1).
pub struct MmioDriver;

/// The compatibility string of a virtio-mmio slot.
pub const COMPATIBLE: &str = "virtio,mmio";

struct MmioBound {
    win: RegWindow,
}

impl<H: DevIo, S> Driver<H, S> for MmioDriver {
    fn name(&self) -> &'static str {
        "virtio-mmio"
    }

    fn ids(&self) -> &'static [Id] {
        &[Id::Compatible(COMPATIBLE)]
    }

    fn bind(&self, cx: &mut BindCx<'_, H, S>) -> DevResult<Box<dyn Bound<H, S>>> {
        let rec = cx.record();
        let wi = rec.resources.iter().position(|r| matches!(r, Resource::Window(..))).ok_or(DevError::BindFailed("no register range"))?;
        let irq = rec.resources.iter().find(|r| matches!(r, Resource::Irq(_))).cloned();
        let name = format!("{}/virtio", rec.name);
        let win = cx.window(wi)?;
        let id = identify(&win, cx.io())?;
        // an empty slot is bound whatever its transport version says, so
        // that nobody else takes its registers: there is nothing to drive
        if id.device_type != super::device_type::NONE && id.version != VERSION_MODERN {
            let v = id.version;
            cx.io().log(format_args!("virtio-mmio: transport version {v} is not supported"));
            return Err(DevError::BindFailed("unsupported transport version"));
        }
        if id.device_type != super::device_type::NONE {
            let mut res = vec![Resource::Delegated(win.clone())];
            res.extend(irq);
            cx.add_child(name, Identity::Virtio(id.device_type), res);
        }
        Ok(Box::new(MmioBound { win }))
    }
}

impl<H: DevIo, S> Bound<H, S> for MmioBound {
    fn unbind(&mut self, cx: &mut UnbindCx<'_, H, S>) -> DevResult<()> {
        // the virtio device (if any) has already been unbound and reset;
        // resetting again is harmless and covers a slot nobody drove
        let (io, _, q) = cx.parts();
        reset(&self.win, io, Some(q))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_size_rule() {
        assert_eq!(queue_size(0), None);
        assert_eq!(queue_size(1), Some(1));
        assert_eq!(queue_size(3), Some(2));
        assert_eq!(queue_size(255), Some(128));
        assert_eq!(queue_size(256), Some(256));
        assert_eq!(queue_size(1024), Some(256));
        assert_eq!(queue_size(u32::MAX), Some(256));
    }

    #[test]
    fn device_feature_mask() {
        assert_ne!(DEVICE_FEATURES & bit(23), 0);
        assert_eq!(DEVICE_FEATURES & bit(feature::RING_INDIRECT_DESC), 0);
        assert_eq!(DEVICE_FEATURES & bit(feature::RING_EVENT_IDX), 0);
        assert_eq!(DEVICE_FEATURES & bit(feature::VERSION_1), 0);
        assert_eq!(DEVICE_FEATURES & bit(feature::RING_PACKED), 0);
        assert_ne!(DEVICE_FEATURES & bit(50), 0);
    }
}
