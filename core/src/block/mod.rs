// SPDX-License-Identifier: MIT
//! The block layer (clean-room spec 03): fixed-size block I/O with request
//! validation, bounded in-flight requests, completions that hand buffers
//! back by ownership, a synchronous helper, and a registry of devices.
//!
//! A device is a [`Backend`] (the null device, the RAM disk, the virtio
//! block driver) behind a [`BlockDev`] front end that validates requests
//! and enforces the in-flight limit, so backends only see well-formed
//! requests.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::dev::{DevError, DmaBuf, Quiesce};
use crate::hal::DevIo;
use crate::mm::PAGE;

pub mod null;
pub mod ram;
pub mod virtio_blk;

pub use null::NullDevice;
pub use ram::RamDisk;

/// The addressing unit, in bytes (BL-1).
pub const SECTOR: u64 = 512;
/// The largest logical block size supported in the first version (BL-2).
pub const MAX_BLOCK: u32 = 4096;
/// The registry's name prefix (BL-13).
pub const PREFIX: &str = "blk";

/// What a device reports about itself (BL-2).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Geometry {
    /// capacity in sectors
    pub sectors: u64,
    /// logical block size in bytes: a power of two from 512 to 4096
    pub block_size: u32,
    /// writes are refused
    pub read_only: bool,
    /// writes may not be durable until a flush
    pub volatile_cache: bool,
}

impl Geometry {
    /// A geometry, if the block size is valid.
    pub fn new(sectors: u64, block_size: u32, read_only: bool, volatile_cache: bool) -> Option<Self> {
        valid_block_size(block_size).then_some(Geometry { sectors, block_size, read_only, volatile_cache })
    }

    /// Sectors per logical block.
    pub fn block_sectors(&self) -> u64 {
        u64::from(self.block_size) / SECTOR
    }

    /// Capacity in bytes, if it fits in 64 bits.
    pub fn bytes(&self) -> Option<u64> {
        self.sectors.checked_mul(SECTOR)
    }
}

/// Whether `bs` is a supported logical block size (BL-2).
pub fn valid_block_size(bs: u32) -> bool {
    bs.is_power_of_two() && (SECTOR as u32..=MAX_BLOCK).contains(&bs)
}

/// The operation of a request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    /// device to buffers
    Read,
    /// buffers to device
    Write,
    /// make earlier completed writes durable (BL-8)
    Flush,
}

/// A data segment. Devices that DMA (virtio) take only frame-backed
/// buffers (BL-20); the in-memory devices take both.
#[derive(Debug)]
pub enum Buffer {
    /// ordinary kernel heap memory
    Heap(Vec<u8>),
    /// one frame of a device binding's DMA memory
    Dma(DmaBuf),
}

impl Buffer {
    /// Length in bytes.
    pub fn len(&self) -> usize {
        match self {
            Buffer::Heap(v) => v.len(),
            Buffer::Dma(d) => d.len(),
        }
    }

    /// Whether the buffer is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Copy `data` into the buffer at `off`.
    pub fn put<H: DevIo>(&mut self, io: &mut H, off: usize, data: &[u8]) -> Result<(), Status> {
        match self {
            Buffer::Heap(v) => {
                let end = off.checked_add(data.len()).ok_or(Status::Io)?;
                v.get_mut(off..end).ok_or(Status::Io)?.copy_from_slice(data);
                Ok(())
            }
            Buffer::Dma(d) => d.write(io, off, data).map_err(Status::from),
        }
    }

    /// Copy bytes out of the buffer at `off`.
    pub fn get<H: DevIo>(&self, io: &H, off: usize, out: &mut [u8]) -> Result<(), Status> {
        match self {
            Buffer::Heap(v) => {
                let end = off.checked_add(out.len()).ok_or(Status::Io)?;
                out.copy_from_slice(v.get(off..end).ok_or(Status::Io)?);
                Ok(())
            }
            Buffer::Dma(d) => d.read(io, off, out).map_err(Status::from),
        }
    }
}

