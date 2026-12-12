// SPDX-License-Identifier: MIT
//! Host tests of the virtio block driver (spec 03, BL-17 to BL-21) against
//! the simulated virtio-mmio device, extended with the standard's block
//! request handling. The driver completes by interrupt: the tests deliver
//! the device's interrupt by hand (`World::irq`), and a request that was
//! not followed by one is never reaped.

use std::cell::RefCell;
use std::rc::Rc;

use super::fakedev::{Ev, FakeDevHal};
use super::virtsim::{Backend as SimBackend, Seen, SimVirtio};
use crate::block::virtio_blk::{self, F_BLK_SIZE, F_FLUSH, F_RO, POOL, S_IOERR, S_OK, S_UNSUPP, T_FLUSH, T_IN, T_OUT, VirtioBlkDriver};
use crate::block::{BlockId, Buffer, Completion, HasBlock, Op, Registry, Request, SECTOR, Status, Submit};
use crate::dev::{DevId, DeviceModel, Env, Identity, Resource, State};
use crate::hal::{IrqSpec, PhysMem, Width};
use crate::irq::{Dispatch, IrqReturn, Line, Table, Trigger};
use crate::mm::{FrameAlloc, PAGE};
use crate::testutil::FakeMem;
use crate::virtio::mmio::{self, MmioDriver};
use crate::virtio::{bit, status};

type H = FakeDevHal;

const SLOT: u64 = 0x0a00_0000;
const RAM: u64 = 0x8000_0000;
const V1: u64 = 1 << 32;
/// The slot's interrupt: shared interrupt 16, rising edge, as QEMU's
/// `virt` machine describes its first virtio-mmio slot.
const IRQ: [u32; 3] = [0, 16, 1];
/// The controller line that is: INTID 32 + 16.
const LINE: Line = Line { number: 48, trigger: Trigger::Edge };

#[derive(Default)]
struct Subsys {
    blk: Registry<H>,
}

impl HasBlock<H> for Subsys {
    fn block(&mut self) -> &mut Registry<H> {
        &mut self.blk
    }
}

/// What the simulated disk saw and how it misbehaves.
#[derive(Default)]
pub(super) struct DiskState {
    pub(super) data: Vec<u8>,
    pub(super) headers: Vec<(u32, u64)>,
    pub(super) flushes: usize,
    pub(super) force_status: Option<u8>,
    pub(super) short: bool,
    /// claim to have written read data without writing it
    pub(super) lie: bool,
}

/// The standard's block request handling, for the simulator.
pub(super) struct Disk(pub(super) Rc<RefCell<DiskState>>);

impl SimBackend for Disk {
    fn handle(&mut self, chain: &[Seen], mem: &mut FakeMem) -> u32 {
        let mut d = self.0.borrow_mut();
        let (hdr, rest) = chain.split_first().unwrap();
        let (status, data) = rest.split_last().unwrap();
        assert_eq!(hdr.len, 16);
        assert!(!hdr.writable && status.writable && status.len == 1);
        let mut h = [0u8; 16];
        mem.read(hdr.addr, &mut h);
        let kind = u32::from_le_bytes(h[0..4].try_into().unwrap());
        assert_eq!(&h[4..8], &[0; 4], "reserved word");
        let sector = u64::from_le_bytes(h[8..16].try_into().unwrap());
        d.headers.push((kind, sector));
        let mut at = (sector * SECTOR) as usize;
        let mut written = 0u32;
        let mut st = S_OK;
        match kind {
            T_IN | T_OUT => {
                for s in data {
                    assert_eq!(s.writable, kind == T_IN, "data direction");
                    let n = s.len as usize;
                    if at + n > d.data.len() {
                        st = S_IOERR;
                        break;
                    }
                    if kind == T_IN {
                        if !d.lie {
                            mem.write(s.addr, &d.data[at..at + n]);
                        }
                        written += s.len;
                    } else {
                        let mut tmp = vec![0u8; n];
                        mem.read(s.addr, &mut tmp);
                        d.data[at..at + n].copy_from_slice(&tmp);
                    }
                    at += n;
                }
            }
            T_FLUSH => {
                assert!(data.is_empty());
                d.flushes += 1;
            }
            _ => st = S_UNSUPP,
        }
        let st = d.force_status.unwrap_or(st);
        mem.write(status.addr, &[st]);
        written += 1;
        if d.short { 0 } else { written }
    }
}

