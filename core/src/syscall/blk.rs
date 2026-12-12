//! Block devices as files (`/dev/blkN`): the request path from a system
//! call to the block layer and back.
//!
//! A transfer is one block request. The first pass of the system call
//! submits it and parks the thread; the device's interrupt handler makes
//! blocked calls run again ([`IrqReturn::Wake`](crate::irq::IrqReturn)), and
//! the next pass collects the completion ([`Registry::reap`]) and returns.
//! Nothing here loops or looks at a device unasked: a pass that finds no
//! completion parks the thread again, and a device that completes by
//! interrupt reports none until its handler has run.
//!
//! The request belongs to the system call that made it. If that call ends
//! any other way (the thread is killed, or its descriptor is closed under
//! it and the retry fails), the request is orphaned: `Thread::blk` is
//! cleared, and the completion only returns its buffer when it arrives.
//!
//! As with `O_DIRECT` on Linux, offset and length must be whole logical
//! blocks. One call moves at most a page, the size of the frame-backed
//! buffers the virtio driver sets aside for DMA; callers loop, as they must
//! for any short count.
//!
//! [`Registry::reap`]: crate::block::Registry::reap

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use crate::abi;
use crate::block::{BlockId, Buffer, Completion, Geometry, Request, SECTOR, Status, Submit};
use crate::errno::Errno;
use crate::hal::Hal;
use crate::kernel::{Kernel, SysErr};
use crate::mm::PAGE;
use crate::task::{BlkWait, Block, Pid};

/// How long a request may take before the kernel gives up on the device.
pub const BLK_TIMEOUT_NS: u64 = 30_000_000_000;

fn errno(status: Status) -> Errno {
    match status {
        Status::Ok | Status::Io => Errno::EIO,
        Status::Unsupported => Errno::EOPNOTSUPP,
        Status::OutOfRange | Status::Invalid => Errno::EINVAL,
        Status::ReadOnly => Errno::EPERM,
        Status::Gone => Errno::ENODEV,
    }
}

/// The bytes one call transfers at `pos`: `want` cut to a page and to the
/// end of the device. `EINVAL` unless offset and length are whole blocks.
fn span(g: &Geometry, pos: u64, want: usize) -> Result<usize, Errno> {
    let bs = u64::from(g.block_size);
    if !pos.is_multiple_of(bs) || !(want as u64).is_multiple_of(bs) {
        return Err(Errno::EINVAL);
    }
    let left = g.bytes().unwrap_or(u64::MAX).saturating_sub(pos);
    Ok((want as u64).min(PAGE).min(left) as usize)
}

impl<H: Hal> Kernel<H> {
    /// The geometry of block device `id` (`ENODEV` once its driver unbound).
    pub(crate) fn blk_geometry(&self, id: BlockId) -> Result<Geometry, Errno> {
        self.blocks.geometry(id).map_err(errno)
    }

    /// Give the buffers of a finished or refused request back to the device.
    fn blk_release(&mut self, id: BlockId, segs: Vec<Buffer>) {
        if let Ok(dev) = self.blocks.get(id) {
            for seg in segs {
                dev.release(seg);
            }
        }
    }

    /// File completions under their tokens for the threads that wait for
    /// them; those nobody waits for any more only give their buffers back.
    fn blk_sort(&mut self, id: BlockId, done: Vec<Completion>) {
        for c in done {
            if self.blk_orphans.remove(&c.token).is_some() {
                self.blk_release(id, c.segs);
                // room in the device: whoever found it busy tries again
                self.generation += 1;
            } else {
                self.blk_done.insert(c.token, c);
            }
        }
    }

    /// Thread `tid` will not come back for the request it has in flight:
    /// it was killed, or its system call ended some other way (its file
    /// descriptor was closed under it, say). The completion is dropped when
    /// it arrives, and its buffer goes back to the device then.
    pub(crate) fn blk_orphan(&mut self, tid: Pid) {
        let Some(w) = self.threads.get_mut(&tid).and_then(|t| t.blk.take()) else { return };
        match self.blk_done.remove(&w.token) {
            Some(c) => {
                self.blk_release(w.dev, c.segs);
                self.generation += 1;
            }
            None => {
                self.blk_orphans.insert(w.token, (w.dev, w.deadline));
            }
        }
    }