/// A block request (BL-4).
#[derive(Debug)]
pub struct Request {
    /// operation
    pub op: Op,
    /// first sector (0 for a flush)
    pub sector: u64,
    /// length in sectors (0 for a flush)
    pub sectors: u64,
    /// data segments (none for a flush)
    pub segs: Vec<Buffer>,
    /// chosen by the submitter, returned with the completion
    pub token: u64,
}

impl Request {
    /// A read of `sectors` sectors at `sector` into `segs`.
    pub fn read(sector: u64, sectors: u64, segs: Vec<Buffer>, token: u64) -> Self {
        Request { op: Op::Read, sector, sectors, segs, token }
    }
    /// A write of `segs` to `sectors` sectors at `sector`.
    pub fn write(sector: u64, sectors: u64, segs: Vec<Buffer>, token: u64) -> Self {
        Request { op: Op::Write, sector, sectors, segs, token }
    }
    /// A flush.
    pub fn flush(token: u64) -> Self {
        Request { op: Op::Flush, sector: 0, sectors: 0, segs: Vec::new(), token }
    }
}

/// How a request ended (BL-6).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    /// success
    Ok,
    /// the device failed the request
    Io,
    /// the device does not support the operation
    Unsupported,
    /// the range is not inside the device
    OutOfRange,
    /// a write to a read-only device
    ReadOnly,
    /// the device's driver has unbound
    Gone,
    /// malformed at submission: misaligned, zero length, or buffers that do
    /// not match the length (an addition to the spec's list, open question)
    Invalid,
}

impl From<DevError> for Status {
    fn from(e: DevError) -> Self {
        match e {
            DevError::Gone => Status::Gone,
            DevError::Unsupported => Status::Unsupported,
            _ => Status::Io,
        }
    }
}

/// The one completion of a request (BL-6).
#[derive(Debug)]
pub struct Completion {
    /// the submitter's token
    pub token: u64,
    /// outcome
    pub status: Status,
    /// the buffers, back with the submitter (for a read, filled on success)
    pub segs: Vec<Buffer>,
}

/// The result of submitting a request.
#[derive(Debug)]
pub enum Submit {
    /// the request is in flight; its completion comes from a poll
    Queued,
    /// the in-flight limit is reached; the request comes back unchanged
    /// (BL-10)
    Busy(Request),
    /// refused at submission (BL-5); never queued
    Rejected(Completion),
}

/// Why a backend did not start a request.
#[derive(Debug)]
pub enum Refusal {
    /// no room right now; try again after a poll
    Busy,
    /// the request fails with this status
    Fail(Status),
}

/// A block device driver's side of the block layer. Requests reaching
/// [`Backend::start`] are already validated against the geometry; their
/// token is the front end's internal id, which the completion must carry.
pub trait Backend<H: DevIo> {
    /// The device's geometry.
    fn geometry(&self) -> Geometry;
    /// The most requests the device holds at once (BL-10).
    fn max_in_flight(&self) -> usize;
    /// Whether data buffers must be frame-backed (BL-20).
    fn needs_dma(&self) -> bool {
        false
    }
    /// Start a request; on refusal the request comes back.
    fn start(&mut self, io: &mut H, req: Request) -> Result<(), (Refusal, Request)>;
    /// Collect ready completions (BL-11).
    fn poll(&mut self, io: &mut H) -> Vec<Completion>;
    /// A request timed out: stop the device so it no longer touches any
    /// buffer, and complete everything in flight with an I/O error. The
    /// device takes no further requests.
    fn abort(&mut self, io: &mut H) -> Vec<Completion>;
    /// The driver is unbinding: stop the device (with the unbind
    /// operation's token) and give back everything in flight.
    fn shutdown(&mut self, io: &mut H, q: Option<&Quiesce>) -> Vec<Completion>;
    /// A frame-backed buffer of one page for callers, if the device has one
    /// spare.
    fn alloc_buffer(&mut self) -> Option<DmaBuf> {
        None
    }
    /// Give a buffer from [`Backend::alloc_buffer`] back.
    fn free_buffer(&mut self, buf: DmaBuf) {
        drop(buf);
    }
}