struct World {
    io: H,
    irqs: Table<H>,
    frames: FrameAlloc,
    sub: Subsys,
    model: DeviceModel<H, Subsys>,
    sim: Rc<RefCell<SimVirtio>>,
    disk: Rc<RefCell<DiskState>>,
    slot: DevId,
}

impl World {
    /// A disk of `sectors` sectors offering `features`, with block size
    /// `bs` in its configuration space, on a slot with a queue of up to
    /// `qmax` entries.
    fn new(sectors: u64, features: u64, bs: u32, qmax: u32) -> Self {
        Self::with(sectors, features, bs, qmax, vec![Resource::Window(SLOT, mmio::REGION), Resource::Irq(IrqSpec::new(&IRQ).unwrap())], |_, _| {})
    }

    /// The same, with the slot's resources and a chance to prepare the
    /// machine and the dispatch table before the drivers bind.
    fn with(sectors: u64, features: u64, bs: u32, qmax: u32, resources: Vec<Resource>, prepare: impl FnOnce(&mut H, &mut Table<H>)) -> Self {
        let mut frames = FrameAlloc::new(RAM, RAM + 64 * PAGE);
        frames.add_free(RAM, RAM + 64 * PAGE);
        let disk = Rc::new(RefCell::new(DiskState { data: (0..sectors * SECTOR).map(|i| (i / SECTOR) as u8).collect(), ..Default::default() }));
        let mut sim = SimVirtio::new(2, V1 | features, qmax);
        sim.config[0..8].copy_from_slice(&sectors.to_le_bytes());
        sim.config[20..24].copy_from_slice(&bs.to_le_bytes());
        sim.backend = Box::new(Disk(disk.clone()));
        let sim = Rc::new(RefCell::new(sim));
        let mut io = FakeDevHal::default();
        io.attach(SLOT, mmio::REGION, Box::new(sim.clone()));
        let mut w = World { io, irqs: Table::default(), frames, sub: Subsys::default(), model: DeviceModel::new(), sim, disk, slot: DevId(0) };
        prepare(&mut w.io, &mut w.irqs);
        let (m, mut env) = w.env();
        m.register_driver(&mut env, Box::new(MmioDriver));
        m.register_driver(&mut env, Box::new(VirtioBlkDriver));
        w.slot = m.add_record(&mut env, "/virtio_mmio@a000000".into(), Identity::Compatible(vec![mmio::COMPATIBLE.into()]), resources);
        w
    }
    fn env(&mut self) -> (&mut DeviceModel<H, Subsys>, Env<'_, H, Subsys>) {
        (&mut self.model, Env { io: &mut self.io, frames: &mut self.frames, irqs: &mut self.irqs, subsys: &mut self.sub })
    }
    /// The device's interrupt is delivered: the dispatch table runs the
    /// handler registered for its line.
    fn irq(&mut self) -> Dispatch {
        self.irqs.run(&mut self.io, LINE.number)
    }
    fn blk(&self) -> BlockId {
        BlockId(0)
    }
    /// One request from submission to completion: submit, the device's
    /// interrupt, reap.
    fn run(&mut self, req: Request) -> Completion {
        let id = self.blk();
        match self.sub.blk.submit(&mut self.io, id, req) {
            Submit::Queued => {}
            Submit::Rejected(c) => return c,
            Submit::Busy(r) => panic!("busy: {r:?}"),
        }
        self.irq();
        let mut done = self.sub.blk.reap(&mut self.io, id);
        assert_eq!(done.len(), 1, "one request was in flight");
        done.remove(0)
    }
    fn dma(&mut self, len: usize) -> Buffer {
        let id = self.blk();
        let b = self.sub.blk.get(id).unwrap().buffer(&mut self.io, len).unwrap();
        assert!(matches!(b, Buffer::Dma(_)), "a device that does DMA hands out frames");
        b
    }
    fn dma_bytes(&self, b: &Buffer) -> Vec<u8> {
        let Buffer::Dma(d) = b else { panic!("frame-backed buffer expected") };
        let mut out = vec![0u8; d.len()];
        d.read(&self.io, 0, &mut out).unwrap();
        out
    }
    fn give_back(&mut self, c: Completion) {
        let id = self.blk();
        for s in c.segs {
            self.sub.blk.get(id).unwrap().release(s);
        }
    }
}