    /// Give up on device `id`: a request got no completion within its time
    /// limit. The device is stopped, so that it no longer touches any
    /// buffer, and everything in flight fails; requests nobody waits for
    /// are forgotten.
    fn blk_give_up(&mut self, id: BlockId) {
        self.log(&format!("blk{}: no completion in {} s", id.0, BLK_TIMEOUT_NS / 1_000_000_000));
        let failed = self.blocks.get(id).map(|d| d.abort(&mut self.hal)).unwrap_or_default();
        self.blk_sort(id, failed);
        self.blk_orphans.retain(|_, o| o.0 != id);
        // every waiter looks again and finds its request failed
        self.generation += 1;
    }

    /// Collect what device `id` has completed (it reports nothing unless
    /// its interrupt came), and give the device up if a request nobody
    /// waits for any more has run out of time: no thread would do that on
    /// its behalf, and its buffer would be lost to the device for ever.
    fn blk_collect(&mut self, id: BlockId) {
        let done = self.blocks.reap(&mut self.hal, id);
        self.blk_sort(id, done);
        let now = self.hal.now_ns();
        if self.blk_orphans.values().any(|&(dev, deadline)| dev == id && now >= deadline) {
            self.blk_give_up(id);
        }
    }

    /// Run one request for thread `tid`. On the first pass `start` builds
    /// it (or says there is nothing to do, or fails) and it is submitted;
    /// every pass then collects what the device has completed and returns
    /// this request's completion if it is there, and otherwise parks the
    /// thread until something happens. Past the deadline the device is
    /// stopped and the request fails.
    fn blk_wait(&mut self, tid: Pid, id: BlockId, start: impl FnOnce(&mut Self) -> Result<Option<Request>, SysErr>) -> Result<Option<Completion>, SysErr> {
        let waiting = self.threads.get(&tid).ok_or(Errno::ESRCH)?.blk;
        let wait = match waiting {
            Some(w) => w,
            None => {
                // first what has completed: a finished request nobody
                // waits for may hold the buffer this one needs
                self.blk_collect(id);
                let deadline = self.hal.now_ns().saturating_add(BLK_TIMEOUT_NS);
                let mut req = match start(self) {
                    Ok(Some(req)) => req,
                    Ok(None) => return Ok(None),
                    // no buffer free: again after a completion, and at the
                    // latest when a request in flight has run out of time
                    Err(SysErr::Block(..)) => return self.block(Some(deadline)),
                    Err(e) => return Err(e),
                };
                req.token = self.blk_next;
                self.blk_next += 1;
                let w = BlkWait { dev: id, token: req.token, deadline };
                match self.blocks.submit(&mut self.hal, id, req) {
                    Submit::Queued => {}
                    // The device holds all it can: again after a completion.
                    // (Giving the buffer back here is not an event: were it
                    // one, two refused threads would wake each other for
                    // ever and the completion's interrupt would never be
                    // taken.)
                    Submit::Busy(req) => {
                        self.blk_release(id, req.segs);
                        return self.block(Some(deadline));
                    }
                    Submit::Rejected(c) => {
                        self.blk_release(id, c.segs);
                        return Err(errno(c.status).into());
                    }
                }
                if let Some(t) = self.threads.get_mut(&tid) {
                    t.blk = Some(w);
                }
                w
            }
        };
        self.blk_pass = true;
        self.blk_collect(wait.dev);
        if !self.blk_done.contains_key(&wait.token) && self.hal.now_ns() >= wait.deadline {
            self.blk_give_up(wait.dev);
            // Even a device that gave nothing back (its reset failed, so it
            // may still use the buffer) does not keep the thread. Should
            // the completion turn up after all, nobody waits for it.
            if !self.blk_done.contains_key(&wait.token) {
                self.blk_orphans.insert(wait.token, (wait.dev, u64::MAX));
                self.blk_done.insert(wait.token, Completion { token: wait.token, status: Status::Io, segs: Vec::new() });
            }
        }
        match self.blk_done.remove(&wait.token) {
            Some(c) => {
                if let Some(t) = self.threads.get_mut(&tid) {
                    t.blk = None;
                }
                // room in the device: whoever found it busy tries again
                self.generation += 1;
                Ok(Some(c))
            }
            None => Err(SysErr::Block(Block::Retry, Some(wait.deadline))),
        }
    }