/// Check a request against a geometry (BL-3, BL-4, BL-5).
pub fn validate(g: &Geometry, req: &Request) -> Result<(), Status> {
    if req.op == Op::Flush {
        return if req.sectors == 0 && req.segs.is_empty() { Ok(()) } else { Err(Status::Invalid) };
    }
    let bs = g.block_sectors();
    if req.sectors == 0 || !req.sector.is_multiple_of(bs) || !req.sectors.is_multiple_of(bs) {
        return Err(Status::Invalid);
    }
    match req.sector.checked_add(req.sectors) {
        Some(end) if end <= g.sectors => {}
        _ => return Err(Status::OutOfRange),
    }
    let mut total = 0u64;
    for s in &req.segs {
        let n = s.len() as u64;
        if n == 0 || !n.is_multiple_of(u64::from(g.block_size)) {
            return Err(Status::Invalid);
        }
        total = total.checked_add(n).ok_or(Status::Invalid)?;
    }
    if Some(total) != req.sectors.checked_mul(SECTOR) {
        return Err(Status::Invalid);
    }
    if req.op == Op::Write && g.read_only {
        return Err(Status::ReadOnly);
    }
    Ok(())
}

/// A block device: a backend behind validation, the in-flight limit and the
/// flush shortcut.
pub struct BlockDev<H: DevIo> {
    backend: Box<dyn Backend<H>>,
    geometry: Geometry,
    next_id: u64,
    /// internal id to the submitter's token, for every request not yet
    /// handed back by a poll
    in_flight: BTreeMap<u64, u64>,
    /// requests the backend holds
    held: usize,
    /// completions collected but not yet handed back
    ready: VecDeque<Completion>,
}

impl<H: DevIo> BlockDev<H> {
    /// A device over `backend`.
    pub fn new(backend: Box<dyn Backend<H>>) -> Self {
        let geometry = backend.geometry();
        BlockDev { backend, geometry, next_id: 0, in_flight: BTreeMap::new(), held: 0, ready: VecDeque::new() }
    }

    /// The geometry.
    pub fn geometry(&self) -> Geometry {
        self.geometry
    }

    /// Requests submitted whose completion has not been handed back yet.
    pub fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    /// Submit a request (BL-5, BL-8, BL-10).
    pub fn submit(&mut self, io: &mut H, req: Request) -> Submit {
        match self.submit_id(io, req) {
            Ok(_) => Submit::Queued,
            Err(s) => s,
        }
    }

    fn submit_id(&mut self, io: &mut H, mut req: Request) -> Result<u64, Submit> {
        if let Err(status) = validate(&self.geometry, &req) {
            return Err(Submit::Rejected(Completion { token: req.token, status, segs: req.segs }));
        }
        if self.backend.needs_dma() && req.segs.iter().any(|s| matches!(s, Buffer::Heap(_))) {
            return Err(Submit::Rejected(Completion { token: req.token, status: Status::Unsupported, segs: req.segs }));
        }
        let id = self.next_id;
        if req.op == Op::Flush && !self.geometry.volatile_cache {
            // nothing to make durable: complete at once (BL-8)
            self.next_id += 1;
            self.in_flight.insert(id, req.token);
            self.ready.push_back(Completion { token: id, status: Status::Ok, segs: Vec::new() });
            return Ok(id);
        }
        if self.held >= self.backend.max_in_flight() {
            return Err(Submit::Busy(req));
        }
        let token = core::mem::replace(&mut req.token, id);
        match self.backend.start(io, req) {
            Ok(()) => {
                self.next_id += 1;
                self.held += 1;
                self.in_flight.insert(id, token);
                Ok(id)
            }
            Err((why, mut req)) => {
                req.token = token;
                Err(match why {
                    Refusal::Busy => Submit::Busy(req),
                    Refusal::Fail(status) => Submit::Rejected(Completion { token, status, segs: req.segs }),
                })
            }
        }
    }

