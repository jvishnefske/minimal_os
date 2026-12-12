// SPDX-License-Identifier: MIT
//! Host tests of the block layer (spec 03): validation, completions,
//! back-pressure, giving up on a device, buffers, the registry, the null
//! device and the RAM disk.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;

use super::fakedev::FakeDevHal;
use crate::block::null::Match;
use crate::block::{
    Backend, BlockDev, BlockId, Buffer, Completion, Geometry, NullDevice, Op, RamDisk, Refusal, Registry, Request, SECTOR, Status, Submit, validate,
};
use crate::dev::Quiesce;

type H = FakeDevHal;

fn geo(sectors: u64, bs: u32) -> Geometry {
    Geometry::new(sectors, bs, false, false).unwrap()
}

fn null(sectors: u64, bs: u32, max: usize) -> NullDevice {
    NullDevice::new(geo(sectors, bs), max)
}

fn heap(n: usize, fill: u8) -> Buffer {
    Buffer::Heap(vec![fill; n])
}

fn bytes(b: &Buffer) -> Vec<u8> {
    match b {
        Buffer::Heap(v) => v.clone(),
        Buffer::Dma(_) => panic!("heap buffer expected"),
    }
}

/// Submit a request to a device that completes at the first reap, and
/// reap it. (Only tests do the two back to back: in the kernel the reap
/// happens when the waiting task has been woken, `syscall/blk.rs`.)
fn run(dev: &mut BlockDev<H>, io: &mut H, req: Request) -> Completion {
    let token = req.token;
    assert!(matches!(dev.submit(io, req), Submit::Queued));
    let mut done = dev.reap(io);
    assert_eq!(done.len(), 1, "one request was in flight");
    assert_eq!(done[0].token, token);
    done.remove(0)
}

fn rejected(s: Submit) -> Completion {
    match s {
        Submit::Rejected(c) => c,
        other => panic!("expected a rejection, got {other:?}"),
    }
}

#[test]
fn geometry_rules() {
    assert!(Geometry::new(8, 512, false, false).is_some());
    assert!(Geometry::new(8, 4096, false, false).is_some());
    for bad in [0, 256, 1000, 8192] {
        assert!(Geometry::new(8, bad, false, false).is_none(), "{bad}");
    }
    let g = geo(16, 2048);
    assert_eq!(g.block_sectors(), 4);
    assert_eq!(g.bytes(), Some(16 * 512));
    assert_eq!(geo(u64::MAX, 512).bytes(), None);
}

#[test]
fn validation() {
    let g = geo(64, 4096);
    let ok = |s, n, segs: Vec<usize>| validate(&g, &Request::read(s, n, segs.into_iter().map(|l| heap(l, 0)).collect(), 0));
    assert_eq!(ok(0, 8, vec![4096]), Ok(()));
    assert_eq!(ok(8, 16, vec![4096, 4096]), Ok(()));
    assert_eq!(ok(1, 8, vec![4096]), Err(Status::Invalid), "misaligned start");
    assert_eq!(ok(0, 4, vec![2048]), Err(Status::Invalid), "misaligned length");
    assert_eq!(ok(0, 0, vec![]), Err(Status::Invalid), "zero length");
    assert_eq!(ok(56, 8, vec![4096]), Ok(()));
    assert_eq!(ok(56, 16, vec![4096, 4096]), Err(Status::OutOfRange), "past the end");
    assert_eq!(ok(u64::MAX - 7, 8, vec![4096]), Err(Status::OutOfRange), "overflow at the end");
    assert_eq!(ok(0, 16, vec![4096]), Err(Status::Invalid), "segments short of the length");
    assert_eq!(ok(0, 8, vec![2048, 2048]), Err(Status::Invalid), "segments not whole blocks");
    assert_eq!(ok(0, 8, vec![4096, 0]), Err(Status::Invalid), "empty segment");
    assert_eq!(validate(&g, &Request::flush(0)), Ok(()));
    assert_eq!(validate(&g, &Request { op: Op::Flush, sector: 0, sectors: 8, segs: vec![], token: 0 }), Err(Status::Invalid));
    let ro = Geometry::new(64, 512, true, false).unwrap();
    assert_eq!(validate(&ro, &Request::write(0, 1, vec![heap(512, 1)], 0)), Err(Status::ReadOnly));
    assert_eq!(validate(&ro, &Request::read(0, 1, vec![heap(512, 1)], 0)), Ok(()));
    assert_eq!(validate(&ro, &Request::flush(0)), Ok(()));
}

