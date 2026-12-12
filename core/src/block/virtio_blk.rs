// SPDX-License-Identifier: MIT
//! The virtio block driver (BL-17 to BL-21) on the virtio-mmio transport
//! (spec 02).
//!
//! Completion is by interrupt only. The device's interrupt handler
//! (installed by [`Transport::interrupt`]) acknowledges the interrupt
//! status and leaves a [`Notice`]; [`VirtioBlk`]'s `reap` reads the used
//! ring when there is a notice and reports nothing when there is none, so a
//! request cannot complete unless the interrupt was delivered.
//!
//! Wire format from the "Block Device" chapter of VIRTIO 1.2: device type
//! 2; feature bits read-only (5), block size (6) and flush (9); the
//! configuration space starts with the capacity in 512-byte sectors (64
//! bits) and holds the block size (32 bits) at byte 20; a request is a
//! 16-byte device-readable header (type, a reserved word, sector), the
//! data, and a one-byte device-writable status. Types: read 0, write 1,
//! flush 4. Status values: OK 0, I/O error 1, unsupported 2.

use alloc::boxed::Box;
use alloc::format;
use alloc::vec::Vec;

use super::{Backend, BlockDev, BlockId, Buffer, Completion, Geometry, HasBlock, Op, Refusal, Request, SECTOR, Status, valid_block_size};
use crate::dev::{BindCx, Bound, DevError, DevResult, DmaBuf, Driver, Id, IrqHandle, Quiesce, Resource, UnbindCx};
use crate::hal::{DevIo, Width};
use crate::mm::PAGE;
use crate::virtio::mmio::Notice;
use crate::virtio::queue::{Chain, Done};
use crate::virtio::{SplitQueue, Transport, bit, device_type};

/// Feature: the device is read-only.
pub const F_RO: u32 = 5;
/// Feature: the configuration space reports a block size.
pub const F_BLK_SIZE: u32 = 6;
/// Feature: the device has a flush command (a volatile write cache).
pub const F_FLUSH: u32 = 9;

/// Configuration offset of the capacity.
pub const CFG_CAPACITY: u64 = 0;
/// Configuration offset of the block size.
pub const CFG_BLK_SIZE: u64 = 20;

/// Request type: read.
pub const T_IN: u32 = 0;
/// Request type: write.
pub const T_OUT: u32 = 1;
/// Request type: flush.
pub const T_FLUSH: u32 = 4;

/// Status byte: success.
pub const S_OK: u8 = 0;
/// Status byte: I/O error.
pub const S_IOERR: u8 = 1;
/// Status byte: unsupported request.
pub const S_UNSUPP: u8 = 2;

/// The header's size.
pub const HEADER: usize = 16;
/// Bytes of the slot frame per request: header, status byte, padding.
pub const SLOT: usize = 32;
/// Bounce and caller buffers set aside at bind (one frame each).
pub const POOL: usize = 8;
/// What the status byte holds until the device writes it.
const UNWRITTEN: u8 = 0xff;

/// Map the device's status byte (BL-19).
pub fn map_status(b: u8) -> Status {
    match b {
        S_OK => Status::Ok,
        S_UNSUPP => Status::Unsupported,
        _ => Status::Io,
    }
}

/// The header of a request, as the device reads it.
pub fn header(op: Op, sector: u64) -> [u8; HEADER] {
    let kind = match op {
        Op::Read => T_IN,
        Op::Write => T_OUT,
        Op::Flush => T_FLUSH,
    };
    let mut h = [0u8; HEADER];
    h[0..4].copy_from_slice(&kind.to_le_bytes());
    h[8..16].copy_from_slice(&if op == Op::Flush { 0 } else { sector }.to_le_bytes());
    h
}

/// The in-flight limit for a queue of `size` descriptors (BL-21): every
/// request takes at least three, and each needs a slot.
pub fn in_flight_limit(size: u16) -> usize {
    (usize::from(size) / 3).min(PAGE as usize / SLOT)
}

#[derive(Debug)]
struct Pending {
    slot: usize,
    req: Request,
}

/// One virtio block device: the block layer's backend.
pub struct VirtioBlk {
    transport: Transport,
    /// what the interrupt handler has seen since the used ring was read
    notice: Notice,
    queue: SplitQueue<Pending>,
    slots: DmaBuf,
    free_slots: Vec<usize>,
    pool: Vec<DmaBuf>,
    geometry: Geometry,
    max_in_flight: usize,
    broken: bool,
}