#[test]
fn binds_and_reports_geometry() {
    let w = World::new(2048, bit(F_FLUSH), 0, 64);
    let child = w.model.records()[1].id;
    assert_eq!(w.model.bound_driver(child), Some("virtio-blk"));
    assert_eq!(w.sub.blk.ids().count(), 1);
    assert!(w.io.logged("virtio-blk: blk0: 2048 sectors, block size 512, write cache, irq 48 (edge)"));
    // block size, read-only and flush are the only features asked for
    assert_eq!(w.sim.borrow().accepted, V1 | bit(F_FLUSH));
    let mut sub = w.sub;
    let geo = sub.blk.get(BlockId(0)).unwrap().geometry();
    assert_eq!((geo.sectors, geo.block_size, geo.read_only, geo.volatile_cache), (2048, 512, false, true));
}

#[test]
fn negotiated_block_size_and_read_only() {
    let mut w = World::new(64, bit(F_BLK_SIZE) | bit(F_RO) | bit(4), 4096, 64);
    assert_eq!(w.sim.borrow().accepted, V1 | bit(F_BLK_SIZE) | bit(F_RO));
    let geo = w.sub.blk.get(BlockId(0)).unwrap().geometry();
    assert_eq!((geo.block_size, geo.read_only, geo.volatile_cache), (4096, true, false));
    assert!(w.io.logged("block size 4096, read-only"));
    let buf = w.dma(4096);
    let c = w.run(Request::write(0, 8, vec![buf], 1));
    assert_eq!(c.status, Status::ReadOnly);

    // a block size the standard's field allows but this version does not
    let w = World::new(64, bit(F_BLK_SIZE), 8192, 64);
    assert_eq!(w.model.records()[1].state(), State::Unbound);
    assert!(w.io.logged("block size 8192 is not supported"));
    assert_eq!(*w.sim.borrow().status_log.last().unwrap() & status::FAILED, status::FAILED);
    assert_eq!(w.frames.free_frames(), 64);

    // nonsense falls back to 512
    let mut w = World::new(64, bit(F_BLK_SIZE), 1000, 64);
    assert!(w.io.logged("invalid block size 1000; using 512"));
    assert_eq!(w.sub.blk.get(BlockId(0)).unwrap().geometry().block_size, 512);

    // a capacity that is not whole blocks is rounded down
    let mut w = World::new(67, bit(F_BLK_SIZE), 2048, 64);
    assert_eq!(w.sub.blk.get(BlockId(0)).unwrap().geometry().sectors, 64);
}

#[test]
fn header_and_status_layout() {
    let mut w = World::new(64, bit(F_FLUSH), 0, 64);
    let buf = w.dma(1024);
    let c = w.run(Request::read(6, 2, vec![buf], 1));
    assert_eq!(c.status, Status::Ok);
    w.give_back(c);
    let buf = w.dma(512);
    let c = write_one(&mut w, 9, buf);
    w.give_back(c);
    w.run(Request::flush(3));
    assert_eq!(w.disk.borrow().headers, [(T_IN, 6), (T_OUT, 9), (T_FLUSH, 0)]);
    let sim = w.sim.borrow();
    let shape: Vec<Vec<(u32, bool)>> = sim.chains.iter().map(|c| c.iter().map(|s| (s.len, s.writable)).collect()).collect();
    assert_eq!(shape, [vec![(16, false), (1024, true), (1, true)], vec![(16, false), (512, false), (1, true)], vec![(16, false), (1, true)]]);
}

fn write_one(w: &mut World, sector: u64, buf: Buffer) -> Completion {
    let c = w.run(Request::write(sector, 1, vec![buf], 2));
    assert_eq!(c.status, Status::Ok);
    c
}

