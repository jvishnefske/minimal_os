// SPDX-License-Identifier: MIT
//! The RAM disk (BL-16): storage allocated from the kernel heap up front,
//! zeroed; reads return what was last written; no volatile cache.

use alloc::vec::Vec;

use super::{Backend, Buffer, Completion, Geometry, Op, Refusal, Request, SECTOR, Status};
use crate::dev::Quiesce;
use crate::hal::DevIo;

/// The RAM disk.
pub struct RamDisk {
    geometry: Geometry,
    data: Vec<u8>,
    max_in_flight: usize,
    done: Vec<Completion>,
}

impl RamDisk {
    /// A zeroed disk of `sectors` sectors with logical block size
    /// `block_size`. `None` if the block size is invalid, the capacity is
    /// not whole blocks, or the heap cannot hold it.
    pub fn new(sectors: u64, block_size: u32, max_in_flight: usize) -> Option<Self> {
        let geometry = Geometry::new(sectors, block_size, false, false)?;
        if !sectors.is_multiple_of(geometry.block_sectors()) {
            return None;
        }
        let bytes = usize::try_from(geometry.bytes()?).ok()?;
        let mut data = Vec::new();
        data.try_reserve_exact(bytes).ok()?;
        data.resize(bytes, 0);
        Some(RamDisk { geometry, data, max_in_flight, done: Vec::new() })
    }

    fn transfer<H: DevIo>(&mut self, io: &mut H, req: &mut Request) -> Result<(), Status> {
        let mut at = (req.sector * SECTOR) as usize;
        for seg in req.segs.iter_mut() {
            let n = seg.len();
            let range = at..at + n;
            match req.op {
                Op::Read => seg.put(io, 0, &self.data[range])?,
                Op::Write => {
                    let mut tmp = alloc::vec![0u8; n];
                    seg.get(io, 0, &mut tmp)?;
                    self.data[range].copy_from_slice(&tmp);
                }
                Op::Flush => {}
            }
            at += n;
        }
        Ok(())
    }
}

impl<H: DevIo> Backend<H> for RamDisk {
    fn geometry(&self) -> Geometry {
        self.geometry
    }

    fn max_in_flight(&self) -> usize {
        self.max_in_flight
    }

    fn start(&mut self, io: &mut H, mut req: Request) -> Result<(), (Refusal, Request)> {
        if self.done.len() >= self.max_in_flight {
            return Err((Refusal::Busy, req));
        }
        // validation put the range inside the disk and made the segments
        // add up to it
        let status = match self.transfer(io, &mut req) {
            Ok(()) => Status::Ok,
            Err(s) => s,
        };
        self.done.push(Completion { token: req.token, status, segs: req.segs });
        Ok(())
    }

    fn reap(&mut self, _io: &mut H) -> Vec<Completion> {
        core::mem::take(&mut self.done)
    }

    fn abort(&mut self, _io: &mut H) -> Vec<Completion> {
        core::mem::take(&mut self.done)
    }

    fn shutdown(&mut self, _io: &mut H, _q: Option<&Quiesce>) -> Vec<Completion> {
        core::mem::take(&mut self.done)
    }
}

impl Buffer {
    /// A zeroed heap buffer of `len` bytes.
    pub fn zeroed(len: usize) -> Self {
        Buffer::Heap(alloc::vec![0; len])
    }
}
