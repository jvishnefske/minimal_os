// SPDX-License-Identifier: MIT
//! Split virtqueues (VM-10 to VM-17), without indirect descriptors or
//! event-index suppression.
//!
//! Layouts are those of the "Split Virtqueues" section of VIRTIO 1.2:
//! a descriptor is an address (64 bits), a length (32), flags (16) and the
//! next index (16); the driver area is flags (16), an index (16) and a ring
//! of heads (16 each); the device area is flags (16), an index (16) and a
//! ring of (head, bytes written) pairs (32 bits each). All little-endian.
//!
//! A request's buffers move into the queue with its chain (the payload `P`)
//! and move back out with its completion (VM-16).

use alloc::vec::Vec;

use super::mmio::{self, QueueNotify};
use crate::dev::{DevError, DevResult, DmaBuf, RegWindow};
use crate::hal::{Barrier, DevIo};

/// Descriptor flag: the chain continues at the descriptor named by "next".
pub const DESC_NEXT: u16 = 1;
/// Descriptor flag: the device writes this buffer (otherwise it reads it).
pub const DESC_WRITE: u16 = 2;

/// One buffer of a chain.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Chain {
    /// physical address
    pub addr: u64,
    /// length in bytes
    pub len: u32,
    /// whether the device writes it
    pub writable: bool,
}

/// A collected completion (VM-14, VM-15).
#[derive(Debug)]
pub struct Done<P> {
    /// the submitter's token
    pub token: u64,
    /// bytes the device says it wrote
    pub written: u32,
    /// the buffers, back with their owner
    pub payload: P,
}

/// What [`SplitQueue::wait_for`] returns: the awaited completion and the
/// others collected meanwhile, or the error and the others.
pub type Waited<P> = Result<(Done<P>, Vec<Done<P>>), (DevError, Vec<Done<P>>)>;

#[derive(Debug)]
struct Outstanding<P> {
    token: u64,
    payload: P,
    descs: Vec<u16>,
}

/// One split virtqueue and the requests the device holds.
#[derive(Debug)]
pub struct SplitQueue<P> {
    win: RegWindow,
    index: u16,
    size: u16,
    desc: DmaBuf,
    avail: DmaBuf,
    used: DmaBuf,
    free: Vec<u16>,
    outstanding: Vec<Option<Outstanding<P>>>,
    avail_idx: u16,
    last_used: u16,
    broken: bool,
}

impl<P> SplitQueue<P> {
    pub(super) fn new(win: RegWindow, index: u16, size: u16, desc: DmaBuf, avail: DmaBuf, used: DmaBuf) -> Self {
        SplitQueue {
            win,
            index,
            size,
            desc,
            avail,
            used,
            free: (0..size).rev().collect(),
            outstanding: (0..size).map(|_| None).collect(),
            avail_idx: 0,
            last_used: 0,
            broken: false,
        }
    }

    /// The queue's number on its device.
    pub fn index(&self) -> u16 {
        self.index
    }

    /// The number of descriptors.
    pub fn size(&self) -> u16 {
        self.size
    }

    /// Descriptors not used by an outstanding chain.
    pub fn free_descriptors(&self) -> usize {
        self.free.len()
    }

    /// Chains the device holds.
    pub fn outstanding(&self) -> usize {
        self.outstanding.iter().filter(|o| o.is_some()).count()
    }

    /// Whether the device misbehaved, asked for a reset, or timed out; a
    /// broken queue takes no requests and collects no completions.
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// Mark the queue broken.
    pub fn mark_broken(&mut self) {
        self.broken = true;
    }

    fn check_device<H: DevIo>(&mut self, io: &mut H) -> DevResult<()> {
        if !self.broken && mmio::needs_reset(&self.win, io)? {
            let i = self.index;
            io.log(format_args!("virtio: queue {i}: device needs a reset"));
            self.broken = true;
        }
        Ok(())
    }

    /// Make a chain available to the device (VM-12, VM-13). The buffers
    /// named by `chain` belong to `payload`, which the queue keeps until the
    /// completion. On error nothing changed and the payload comes back:
    /// `BadState` for an empty chain or one with a device-readable buffer
    /// after a device-writable one, `TooLarge` for a chain longer than the
    /// queue, `QueueFull` when not enough descriptors are free, `Io` when
    /// the queue is broken.
    pub fn submit<H: DevIo>(&mut self, io: &mut H, chain: &[Chain], token: u64, payload: P) -> Result<u16, (DevError, P)> {
        match self.check_submit(io, chain) {
            Ok(()) => {}
            Err(e) => return Err((e, payload)),
        }
        let descs: Vec<u16> = (0..chain.len()).filter_map(|_| self.free.pop()).collect();
        let head = descs[0];
        match self.publish(io, chain, &descs) {
            Ok(()) => {
                self.outstanding[head as usize] = Some(Outstanding { token, payload, descs });
                Ok(head)
            }
            Err(e) => {
                // the binding is gone: nothing reached the device's ring
                self.free.extend(descs.iter().rev());
                Err((e, payload))
            }
        }
    }