    /// Map backend completions (and shortcut ones) from internal ids back
    /// to the submitters' tokens, keeping the ids.
    fn collect(&mut self, io: &mut H) -> Vec<(u64, Completion)> {
        let mut raw: Vec<Completion> = self.ready.drain(..).collect();
        raw.extend(self.backend_done(|b| b.poll(io)));
        self.map(raw)
    }

    fn backend_done(&mut self, f: impl FnOnce(&mut dyn Backend<H>) -> Vec<Completion>) -> Vec<Completion> {
        let got = f(&mut *self.backend);
        self.held = self.held.saturating_sub(got.len());
        got
    }

    fn map(&mut self, raw: Vec<Completion>) -> Vec<(u64, Completion)> {
        let mut out = Vec::new();
        for mut c in raw {
            // ids the front end did not hand out cannot be matched to a
            // submitter; a backend that produced one is broken
            if let Some(token) = self.in_flight.remove(&c.token) {
                let id = core::mem::replace(&mut c.token, token);
                out.push((id, c));
            }
        }
        out
    }

    /// Collect every completion that is ready (BL-11).
    pub fn poll(&mut self, io: &mut H) -> Vec<Completion> {
        self.collect(io).into_iter().map(|(_, c)| c).collect()
    }

    /// Submit one request and wait for its completion, polling until it
    /// arrives or `timeout_ns` of the HAL clock pass (BL-12). Completions
    /// of other requests collected meanwhile are kept for the next
    /// [`BlockDev::poll`]. Heap buffers on a device that needs DMA are
    /// copied through a frame-backed bounce buffer (BL-20). On a timeout
    /// the device is stopped and the request completes with an I/O error.
    pub fn sync(&mut self, io: &mut H, req: Request, timeout_ns: u64) -> Completion {
        if self.backend.needs_dma() && req.segs.iter().any(|s| matches!(s, Buffer::Heap(_))) {
            return self.bounce(io, req, timeout_ns);
        }
        let start = io.clock_ns();
        let mut req = req;
        let id = loop {
            match self.submit_id(io, req) {
                Ok(id) => break id,
                Err(Submit::Busy(r)) => {
                    if io.clock_ns().saturating_sub(start) >= timeout_ns {
                        return Completion { token: r.token, status: Status::Io, segs: r.segs };
                    }
                    let got = self.collect(io);
                    self.keep(got);
                    req = r;
                }
                Err(Submit::Rejected(c)) => return c,
                Err(Submit::Queued) => unreachable!("submit_id reports success as Ok"),
            }
        };
        loop {
            let got = self.collect(io);
            if let Some(c) = self.take(id, got) {
                return c;
            }
            if io.clock_ns().saturating_sub(start) >= timeout_ns {
                io.log(format_args!("block: request timed out; stopping the device"));
                let failed = self.backend_done(|b| b.abort(io));
                let got = self.map(failed);
                return self.take(id, got).unwrap_or(Completion { token: 0, status: Status::Io, segs: Vec::new() });
            }
        }
    }

    /// Keep everything but `id` for the next poll; return `id`'s completion.
    fn take(&mut self, id: u64, got: Vec<(u64, Completion)>) -> Option<Completion> {
        let mut mine = None;
        for (i, c) in got {
            if i == id {
                mine = Some(c);
            } else {
                self.keep_one(i, c);
            }
        }
        mine
    }

    fn keep(&mut self, got: Vec<(u64, Completion)>) {
        for (i, c) in got {
            self.keep_one(i, c);
        }
    }

    fn keep_one(&mut self, id: u64, mut c: Completion) {
        // back under its internal id until the next poll hands it out
        let token = core::mem::replace(&mut c.token, id);
        self.in_flight.insert(id, token);
        self.ready.push_back(c);
    }