#[test]
fn rejected_requests_return_their_buffers() {
    let mut io = H::default();
    let mut dev = BlockDev::<H>::new(Box::new(null(16, 512, 4)));
    let c = rejected(dev.submit(&mut io, Request::write(15, 2, vec![heap(1024, 9)], 77)));
    assert_eq!((c.token, c.status), (77, Status::OutOfRange));
    assert_eq!(bytes(&c.segs[0]), vec![9; 1024]);
    assert_eq!(dev.in_flight(), 0);
    assert!(dev.reap(&mut io).is_empty(), "never queued");
}

#[test]
fn every_request_completes_exactly_once() {
    let mut io = H::default();
    let mut dev = BlockDev::<H>::new(Box::new(null(1024, 512, 8).delay(2)));
    for t in 0..8 {
        assert!(matches!(dev.submit(&mut io, Request::read(t * 8, 8, vec![heap(4096, 0xee)], t)), Submit::Queued));
    }
    let mut seen = Vec::new();
    for _ in 0..10 {
        for c in dev.reap(&mut io) {
            assert_eq!(c.status, Status::Ok);
            assert_eq!(bytes(&c.segs[0]), vec![0; 4096], "reads return zeros");
            seen.push(c.token);
        }
    }
    seen.sort();
    assert_eq!(seen, (0..8).collect::<Vec<_>>());
    assert_eq!(dev.in_flight(), 0);
}

#[test]
fn completions_out_of_order() {
    let mut io = H::default();
    let mut dev = BlockDev::<H>::new(Box::new(null(64, 512, 8).newest_first()));
    for t in 0..4 {
        dev.submit(&mut io, Request::write(t, 1, vec![heap(512, 1)], 10 + t));
    }
    let order: Vec<_> = dev.reap(&mut io).into_iter().map(|c| c.token).collect();
    assert_eq!(order, [13, 12, 11, 10]);
}

#[test]
fn busy_returns_the_request_unchanged() {
    let mut io = H::default();
    let mut dev = BlockDev::<H>::new(Box::new(null(64, 512, 2).delay(1)));
    assert!(matches!(dev.submit(&mut io, Request::read(0, 1, vec![heap(512, 0)], 1)), Submit::Queued));
    assert!(matches!(dev.submit(&mut io, Request::read(1, 1, vec![heap(512, 0)], 2)), Submit::Queued));
    match dev.submit(&mut io, Request::write(5, 2, vec![heap(1024, 0x42)], 3)) {
        Submit::Busy(r) => {
            assert_eq!((r.op, r.sector, r.sectors, r.token), (Op::Write, 5, 2, 3));
            assert_eq!(bytes(&r.segs[0]), vec![0x42; 1024]);
        }
        other => panic!("{other:?}"),
    }
    // a flush on a device without a write cache needs no room
    assert!(matches!(dev.submit(&mut io, Request::flush(4)), Submit::Queued));
    assert_eq!(dev.reap(&mut io).iter().map(|c| c.token).collect::<Vec<_>>(), [4]);
    assert_eq!(dev.reap(&mut io).len(), 2);
    assert!(matches!(dev.submit(&mut io, Request::read(0, 1, vec![heap(512, 0)], 5)), Submit::Queued));
}

#[test]
fn failure_rules_of_the_null_device() {
    let mut io = H::default();
    let mut dev = BlockDev::<H>::new(Box::new(null(64, 512, 8).fail(Match::Seq(1), Status::Io).fail(Match::Sectors(10, 12), Status::Unsupported)));
    dev.submit(&mut io, Request::read(0, 1, vec![heap(512, 7)], 0));
    dev.submit(&mut io, Request::read(0, 1, vec![heap(512, 7)], 1));
    dev.submit(&mut io, Request::write(11, 2, vec![heap(1024, 7)], 2));
    dev.submit(&mut io, Request::write(12, 1, vec![heap(512, 7)], 3));
    let mut got: Vec<_> = dev.reap(&mut io).into_iter().map(|c| (c.token, c.status)).collect();
    got.sort_by_key(|g| g.0);
    assert_eq!(got, [(0, Status::Ok), (1, Status::Io), (2, Status::Unsupported), (3, Status::Ok)]);
}