#[test]
fn read_and_write_data_paths() {
    let mut w = World::new(64, 0, 0, 64);
    let a = w.dma(512);
    let b = w.dma(1024);
    let c = w.run(Request::read(3, 3, vec![a, b], 1));
    assert_eq!(c.status, Status::Ok);
    assert_eq!(w.dma_bytes(&c.segs[0]), vec![3; 512]);
    assert_eq!(w.dma_bytes(&c.segs[1]), [vec![4; 512], vec![5; 512]].concat());
    w.give_back(c);

    let mut buf = w.dma(512);
    if let Buffer::Dma(d) = &mut buf {
        d.write(&mut w.io, 0, &[0xc3; 512]).unwrap();
    }
    let c = write_one(&mut w, 10, buf);
    w.give_back(c);
    assert_eq!(&w.disk.borrow().data[10 * 512..11 * 512], &[0xc3; 512][..]);
    // heap buffers are refused for direct submission (BL-20)
    let id = w.blk();
    match w.sub.blk.submit(&mut w.io, id, Request::read(0, 1, vec![Buffer::Heap(vec![0; 512])], 4)) {
        Submit::Rejected(c) => assert_eq!(c.status, Status::Unsupported),
        other => panic!("{other:?}"),
    }
}

#[test]
fn flush_reaches_the_device_only_when_negotiated() {
    let mut w = World::new(64, bit(F_FLUSH), 0, 64);
    assert_eq!(w.run(Request::flush(1)).status, Status::Ok);
    assert_eq!(w.disk.borrow().flushes, 1);

    let mut w = World::new(64, 0, 0, 64);
    assert_eq!(w.run(Request::flush(1)).status, Status::Ok);
    assert_eq!(w.disk.borrow().flushes, 0);
    assert!(w.sim.borrow().chains.is_empty());
}

#[test]
fn status_byte_mapping() {
    for (byte, want) in [(S_OK, Status::Ok), (S_IOERR, Status::Io), (S_UNSUPP, Status::Unsupported), (7, Status::Io), (0xff, Status::Io)] {
        let mut w = World::new(64, bit(F_FLUSH), 0, 64);
        w.disk.borrow_mut().force_status = Some(byte);
        assert_eq!(w.run(Request::flush(1)).status, want, "status byte {byte}");
        assert_eq!(virtio_blk::map_status(byte), want);
    }
}

#[test]
fn short_completion_is_an_io_error() {
    let mut w = World::new(64, 0, 0, 64);
    w.disk.borrow_mut().short = true;
    let buf = w.dma(512);
    let c = w.run(Request::read(0, 1, vec![buf], 1));
    assert_eq!(c.status, Status::Io);
    assert_eq!(c.segs.len(), 1, "the buffer still comes back");
}

#[test]
fn the_interrupt_is_requested_configured_and_enabled_before_the_device_may_raise_it() {
    let w = World::new(64, 0, 0, 64);
    // one registration, under the device's name, for the line the machine's
    // irq domain made of the specifier
    let id = w.irqs.find("virtio0").unwrap();
    assert_eq!((w.irqs.len(), w.irqs.line(id)), (1, Some(LINE)));
    // the trigger mode comes from the specifier and is programmed before
    // the line is unmasked; the line is unmasked before the device is told
    // the driver is ready, which is when it may start to interrupt
    let at = |want: Ev| w.io.events.iter().position(|e| *e == want).unwrap_or_else(|| panic!("no {want:?}"));
    let driver_ok = w.io.events.iter().position(|e| matches!(e, Ev::Write(a, _, v) if *a == SLOT + 0x70 && v & u64::from(status::DRIVER_OK) != 0)).unwrap();
    assert!(at(Ev::IrqConfig(LINE)) < at(Ev::Irq(LINE.number, true)));
    assert!(at(Ev::Irq(LINE.number, true)) < driver_ok);
}