    fn check_submit<H: DevIo>(&mut self, io: &mut H, chain: &[Chain]) -> DevResult<()> {
        self.check_device(io)?;
        if self.broken {
            return Err(DevError::Io);
        }
        if chain.is_empty() || chain.windows(2).any(|p| p[0].writable && !p[1].writable) {
            return Err(DevError::BadState);
        }
        if chain.len() > self.size as usize {
            return Err(DevError::TooLarge);
        }
        if chain.len() > self.free.len() {
            return Err(DevError::QueueFull);
        }
        Ok(())
    }

    fn publish<H: DevIo>(&mut self, io: &mut H, chain: &[Chain], descs: &[u16]) -> DevResult<()> {
        for (i, (c, &d)) in chain.iter().zip(descs).enumerate() {
            let next = descs.get(i + 1).copied();
            let flags = if next.is_some() { DESC_NEXT } else { 0 } | if c.writable { DESC_WRITE } else { 0 };
            let mut raw = [0u8; 16];
            raw[0..8].copy_from_slice(&c.addr.to_le_bytes());
            raw[8..12].copy_from_slice(&c.len.to_le_bytes());
            raw[12..14].copy_from_slice(&flags.to_le_bytes());
            raw[14..16].copy_from_slice(&next.unwrap_or(0).to_le_bytes());
            self.desc.write(io, 16 * d as usize, &raw)?;
        }
        let slot = 4 + 2 * (self.avail_idx % self.size) as usize;
        self.avail.write(io, slot, &descs[0].to_le_bytes())?;
        self.win.barrier(io, None, Barrier::Write)?;
        self.avail_idx = self.avail_idx.wrapping_add(1);
        self.avail.write(io, 2, &self.avail_idx.to_le_bytes())?;
        self.win.barrier(io, None, Barrier::Full)?;
        self.win.set::<QueueNotify, H>(io, u32::from(self.index))
    }

    /// Collect every completion the device has published since the last
    /// poll (VM-14). A completion naming a head that is not outstanding, or
    /// a device index that ran further ahead than the queue size, is a
    /// device error: the queue is marked broken and processing stops; the
    /// completions collected before it are still returned. A broken queue
    /// returns `Io`. The device's needs-reset status is checked afterwards
    /// (VM-7).
    pub fn poll<H: DevIo>(&mut self, io: &mut H) -> DevResult<Vec<Done<P>>> {
        if self.broken {
            return Err(DevError::Io);
        }
        let mut idx = [0u8; 2];
        self.used.read(io, 2, &mut idx)?;
        self.win.barrier(io, None, Barrier::Read)?;
        let idx = u16::from_le_bytes(idx);
        let i = self.index;
        let mut done = Vec::new();
        let ahead = idx.wrapping_sub(self.last_used);
        if ahead > self.size {
            io.log(format_args!("virtio: queue {i}: device index ran {ahead} entries ahead"));
            self.broken = true;
            return Ok(done);
        }
        for _ in 0..ahead {
            let mut e = [0u8; 8];
            self.used.read(io, 4 + 8 * (self.last_used % self.size) as usize, &mut e)?;
            let head = u32::from_le_bytes([e[0], e[1], e[2], e[3]]);
            let written = u32::from_le_bytes([e[4], e[5], e[6], e[7]]);
            let Some(o) = self.outstanding.get_mut(head as usize).and_then(Option::take) else {
                io.log(format_args!("virtio: queue {i}: completion names descriptor {head}, which is not outstanding"));
                self.broken = true;
                return Ok(done);
            };
            self.last_used = self.last_used.wrapping_add(1);
            self.free.extend(o.descs.iter().rev());
            done.push(Done { token: o.token, written, payload: o.payload });
        }
        self.check_device(io)?;
        Ok(done)
    }

    /// Poll until the completion for `token` arrives (VM-17) or `timeout_ns`
    /// of the HAL clock pass. Returns it with any other completions
    /// collected meanwhile. A timeout marks the queue broken and is an `Io`
    /// error, as is a queue that breaks while waiting; completions collected
    /// before either are lost to the caller only if it does not use
    /// [`SplitQueue::poll`] itself.
    pub fn wait_for<H: DevIo>(&mut self, io: &mut H, token: u64, timeout_ns: u64) -> Waited<P> {
        let start = io.clock_ns();
        let mut others = Vec::new();
        loop {
            match self.poll(io) {
                Ok(batch) => {
                    for d in batch {
                        others.push(d);
                    }
                    if let Some(p) = others.iter().position(|d| d.token == token) {
                        let mine = others.remove(p);
                        return Ok((mine, others));
                    }
                }
                Err(e) => return Err((e, others)),
            }
            if io.clock_ns().saturating_sub(start) >= timeout_ns {
                let i = self.index;
                io.log(format_args!("virtio: queue {i}: request timed out"));
                self.broken = true;
                return Err((DevError::Io, others));
            }
        }
    }

    /// Take back every outstanding chain's token and buffers, so they can
    /// be completed with "device gone" or an I/O error (VM-7, VM-19). Only
    /// call this after the device was reset, when it no longer touches the
    /// buffers.
    pub fn drain_after_reset(&mut self) -> Vec<(u64, P)> {
        let mut out = Vec::new();
        for slot in self.outstanding.iter_mut() {
            if let Some(o) = slot.take() {
                self.free.extend(o.descs.iter().rev());
                out.push((o.token, o.payload));
            }
        }
        out
    }
}