#[test]
fn a_reap_looks_once_and_hands_each_completion_out_once() {
    let mut io = H::default();
    let mut dev = BlockDev::<H>::new(Box::new(null(64, 512, 4).delay(1)));
    dev.submit(&mut io, Request::read(0, 1, vec![heap(512, 5)], 100));
    dev.submit(&mut io, Request::read(1, 1, vec![heap(512, 5)], 101));
    // two requests may carry the same token: each still gets its own
    // completion
    dev.submit(&mut io, Request::write(2, 1, vec![heap(512, 6)], 100));
    assert_eq!(dev.in_flight(), 3);
    // the device is not done yet: a reap does not wait for it
    assert!(dev.reap(&mut io).is_empty());
    assert_eq!(dev.in_flight(), 3);
    let mut got: Vec<_> = dev.reap(&mut io).into_iter().map(|c| (c.token, c.status, bytes(&c.segs[0])[0])).collect();
    got.sort_by_key(|g| (g.0, g.2));
    assert_eq!(got, [(100, Status::Ok, 0), (100, Status::Ok, 6), (101, Status::Ok, 0)]);
    assert_eq!(dev.in_flight(), 0);
    assert!(dev.reap(&mut io).is_empty(), "exactly once");
}

#[test]
fn giving_up_stops_the_device_and_fails_what_was_in_flight() {
    let mut io = H::default();
    let mut dev = BlockDev::<H>::new(Box::new(null(64, 512, 4).delay(u32::MAX)));
    dev.submit(&mut io, Request::read(0, 1, vec![heap(512, 5)], 1));
    dev.submit(&mut io, Request::write(1, 1, vec![heap(512, 4)], 2));
    // a flush the front end completed itself keeps its status
    dev.submit(&mut io, Request::flush(3));
    let mut failed: Vec<_> = dev.abort(&mut io).into_iter().map(|c| (c.token, c.status, c.segs.len())).collect();
    failed.sort_by_key(|f| f.0);
    assert_eq!(failed, [(1, Status::Io, 1), (2, Status::Io, 1), (3, Status::Ok, 0)], "everything comes back, buffers included");
    assert!(io.logged("request timed out"));
    assert_eq!(dev.in_flight(), 0);
    // the device takes nothing more
    let c = rejected(dev.submit(&mut io, Request::read(0, 1, vec![heap(512, 5)], 3)));
    assert_eq!(c.status, Status::Io);
}

#[test]
fn a_device_without_dma_hands_out_heap_buffers() {
    let mut io = H::default();
    let mut dev = BlockDev::<H>::new(Box::new(null(64, 512, 4)));
    let b = dev.buffer(&mut io, 1024).unwrap();
    assert!(matches!(&b, Buffer::Heap(v) if v.len() == 1024 && v.iter().all(|&x| x == 0)));
    assert!(dev.buffer(&mut io, 4096).is_some());
    assert!(dev.buffer(&mut io, 4097).is_none(), "at most a page");
    // giving a heap buffer back is dropping it
    dev.release(b);
}

/// A device with a volatile write cache that records durability (BL-8):
/// a write is "done" when it completes and durable only once a flush
/// submitted after it completed has completed.
#[derive(Default)]
struct Model {
    pending: Vec<Request>,
    done_writes: BTreeSet<u64>,
    /// per flush token: the writes that had completed when it was submitted
    covers: Vec<(u64, BTreeSet<u64>)>,
    durable: BTreeSet<u64>,
    started: Vec<Op>,
}

struct ModelDisk(Rc<RefCell<Model>>);

impl Backend<H> for ModelDisk {
    fn geometry(&self) -> Geometry {
        Geometry::new(64, 512, false, true).unwrap()
    }
    fn max_in_flight(&self) -> usize {
        8
    }
    fn start(&mut self, _io: &mut H, req: Request) -> Result<(), (Refusal, Request)> {
        let mut m = self.0.borrow_mut();
        m.started.push(req.op);
        if req.op == Op::Flush {
            let covered = m.done_writes.clone();
            m.covers.push((req.token, covered));
        }
        m.pending.push(req);
        Ok(())
    }
    fn reap(&mut self, _io: &mut H) -> Vec<Completion> {
        // one request per poll, oldest first
        let mut m = self.0.borrow_mut();
        if m.pending.is_empty() {
            return vec![];
        }
        let r = m.pending.remove(0);
        match r.op {
            Op::Write => {
                m.done_writes.insert(r.sector);
            }
            Op::Flush => {
                let set = m.covers.iter().find(|(t, _)| *t == r.token).map(|c| c.1.clone()).unwrap_or_default();
                m.durable.extend(set);
            }
            Op::Read => {}
        }
        vec![Completion { token: r.token, status: Status::Ok, segs: r.segs }]
    }
    fn abort(&mut self, _io: &mut H) -> Vec<Completion> {
        vec![]
    }
    fn shutdown(&mut self, _io: &mut H, _q: Option<&Quiesce>) -> Vec<Completion> {
        vec![]
    }
}