#[test]
fn nothing_is_reaped_before_the_interrupt() {
    let mut w = World::new(64, 0, 0, 64);
    let id = w.blk();
    let buf = w.dma(512);
    assert!(matches!(w.sub.blk.submit(&mut w.io, id, Request::read(7, 1, vec![buf], 1)), Submit::Queued));
    // the device has finished: the used ring holds the completion and the
    // interrupt status says so
    assert_eq!(w.sim.borrow().interrupt, 1);
    // but nobody looks at the ring uninvited, however often they ask
    let ring_reads = |w: &World| w.io.events.len();
    let before = ring_reads(&w);
    for _ in 0..100 {
        assert!(w.sub.blk.reap(&mut w.io, id).is_empty());
    }
    assert_eq!(ring_reads(&w), before, "no register was touched either");
    // the interrupt: the handler acknowledges at the device, which is what
    // makes a level-triggered line drop, and asks for waiters to be woken
    assert_eq!(w.irq(), Dispatch::Ran(IrqReturn::Wake));
    assert_eq!(w.sim.borrow().interrupt, 0, "acknowledged in the handler");
    let ack = [Ev::Read(SLOT + 0x60, Width::W32), Ev::Write(SLOT + 0x64, Width::W32, 1)];
    assert_eq!(w.io.accesses()[w.io.accesses().len() - 2..], ack, "status read, then acknowledged: all the handler does");
    let done = w.sub.blk.reap(&mut w.io, id);
    assert_eq!(done.iter().map(|c| (c.token, c.status)).collect::<Vec<_>>(), [(1, Status::Ok)]);
    assert_eq!(w.dma_bytes(&done[0].segs[0]), vec![7; 512]);
    // an interrupt that finds no cause is not the device's
    assert_eq!(w.irq(), Dispatch::Ran(IrqReturn::None));
    assert!(w.sub.blk.reap(&mut w.io, id).is_empty());
}

#[test]
fn one_interrupt_may_cover_several_completions() {
    let mut w = World::new(64, 0, 0, 64);
    w.sim.borrow_mut().hold = true;
    let id = w.blk();
    for t in 0..3 {
        let buf = w.dma(512);
        assert!(matches!(w.sub.blk.submit(&mut w.io, id, Request::read(t, 1, vec![buf], t)), Submit::Queued));
    }
    w.sim.borrow_mut().release(&mut w.io.mem);
    assert_eq!(w.irq(), Dispatch::Ran(IrqReturn::Wake));
    let mut got: Vec<_> = w.sub.blk.reap(&mut w.io, id).into_iter().map(|c| (c.token, c.status)).collect();
    got.sort_by_key(|g| g.0);
    assert_eq!(got, [(0, Status::Ok), (1, Status::Ok), (2, Status::Ok)]);
}

#[test]
fn buffers_come_from_the_pool_and_go_back() {
    let mut w = World::new(64, 0, 0, 64);
    let id = w.blk();
    let dev = w.sub.blk.get(id).unwrap();
    assert!(dev.buffer(&mut w.io, PAGE as usize + 1).is_none(), "at most a page");
    let mut held = Vec::new();
    while let Some(b) = dev.buffer(&mut w.io, 512) {
        assert_eq!(b.len(), 512);
        held.push(b);
    }
    assert_eq!(held.len(), POOL);
    // a buffer given back can be handed out again, at any size
    dev.release(held.pop().unwrap());
    assert_eq!(dev.buffer(&mut w.io, PAGE as usize).map(|b| b.len()), Some(PAGE as usize));
    assert!(dev.buffer(&mut w.io, 512).is_none());
}