impl VirtioBlk {
    fn finish<H: DevIo>(&mut self, io: &mut H, d: Done<Pending>) -> Completion {
        let Pending { slot, req } = d.payload;
        self.free_slots.push(slot);
        // the status byte follows the data the device writes
        let data = if req.op == Op::Read { super::seg_bytes(&req) } else { 0 };
        let mut b = [UNWRITTEN];
        let status = if u64::from(d.written) < data + 1 {
            Status::Io
        } else {
            match self.slots.read(io, slot * SLOT + HEADER, &mut b) {
                Ok(()) => map_status(b[0]),
                Err(e) => Status::from(e),
            }
        };
        Completion { token: d.token, status, segs: req.segs }
    }

    /// Reset the device and fail everything it held (VM-7, VM-17). If the
    /// reset does not complete the buffers stay held: the device may still
    /// use them. They come back at unbind.
    fn fail_all<H: DevIo>(&mut self, io: &mut H, q: Option<&Quiesce>, status: Status) -> Vec<Completion> {
        self.broken = true;
        if let Err(e) = self.transport.stop(io, q)
            && q.is_none()
        {
            io.log(format_args!("virtio-blk: reset failed ({e:?}); keeping in-flight buffers"));
            return Vec::new();
        }
        let mut out = Vec::new();
        for (token, Pending { slot, req }) in self.queue.drain_after_reset() {
            self.free_slots.push(slot);
            out.push(Completion { token, status, segs: req.segs });
        }
        out
    }
}

impl<H: DevIo> Backend<H> for VirtioBlk {
    fn geometry(&self) -> Geometry {
        self.geometry
    }

    fn max_in_flight(&self) -> usize {
        self.max_in_flight
    }

    fn needs_dma(&self) -> bool {
        true
    }

    fn start(&mut self, io: &mut H, req: Request) -> Result<(), (Refusal, Request)> {
        if self.broken {
            return Err((Refusal::Fail(Status::Io), req));
        }
        let mut chain = Vec::with_capacity(req.segs.len() + 2);
        let Some(&slot) = self.free_slots.last() else { return Err((Refusal::Busy, req)) };
        let base = slot * SLOT;
        chain.push(Chain { addr: self.slots.phys() + base as u64, len: HEADER as u32, writable: false });
        for s in &req.segs {
            match s {
                Buffer::Dma(d) => chain.push(Chain { addr: d.phys(), len: d.len() as u32, writable: req.op == Op::Read }),
                Buffer::Heap(_) => return Err((Refusal::Fail(Status::Unsupported), req)),
            }
        }
        chain.push(Chain { addr: self.slots.phys() + (base + HEADER) as u64, len: 1, writable: true });
        let prepared = self.slots.write(io, base, &header(req.op, req.sector)).and_then(|()| self.slots.write(io, base + HEADER, &[UNWRITTEN]));
        if let Err(e) = prepared {
            return Err((Refusal::Fail(Status::from(e)), req));
        }
        let token = req.token;
        match self.queue.submit(io, &chain, token, Pending { slot, req }) {
            Ok(_) => {
                self.free_slots.pop();
                Ok(())
            }
            Err((e, p)) => Err((
                match e {
                    DevError::QueueFull => Refusal::Busy,
                    DevError::TooLarge => Refusal::Fail(Status::Invalid),
                    e => {
                        self.broken |= self.queue.is_broken();
                        Refusal::Fail(Status::from(e))
                    }
                },
                p.req,
            )),
        }
    }

    fn reap(&mut self, io: &mut H) -> Vec<Completion> {
        // no interrupt, no news: the used ring is read only on the
        // device's say-so (VM-17)
        if self.broken || self.notice.take() == 0 {
            return Vec::new();
        }
        let done = self.queue.reap(io).unwrap_or_default();
        let mut out: Vec<Completion> = done.into_iter().map(|d| self.finish(io, d)).collect();
        if self.queue.is_broken() {
            out.extend(self.fail_all(io, None, Status::Io));
        }
        out
    }

    fn abort(&mut self, io: &mut H) -> Vec<Completion> {
        self.fail_all(io, None, Status::Io)
    }

    fn shutdown(&mut self, io: &mut H, q: Option<&Quiesce>) -> Vec<Completion> {
        self.fail_all(io, q, Status::Gone)
    }

    fn alloc_buffer(&mut self) -> Option<DmaBuf> {
        self.pool.pop()
    }

    fn free_buffer(&mut self, mut buf: DmaBuf) {
        if buf.set_len(PAGE as usize).is_ok() {
            self.pool.push(buf);
        }
    }
}

/// The virtio-bus driver for block devices.
pub struct VirtioBlkDriver;

struct BlkBound {
    id: BlockId,
}

/// What bind sets up after feature negotiation.
struct Parts {
    irq: IrqHandle,
    notice: Notice,
    queue: SplitQueue<Pending>,
    slots: DmaBuf,
    pool: Vec<DmaBuf>,
    geometry: Geometry,
    max_in_flight: usize,
}