    fn bounce(&mut self, io: &mut H, req: Request, timeout_ns: u64) -> Completion {
        // validate the whole request against the caller's buffers first
        if let Err(status) = validate(&self.geometry, &req) {
            return Completion { token: req.token, status, segs: req.segs };
        }
        let Request { op, sector, mut segs, token, .. } = req;
        let mut at = sector;
        let mut status = Status::Ok;
        'segs: for seg in segs.iter_mut() {
            let mut off = 0;
            while off < seg.len() {
                // block sizes divide a page, so every piece is whole blocks
                let n = (seg.len() - off).min(PAGE as usize);
                let mut tmp = alloc::vec![0u8; n];
                let piece = match self.bounce_out(io, op, seg, off, &mut tmp) {
                    Ok(b) => b,
                    Err(s) => {
                        status = s;
                        break 'segs;
                    }
                };
                let sectors = n as u64 / SECTOR;
                let mut c = self.sync(io, Request { op, sector: at, sectors, segs: alloc::vec![Buffer::Dma(piece)], token }, timeout_ns);
                if let Some(Buffer::Dma(b)) = c.segs.pop() {
                    if c.status == Status::Ok && op == Op::Read {
                        let back = b.read(io, 0, &mut tmp).map_err(Status::from).and_then(|()| seg.put(io, off, &tmp));
                        if let Err(s) = back {
                            c.status = s;
                        }
                    }
                    self.backend.free_buffer(b);
                }
                if c.status != Status::Ok {
                    status = c.status;
                    break 'segs;
                }
                at += sectors;
                off += n;
            }
        }
        Completion { token, status, segs }
    }

    /// A bounce buffer for `tmp.len()` bytes of `seg` at `off`, filled from
    /// the caller's buffer for a write.
    fn bounce_out(&mut self, io: &mut H, op: Op, seg: &Buffer, off: usize, tmp: &mut [u8]) -> Result<DmaBuf, Status> {
        let mut b = self.backend.alloc_buffer().ok_or(Status::Io)?;
        let filled = (|| {
            b.set_len(tmp.len()).map_err(Status::from)?;
            if op == Op::Write {
                seg.get(io, off, tmp)?;
                b.write(io, 0, tmp).map_err(Status::from)?;
            }
            Ok(())
        })();
        match filled {
            Ok(()) => Ok(b),
            Err(s) => {
                self.backend.free_buffer(b);
                Err(s)
            }
        }
    }

    /// A frame-backed buffer from the device, if it has one spare.
    pub fn alloc_buffer(&mut self) -> Option<DmaBuf> {
        self.backend.alloc_buffer()
    }

    /// Give a buffer from [`BlockDev::alloc_buffer`] back.
    pub fn free_buffer(&mut self, buf: DmaBuf) {
        self.backend.free_buffer(buf);
    }

    /// Stop the device for an unbind and complete everything outstanding:
    /// completions already collected keep their status, requests still in
    /// flight end with "device gone" (BL-14).
    fn shutdown(&mut self, io: &mut H, q: Option<&Quiesce>) -> Vec<Completion> {
        let mut raw: Vec<Completion> = self.ready.drain(..).collect();
        for mut c in self.backend_done(|b| b.shutdown(io, q)) {
            c.status = Status::Gone;
            raw.push(c);
        }
        let mut out: Vec<Completion> = self.map(raw).into_iter().map(|(_, c)| c).collect();
        // anything the backend failed to give back still gets its one
        // completion, without buffers
        for (_, token) in core::mem::take(&mut self.in_flight) {
            out.push(Completion { token, status: Status::Gone, segs: Vec::new() });
        }
        out
    }
}

enum Slot<H: DevIo> {
    Live(BlockDev<H>),
    Gone(Vec<Completion>),
}

/// A registered device's handle: its stable index (BL-13).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct BlockId(pub usize);

/// Every block device the kernel has registered. Slots are never removed,
/// so indices and names are never reused (BL-13).
pub struct Registry<H: DevIo> {
    slots: Vec<Slot<H>>,
}