#[test]
fn a_device_without_a_usable_interrupt_is_not_bound() {
    let window = || Resource::Window(SLOT, mmio::REGION);
    let unbound = |w: &World, why: &str| {
        assert_eq!(w.model.records()[1].state(), State::Unbound, "{why}");
        assert!(w.io.logged(why), "{why}: {:?}", w.io.logs);
        assert_eq!(w.sub.blk.ids().count(), 0);
        assert_eq!(w.frames.free_frames(), 64, "nothing is kept");
        assert_eq!(*w.sim.borrow().status_log.last().unwrap() & status::FAILED, status::FAILED);
    };
    // nothing polls the device, so without an interrupt it cannot be driven
    let w = World::with(64, 0, 0, 64, vec![window()], |_, _| {});
    unbound(&w, "BindFailed(\"no interrupt\")");
    assert!(w.irqs.is_empty());
    // a specifier addressed to another controller than the machine's
    let w = World::with(64, 0, 0, 64, vec![window(), Resource::Irq(IrqSpec::new(&IRQ).unwrap().with_parent(9))], |_, _| {});
    unbound(&w, "Irq(NoDomain)");
    // one the controller's domain cannot make sense of: no trigger type
    let w = World::with(64, 0, 0, 64, vec![window(), Resource::Irq(IrqSpec::new(&[0, 16, 0]).unwrap())], |_, _| {});
    unbound(&w, "Irq(BadTrigger)");
    // a controller that cannot give the line that trigger mode
    let w = World::with(64, 0, 0, 64, vec![window(), Resource::Irq(IrqSpec::new(&IRQ).unwrap())], |io, _| io.refuse_config = true);
    unbound(&w, "Irq(BadTrigger)");
    // a line somebody already has: lines are not shared
    let w = World::with(64, 0, 0, 64, vec![window(), Resource::Irq(IrqSpec::new(&IRQ).unwrap())], |_, irqs| {
        irqs.request(LINE, "other", Box::new(|_| IrqReturn::Handled)).unwrap();
    });
    unbound(&w, "Irq(Busy)");
    assert_eq!((w.irqs.len(), w.irqs.find("virtio0")), (1, None));
}

#[test]
fn in_flight_limit_from_the_queue() {
    assert_eq!(virtio_blk::in_flight_limit(256), 85);
    assert_eq!(virtio_blk::in_flight_limit(8), 2);
    assert_eq!(virtio_blk::in_flight_limit(2), 0);
    let mut w = World::new(64, 0, 0, 8);
    w.sim.borrow_mut().hold = true;
    let id = w.blk();
    let a = w.dma(512);
    let b = w.dma(512);
    let c = w.dma(512);
    assert!(matches!(w.sub.blk.submit(&mut w.io, id, Request::read(0, 1, vec![a], 1)), Submit::Queued));
    assert!(matches!(w.sub.blk.submit(&mut w.io, id, Request::read(1, 1, vec![b], 2)), Submit::Queued));
    assert!(matches!(w.sub.blk.submit(&mut w.io, id, Request::read(2, 1, vec![c], 3)), Submit::Busy(_)));
    w.sim.borrow_mut().release(&mut w.io.mem);
    w.irq();
    let mut done: Vec<_> = w.sub.blk.reap(&mut w.io, id).into_iter().map(|c| (c.token, c.status)).collect();
    done.sort_by_key(|d| d.0);
    assert_eq!(done, [(1, Status::Ok), (2, Status::Ok)]);
}

#[test]
fn queue_too_small_for_a_request() {
    let w = World::new(64, 0, 0, 2);
    assert_eq!(w.model.records()[1].state(), State::Unbound, "a two-entry queue cannot hold one request");
    assert_eq!(*w.sim.borrow().status_log.last().unwrap(), 0, "reset after failing, before the queue frames go back");
    assert_eq!(w.frames.free_frames(), 64);
    // a request with more segments than the queue holds descriptors
    let mut w = World::new(64, 0, 0, 4);
    let segs: Vec<Buffer> = (0..3).map(|_| w.dma(512)).collect();
    let c = w.run(Request::read(0, 3, segs, 1));
    assert_eq!(c.status, Status::Invalid);
}