fn setup<H: DevIo + 'static, S>(t: &mut Transport, cx: &mut BindCx<'_, H, S>) -> DevResult<Parts> {
    // nothing polls the device: without its interrupt it cannot be driven
    let res = cx.record().resources.iter().position(|r| matches!(r, Resource::Irq(_))).ok_or(DevError::BindFailed("no interrupt"))?;
    let name = format!("virtio{}", cx.record().bus_index);
    let (irq, notice) = t.interrupt(cx, res, &name)?;
    let has_bs = t.has(F_BLK_SIZE);
    let (sectors, bs) = t.config_consistent(cx.io(), |io, c| {
        let cap = c.field(io, CFG_CAPACITY, Width::W64)?;
        let bs = if has_bs { c.field(io, CFG_BLK_SIZE, Width::W32)? } else { SECTOR };
        Ok((cap, bs))
    })?;
    let mut block_size = u32::try_from(bs).unwrap_or(0);
    if block_size > super::MAX_BLOCK && block_size.is_power_of_two() {
        cx.io().log(format_args!("virtio-blk: block size {block_size} is not supported"));
        return Err(DevError::Unsupported);
    }
    if !valid_block_size(block_size) {
        cx.io().log(format_args!("virtio-blk: invalid block size {bs}; using 512"));
        block_size = SECTOR as u32;
    }
    // whole blocks only
    let sectors = sectors - sectors % (u64::from(block_size) / SECTOR);
    let geometry = Geometry::new(sectors, block_size, t.has(F_RO), t.has(F_FLUSH)).ok_or(DevError::Unsupported)?;
    let queue = t.queue::<H, S, Pending>(cx, 0)?;
    let slots = cx.dma(PAGE as usize)?;
    let mut pool = Vec::with_capacity(POOL);
    for _ in 0..POOL {
        pool.push(cx.dma(PAGE as usize)?);
    }
    let max_in_flight = in_flight_limit(queue.size());
    if max_in_flight == 0 {
        return Err(DevError::Unsupported);
    }
    // the line before the device: once the driver is ready the device may
    // interrupt, and an edge on a masked line could be lost
    irq.set_enabled(cx.io(), true)?;
    Ok(Parts { irq, notice, queue, slots, pool, geometry, max_in_flight })
}

impl<H: DevIo + 'static, S: HasBlock<H>> Driver<H, S> for VirtioBlkDriver {
    fn name(&self) -> &'static str {
        "virtio-blk"
    }

    fn ids(&self) -> &'static [Id] {
        &[Id::Virtio(device_type::BLOCK)]
    }

    fn bind(&self, cx: &mut BindCx<'_, H, S>) -> DevResult<Box<dyn Bound<H, S>>> {
        let win = cx.delegated(0)?;
        let mut t = Transport::init(win, cx.io(), bit(F_RO) | bit(F_BLK_SIZE) | bit(F_FLUSH))?;
        let p = match setup(&mut t, cx) {
            Ok(p) => p,
            Err(e) => {
                t.fail(cx.io());
                return Err(e);
            }
        };
        if let Err(e) = t.ready(cx.io()) {
            t.fail(cx.io());
            return Err(e);
        }
        let (g, line) = (p.geometry, p.irq.line());
        let blk = VirtioBlk {
            transport: t,
            notice: p.notice,
            queue: p.queue,
            slots: p.slots,
            free_slots: (0..p.max_in_flight).rev().collect(),
            pool: p.pool,
            geometry: g,
            max_in_flight: p.max_in_flight,
            broken: false,
        };
        let (io, subsys) = cx.io_subsys();
        let id = subsys.block().register(BlockDev::new(Box::new(blk)));
        let name = subsys.block().name(id).unwrap_or_default();
        io.log(format_args!(
            "virtio-blk: {name}: {} sectors, block size {}{}{}, irq {} ({})",
            g.sectors,
            g.block_size,
            if g.read_only { ", read-only" } else { "" },
            if g.volatile_cache { ", write cache" } else { "" },
            line.number,
            line.trigger.name()
        ));
        Ok(Box::new(BlkBound { id }))
    }
}

impl<H: DevIo, S: HasBlock<H>> Bound<H, S> for BlkBound {
    fn unbind(&mut self, cx: &mut UnbindCx<'_, H, S>) -> DevResult<()> {
        // unregister first (BL-13): the device is reset and what was in
        // flight completes with "device gone" before resources go back
        let (io, subsys, q) = cx.parts();
        subsys.block().unregister(io, self.id, Some(q));
        Ok(())
    }
}