impl<H: DevIo> Default for Registry<H> {
    fn default() -> Self {
        Registry { slots: Vec::new() }
    }
}

impl<H: DevIo> Registry<H> {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a device; it gets the next index.
    pub fn register(&mut self, dev: BlockDev<H>) -> BlockId {
        self.slots.push(Slot::Live(dev));
        BlockId(self.slots.len() - 1)
    }

    /// The name of a device: the prefix and its index.
    pub fn name(&self, id: BlockId) -> Option<String> {
        (id.0 < self.slots.len()).then(|| format!("{PREFIX}{}", id.0))
    }

    /// Every index ever registered, live or gone.
    pub fn ids(&self) -> impl Iterator<Item = BlockId> + '_ {
        (0..self.slots.len()).map(BlockId)
    }

    /// The device, while its driver is bound.
    pub fn get(&mut self, id: BlockId) -> Result<&mut BlockDev<H>, Status> {
        match self.slots.get_mut(id.0) {
            Some(Slot::Live(d)) => Ok(d),
            _ => Err(Status::Gone),
        }
    }

    /// Whether the device's driver is still bound.
    pub fn is_live(&self, id: BlockId) -> bool {
        matches!(self.slots.get(id.0), Some(Slot::Live(_)))
    }

    /// Submit to a device; "device gone" after its driver unbound (BL-14).
    pub fn submit(&mut self, io: &mut H, id: BlockId, req: Request) -> Submit {
        match self.get(id) {
            Ok(d) => d.submit(io, req),
            Err(status) => Submit::Rejected(Completion { token: req.token, status, segs: req.segs }),
        }
    }

    /// Poll a device. After its driver unbound, this hands out the "device
    /// gone" completions of what was in flight.
    pub fn poll(&mut self, io: &mut H, id: BlockId) -> Vec<Completion> {
        match self.slots.get_mut(id.0) {
            Some(Slot::Live(d)) => d.poll(io),
            Some(Slot::Gone(parked)) => core::mem::take(parked),
            None => Vec::new(),
        }
    }

    /// [`BlockDev::sync`] on a registered device.
    pub fn sync(&mut self, io: &mut H, id: BlockId, req: Request, timeout_ns: u64) -> Completion {
        match self.get(id) {
            Ok(d) => d.sync(io, req, timeout_ns),
            Err(status) => Completion { token: req.token, status, segs: req.segs },
        }
    }

    /// Unregister a device when its driver starts unbinding (BL-13, DM-21):
    /// the device is stopped (with the unbind operation's token) and what
    /// was in flight completes with "device gone", parked for the
    /// submitters' next poll (BL-14).
    pub fn unregister(&mut self, io: &mut H, id: BlockId, q: Option<&Quiesce>) {
        if let Some(slot) = self.slots.get_mut(id.0)
            && let Slot::Live(d) = slot
        {
            let parked = d.shutdown(io, q);
            *slot = Slot::Gone(parked);
        }
    }
}

/// Subsystems that hold a block registry, for block drivers.
pub trait HasBlock<H: DevIo> {
    /// The registry.
    fn block(&mut self) -> &mut Registry<H>;
}

impl<H: DevIo> HasBlock<H> for Registry<H> {
    fn block(&mut self) -> &mut Registry<H> {
        self
    }
}

/// Fill a buffer with zeros, for reads of nothing.
pub(crate) fn zero_fill<H: DevIo>(io: &mut H, seg: &mut Buffer) -> Result<(), Status> {
    match seg {
        Buffer::Heap(v) => {
            v.fill(0);
            Ok(())
        }
        Buffer::Dma(d) => d.zero(io).map_err(Status::from),
    }
}

/// Bytes in a request's segments, which validation made equal to its
/// length.
pub(crate) fn seg_bytes(req: &Request) -> u64 {
    req.segs.iter().map(|s| s.len() as u64).sum()
}