#[test]
fn giving_up_resets_and_fails_the_device() {
    let mut w = World::new(64, 0, 0, 64);
    w.sim.borrow_mut().hold = true;
    let id = w.blk();
    let a = w.dma(512);
    w.sub.blk.submit(&mut w.io, id, Request::read(0, 1, vec![a], 1));
    let b = w.dma(512);
    w.sub.blk.submit(&mut w.io, id, Request::read(1, 1, vec![b], 2));
    // no interrupt ever comes; the block layer gives up on the device
    let mut failed: Vec<_> = w.sub.blk.get(id).unwrap().abort(&mut w.io).into_iter().map(|c| (c.token, c.status, c.segs.len())).collect();
    failed.sort_by_key(|f| f.0);
    assert_eq!(failed, [(1, Status::Io, 1), (2, Status::Io, 1)], "the buffers come back: the device was reset first");
    assert_eq!(*w.sim.borrow().status_log.last().unwrap(), 0, "the device was reset");
    let d = w.dma(512);
    match w.sub.blk.submit(&mut w.io, id, Request::read(0, 1, vec![d], 3)) {
        Submit::Rejected(c) => assert_eq!(c.status, Status::Io),
        other => panic!("{other:?}"),
    }
    w.irq();
    assert!(w.sub.blk.reap(&mut w.io, id).is_empty());
}

#[test]
fn device_errors_fail_outstanding_requests() {
    let mut w = World::new(64, 0, 0, 64);
    w.sim.borrow_mut().hold = true;
    w.sim.borrow_mut().bogus_head = Some(40);
    let id = w.blk();
    let a = w.dma(512);
    let b = w.dma(512);
    w.sub.blk.submit(&mut w.io, id, Request::read(0, 1, vec![a], 1));
    w.sub.blk.submit(&mut w.io, id, Request::read(1, 1, vec![b], 2));
    w.sim.borrow_mut().release(&mut w.io.mem);
    w.irq();
    let mut got: Vec<_> = w.sub.blk.reap(&mut w.io, id).into_iter().map(|c| (c.token, c.status, c.segs.len())).collect();
    got.sort_by_key(|g| g.0);
    assert_eq!(got, [(1, Status::Io, 1), (2, Status::Io, 1)]);
    assert!(w.io.logged("which is not outstanding"));

    // the device asking for a reset fails new requests
    let mut w = World::new(64, 0, 0, 64);
    w.sim.borrow_mut().status |= status::DEVICE_NEEDS_RESET;
    let a = w.dma(512);
    let c = w.run(Request::read(0, 1, vec![a], 1));
    assert_eq!(c.status, Status::Io);
}

#[test]
fn unbind_completes_in_flight_requests_as_gone() {
    let mut w = World::new(64, 0, 0, 64);
    w.sim.borrow_mut().hold = true;
    let id = w.blk();
    let a = w.dma(512);
    w.sub.blk.submit(&mut w.io, id, Request::read(0, 1, vec![a], 1));
    let slot = w.slot;
    let (m, mut env) = w.env();
    m.unbind(&mut env, slot).unwrap();
    assert!(!w.sub.blk.is_live(id));
    // the line was masked and the handler taken out of the dispatch table
    assert!(w.io.events.contains(&Ev::Irq(LINE.number, false)));
    assert!(w.irqs.is_empty());
    assert_eq!(w.irq(), Dispatch::Unowned);
    let got = w.sub.blk.reap(&mut w.io, id);
    assert_eq!(got.iter().map(|c| (c.token, c.status)).collect::<Vec<_>>(), [(1, Status::Gone)]);
    assert_eq!(*w.sim.borrow().status_log.last().unwrap(), 0);
    assert_eq!(w.frames.free_frames(), 64, "queue, slot and pool frames all released");
    match w.sub.blk.submit(&mut w.io, id, Request::flush(2)) {
        Submit::Rejected(c) => assert_eq!(c.status, Status::Gone),
        other => panic!("{other:?}"),
    }
    // the buffer handle that came back is dead with its binding
    if let Some(Buffer::Dma(d)) = got.into_iter().next().unwrap().segs.pop() {
        assert!(!d.is_live());
    }
}

#[test]
fn header_encoding() {
    let h = virtio_blk::header(Op::Write, 0x0102_0304_0506_0708);
    assert_eq!(h[0..4], T_OUT.to_le_bytes());
    assert_eq!(h[8..16], 0x0102_0304_0506_0708u64.to_le_bytes());
    assert_eq!(virtio_blk::header(Op::Flush, 99)[8..16], [0; 8]);
    assert_eq!(virtio_blk::header(Op::Read, 1)[0..4], T_IN.to_le_bytes());
}
