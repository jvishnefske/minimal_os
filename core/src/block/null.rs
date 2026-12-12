// SPDX-License-Identifier: MIT
//! The null device (BL-15): reads return zeros, writes are discarded,
//! flush succeeds. For tests it can hold completions back for a number
//! of reaps, complete newest first, and fail chosen requests.

use alloc::vec::Vec;

use super::{Backend, Completion, Geometry, Op, Refusal, Request, Status, zero_fill};
use crate::dev::Quiesce;
use crate::hal::DevIo;

/// Which requests a failure rule matches.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Match {
    /// the request with this sequence number (0 for the first started)
    Seq(u64),
    /// reads and writes touching sectors `start..end`
    Sectors(u64, u64),
}

struct Pending {
    req: Request,
    reaps: u32,
    status: Status,
}

/// The null device.
pub struct NullDevice {
    geometry: Geometry,
    max_in_flight: usize,
    delay: u32,
    newest_first: bool,
    rules: Vec<(Match, Status)>,
    pending: Vec<Pending>,
    seq: u64,
    stopped: bool,
}

impl NullDevice {
    /// A null device with this geometry, holding up to `max_in_flight`
    /// requests, completing each at the first reap after it starts.
    pub fn new(geometry: Geometry, max_in_flight: usize) -> Self {
        NullDevice { geometry, max_in_flight, delay: 0, newest_first: false, rules: Vec::new(), pending: Vec::new(), seq: 0, stopped: false }
    }

    /// Complete each request only after `reaps` further reaps.
    pub fn delay(mut self, reaps: u32) -> Self {
        self.delay = reaps;
        self
    }

    /// Hand out completions ready at the same reap newest first, so they
    /// come back out of submission order.
    pub fn newest_first(mut self) -> Self {
        self.newest_first = true;
        self
    }

    /// Fail matching requests with `status`.
    pub fn fail(mut self, m: Match, status: Status) -> Self {
        self.rules.push((m, status));
        self
    }

    fn status_for(&self, seq: u64, req: &Request) -> Status {
        for &(m, status) in &self.rules {
            let hit = match m {
                Match::Seq(n) => n == seq,
                Match::Sectors(lo, hi) => req.op != Op::Flush && req.sector < hi && lo < req.sector + req.sectors,
            };
            if hit {
                return status;
            }
        }
        Status::Ok
    }
}

impl<H: DevIo> Backend<H> for NullDevice {
    fn geometry(&self) -> Geometry {
        self.geometry
    }

    fn max_in_flight(&self) -> usize {
        self.max_in_flight
    }

    fn start(&mut self, io: &mut H, mut req: Request) -> Result<(), (Refusal, Request)> {
        if self.stopped {
            return Err((Refusal::Fail(Status::Io), req));
        }
        if self.pending.len() >= self.max_in_flight {
            return Err((Refusal::Busy, req));
        }
        let seq = self.seq;
        self.seq += 1;
        let mut status = self.status_for(seq, &req);
        if status == Status::Ok && req.op == Op::Read {
            for s in req.segs.iter_mut() {
                if let Err(e) = zero_fill(io, s) {
                    status = e;
                }
            }
        }
        self.pending.push(Pending { req, reaps: self.delay, status });
        Ok(())
    }

    fn reap(&mut self, _io: &mut H) -> Vec<Completion> {
        let mut ready = Vec::new();
        let mut keep = Vec::new();
        for mut p in self.pending.drain(..) {
            if p.reaps == 0 {
                ready.push(Completion { token: p.req.token, status: p.status, segs: p.req.segs });
            } else {
                p.reaps -= 1;
                keep.push(p);
            }
        }
        self.pending = keep;
        if self.newest_first {
            ready.reverse();
        }
        ready
    }

    fn abort(&mut self, _io: &mut H) -> Vec<Completion> {
        self.stopped = true;
        self.pending.drain(..).map(|p| Completion { token: p.req.token, status: Status::Io, segs: p.req.segs }).collect()
    }

    fn shutdown(&mut self, io: &mut H, _q: Option<&Quiesce>) -> Vec<Completion> {
        <Self as Backend<H>>::abort(self, io)
    }
}