    /// Read up to `max` bytes at `pos` from block device `id`.
    pub(crate) fn blk_read(&mut self, tid: Pid, id: BlockId, pos: u64, max: usize) -> Result<Vec<u8>, SysErr> {
        let done = self.blk_wait(tid, id, |k| {
            let len = span(&k.blk_geometry(id)?, pos, max)?;
            if len == 0 {
                return Ok(None);
            }
            match k.blocks.get(id).map_err(errno)?.buffer(&mut k.hal, len) {
                Some(buf) => Ok(Some(Request::read(pos / SECTOR, len as u64 / SECTOR, vec![buf], 0))),
                None => k.block(None),
            }
        })?;
        let Some(c) = done else { return Ok(Vec::new()) };
        let mut data = vec![0u8; c.segs.first().map_or(0, Buffer::len)];
        let copied = match (c.status, c.segs.first()) {
            (Status::Ok, Some(seg)) => seg.get(&self.hal, 0, &mut data).map_err(errno),
            (status, _) => Err(errno(status)),
        };
        self.blk_release(id, c.segs);
        copied?;
        Ok(data)
    }

    /// Write `data` at `pos` to block device `id`; returns how much was
    /// taken.
    pub(crate) fn blk_write(&mut self, tid: Pid, id: BlockId, pos: u64, data: &[u8]) -> Result<usize, SysErr> {
        let done = self.blk_wait(tid, id, |k| {
            let g = k.blk_geometry(id)?;
            let len = span(&g, pos, data.len())?;
            if data.is_empty() {
                return Ok(None);
            }
            if len == 0 {
                return Err(Errno::ENOSPC.into());
            }
            if g.read_only {
                return Err(Errno::EPERM.into());
            }
            let Some(mut buf) = k.blocks.get(id).map_err(errno)?.buffer(&mut k.hal, len) else { return k.block(None) };
            if let Err(status) = buf.put(&mut k.hal, 0, &data[..len]) {
                k.blk_release(id, vec![buf]);
                return Err(errno(status).into());
            }
            Ok(Some(Request::write(pos / SECTOR, len as u64 / SECTOR, vec![buf], 0)))
        })?;
        let Some(c) = done else { return Ok(0) };
        let written = c.segs.first().map_or(0, Buffer::len);
        self.blk_release(id, c.segs);
        if c.status == Status::Ok { Ok(written) } else { Err(errno(c.status).into()) }
    }

    /// `fsync` on block device `id`: make completed writes durable.
    pub(crate) fn blk_flush(&mut self, tid: Pid, id: BlockId) -> Result<u64, SysErr> {
        let done = self.blk_wait(tid, id, |k| k.blk_geometry(id).map(|_| Some(Request::flush(0))).map_err(Into::into))?;
        match done.map(|c| c.status) {
            Some(Status::Ok) | None => Ok(0),
            Some(status) => Err(errno(status).into()),
        }
    }

    /// The block device `ioctl`s: size, block size, read-only.
    pub(crate) fn blk_ioctl(&mut self, tid: Pid, id: BlockId, req: u64, arg: u64) -> Result<u64, SysErr> {
        let g = self.blk_geometry(id)?;
        match req {
            abi::BLKGETSIZE64 => self.uwrite(tid, arg, &g.bytes().unwrap_or(u64::MAX).to_le_bytes())?,
            abi::BLKSSZGET => self.uwrite(tid, arg, &g.block_size.to_le_bytes())?,
            abi::BLKROGET => self.uwrite(tid, arg, &u32::from(g.read_only).to_le_bytes())?,
            _ => return Err(Errno::ENOTTY.into()),
        }
        Ok(0)
    }
}