#[test]
fn flush_ordering_on_a_cached_device() {
    let mut io = H::default();
    let model = Rc::new(RefCell::new(Model::default()));
    let mut dev = BlockDev::<H>::new(Box::new(ModelDisk(model.clone())));
    // write A completes before the flush is submitted; write B is still in
    // flight when it is
    assert_eq!(run(&mut dev, &mut io, Request::write(1, 1, vec![heap(512, 1)], 1)).status, Status::Ok);
    dev.submit(&mut io, Request::write(2, 1, vec![heap(512, 2)], 2));
    dev.submit(&mut io, Request::flush(3));
    // the device completes one request per reap, oldest first
    assert_eq!(dev.reap(&mut io).iter().map(|c| c.token).collect::<Vec<_>>(), [2]);
    assert_eq!(dev.reap(&mut io).iter().map(|c| (c.token, c.status)).collect::<Vec<_>>(), [(3, Status::Ok)]);
    assert_eq!(model.borrow().started, [Op::Write, Op::Write, Op::Flush], "a cached device gets the flush, in submission order");
    assert_eq!(model.borrow().durable, BTreeSet::from([1]), "B was in flight when the flush was submitted");
    // a flush submitted after B completed covers B
    assert_eq!(run(&mut dev, &mut io, Request::flush(4)).status, Status::Ok);
    assert_eq!(model.borrow().durable, BTreeSet::from([1, 2]));
}

#[test]
fn flush_on_a_device_without_a_cache_skips_the_device() {
    let mut io = H::default();
    let mut dev = BlockDev::<H>::new(Box::new(null(64, 512, 1).fail(Match::Seq(0), Status::Io)));
    // if the flush reached the device it would be sequence 0 and fail
    let c = run(&mut dev, &mut io, Request::flush(1));
    assert_eq!(c.status, Status::Ok);
    let c = run(&mut dev, &mut io, Request::read(0, 1, vec![heap(512, 1)], 2));
    assert_eq!(c.status, Status::Io, "the first request the device saw was the read");
}

/// xorshift, for a repeatable random sequence
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[test]
fn ram_disk_matches_a_model() {
    for (bs, seed) in [(512u32, 1u64), (1024, 2), (4096, 3)] {
        let sectors = 256u64;
        let mut io = H::default();
        let mut dev = BlockDev::<H>::new(Box::new(RamDisk::new(sectors, bs, 4).unwrap()));
        let mut model = vec![0u8; (sectors * SECTOR) as usize];
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ seed);
        let spb = u64::from(bs) / SECTOR;
        let blocks = sectors / spb;
        for step in 0..3000u64 {
            let start = rng.below(blocks);
            let count = 1 + rng.below((blocks - start).min(8));
            let (sector, n) = (start * spb, count * spb);
            // split into one to three segments of whole blocks
            let mut segs_len = Vec::new();
            let mut left = count;
            while left > 0 {
                let take = 1 + rng.below(left);
                segs_len.push((take * u64::from(bs)) as usize);
                left -= take;
            }
            let at = (sector * SECTOR) as usize;
            let len = (n * SECTOR) as usize;
            match rng.below(5) {
                0 | 1 => {
                    let fill = (step % 251) as u8;
                    let segs = segs_len.iter().map(|&l| heap(l, fill)).collect();
                    let c = run(&mut dev, &mut io, Request::write(sector, n, segs, step));
                    assert_eq!(c.status, Status::Ok);
                    model[at..at + len].fill(fill);
                }
                2 => assert_eq!(run(&mut dev, &mut io, Request::flush(step)).status, Status::Ok),
                _ => {
                    let segs = segs_len.iter().map(|&l| heap(l, 0xaa)).collect();
                    let c = run(&mut dev, &mut io, Request::read(sector, n, segs, step));
                    assert_eq!(c.status, Status::Ok);
                    let got: Vec<u8> = c.segs.iter().flat_map(bytes).collect();
                    assert_eq!(got, model[at..at + len], "step {step}");
                }
            }
        }
    }
}

#[test]
fn ram_disk_creation() {
    assert!(RamDisk::new(8, 512, 1).is_some());
    assert!(RamDisk::new(8, 1000, 1).is_none(), "bad block size");
    assert!(RamDisk::new(7, 4096, 1).is_none(), "not whole blocks");
    assert!(RamDisk::new(u64::MAX / 512, 512, 1).is_none(), "too big for the heap");
    let mut io = H::default();
    let mut dev = BlockDev::<H>::new(Box::new(RamDisk::new(8, 512, 1).unwrap()));
    let c = run(&mut dev, &mut io, Request::read(0, 8, vec![heap(4096, 0x11)], 0));
    assert_eq!(bytes(&c.segs[0]), vec![0; 4096], "starts zeroed");
    // a full RAM disk queue reports busy until its completions are reaped
    dev.submit(&mut io, Request::read(0, 1, vec![heap(512, 0)], 1));
    assert!(matches!(dev.submit(&mut io, Request::read(0, 1, vec![heap(512, 0)], 2)), Submit::Busy(_)));
    assert_eq!(dev.reap(&mut io).len(), 1);
}

#[test]
fn registry_names_and_gone_devices() {
    let mut io = H::default();
    let mut reg = Registry::<H>::new();
    let a = reg.register(BlockDev::new(Box::new(null(64, 512, 4).delay(5))));
    let b = reg.register(BlockDev::new(Box::new(RamDisk::new(64, 512, 4).unwrap())));
    assert_eq!((reg.name(a).unwrap(), reg.name(b).unwrap()), ("blk0".into(), "blk1".into()));
    assert_eq!(reg.name(BlockId(9)), None);
    assert!(matches!(reg.submit(&mut io, a, Request::read(0, 1, vec![heap(512, 1)], 1)), Submit::Queued));
    assert!(matches!(reg.submit(&mut io, a, Request::read(1, 1, vec![heap(512, 1)], 2)), Submit::Queued));
    reg.unregister(&mut io, a, None);
    assert!(!reg.is_live(a) && reg.is_live(b));
    // in-flight requests complete with "device gone", buffers back
    let mut gone = reg.reap(&mut io, a);
    gone.sort_by_key(|c| c.token);
    assert_eq!(gone.iter().map(|c| (c.token, c.status, c.segs.len())).collect::<Vec<_>>(), [(1, Status::Gone, 1), (2, Status::Gone, 1)]);
    assert!(reg.reap(&mut io, a).is_empty(), "exactly once");
    // every operation reports gone
    assert_eq!(rejected(reg.submit(&mut io, a, Request::read(0, 1, vec![heap(512, 1)], 3))).status, Status::Gone);
    assert_eq!(rejected(reg.submit(&mut io, a, Request::flush(4))).status, Status::Gone);
    assert!(reg.get(a).is_err());
    assert_eq!(reg.geometry(a), Err(Status::Gone));
    reg.unregister(&mut io, a, None);
    // names are never reused
    let c = reg.register(BlockDev::new(Box::new(null(8, 512, 1))));
    assert_eq!(reg.name(c).unwrap(), "blk2");
    assert_eq!(reg.ids().count(), 3);
    assert!(reg.reap(&mut io, BlockId(9)).is_empty());
    assert!(matches!(reg.submit(&mut io, b, Request::flush(5)), Submit::Queued));
    assert_eq!(reg.reap(&mut io, b).iter().map(|c| (c.token, c.status)).collect::<Vec<_>>(), [(5, Status::Ok)]);
    assert_eq!(reg.get(b).unwrap().geometry().sectors, 64);
    assert_eq!(reg.geometry(b).map(|g| g.sectors), Ok(64));
    assert_eq!(reg.geometry(BlockId(9)), Err(Status::Gone));
}

#[test]
fn unregister_keeps_collected_completions() {
    let mut io = H::default();
    let mut reg = Registry::<H>::new();
    let a = reg.register(BlockDev::new(Box::new(null(64, 512, 4).delay(u32::MAX))));
    let dev = reg.get(a).unwrap();
    // a flush completed by the front end but not yet reaped keeps its status
    dev.submit(&mut io, Request::flush(1));
    dev.submit(&mut io, Request::read(0, 1, vec![heap(512, 1)], 2));
    reg.unregister(&mut io, a, None);
    let mut got: Vec<_> = reg.reap(&mut io, a).into_iter().map(|c| (c.token, c.status)).collect();
    got.sort_by_key(|g| g.0);
    assert_eq!(got, [(1, Status::Ok), (2, Status::Gone)]);
}

/// A backend that loses requests: the front end still completes them once.
struct Lossy;

impl Backend<H> for Lossy {
    fn geometry(&self) -> Geometry {
        geo(8, 512)
    }
    fn max_in_flight(&self) -> usize {
        1
    }
    fn start(&mut self, _io: &mut H, _req: Request) -> Result<(), (Refusal, Request)> {
        Ok(())
    }
    fn reap(&mut self, _io: &mut H) -> Vec<Completion> {
        // a completion for an id the front end never handed out is ignored
        vec![Completion { token: 999, status: Status::Ok, segs: vec![] }]
    }
    fn abort(&mut self, _io: &mut H) -> Vec<Completion> {
        vec![]
    }
    fn shutdown(&mut self, _io: &mut H, _q: Option<&Quiesce>) -> Vec<Completion> {
        vec![]
    }
}

#[test]
fn lost_requests_still_complete_once() {
    let mut io = H::default();
    let mut reg = Registry::<H>::new();
    let a = reg.register(BlockDev::new(Box::new(Lossy)));
    reg.submit(&mut io, a, Request::read(0, 1, vec![heap(512, 1)], 5));
    assert!(reg.reap(&mut io, a).is_empty());
    // giving up on it brings nothing back either
    assert!(reg.get(a).unwrap().abort(&mut io).is_empty());
    reg.unregister(&mut io, a, None);
    let got: Vec<_> = reg.reap(&mut io, a).into_iter().map(|c| (c.token, c.status, c.segs.len())).collect();
    assert!(got.contains(&(5, Status::Gone, 0)));
}

#[test]
fn backend_refusals() {
    struct Refuser(Refusal);
    impl Backend<H> for Refuser {
        fn geometry(&self) -> Geometry {
            geo(8, 512)
        }
        fn max_in_flight(&self) -> usize {
            4
        }
        fn start(&mut self, _io: &mut H, req: Request) -> Result<(), (Refusal, Request)> {
            Err((
                match self.0 {
                    Refusal::Busy => Refusal::Busy,
                    Refusal::Fail(s) => Refusal::Fail(s),
                },
                req,
            ))
        }
        fn reap(&mut self, _io: &mut H) -> Vec<Completion> {
            vec![]
        }
        fn abort(&mut self, _io: &mut H) -> Vec<Completion> {
            vec![]
        }
        fn shutdown(&mut self, _io: &mut H, _q: Option<&Quiesce>) -> Vec<Completion> {
            vec![]
        }
    }
    let mut io = H::default();
    let mut dev = BlockDev::<H>::new(Box::new(Refuser(Refusal::Busy)));
    match dev.submit(&mut io, Request::read(0, 1, vec![heap(512, 1)], 7)) {
        Submit::Busy(r) => assert_eq!(r.token, 7),
        other => panic!("{other:?}"),
    }
    let mut dev = BlockDev::<H>::new(Box::new(Refuser(Refusal::Fail(Status::Unsupported))));
    let c = rejected(dev.submit(&mut io, Request::read(0, 1, vec![heap(512, 1)], 8)));
    assert_eq!((c.token, c.status, c.segs.len()), (8, Status::Unsupported, 1));
    assert_eq!(dev.in_flight(), 0);
}

#[test]
fn heap_buffer_helpers() {
    let mut io = H::default();
    let mut b = Buffer::zeroed(4);
    assert!(!b.is_empty());
    b.put(&mut io, 1, &[1, 2]).unwrap();
    let mut out = [0u8; 4];
    b.get(&io, 0, &mut out).unwrap();
    assert_eq!(out, [0, 1, 2, 0]);
    assert_eq!(b.put(&mut io, 3, &[1, 2]), Err(Status::Io));
    assert_eq!(b.get(&io, usize::MAX, &mut out), Err(Status::Io));
    assert_eq!(Status::from(crate::dev::DevError::Gone), Status::Gone);
    assert_eq!(Status::from(crate::dev::DevError::Unsupported), Status::Unsupported);
    assert_eq!(Status::from(crate::dev::DevError::Timeout), Status::Io);
}
