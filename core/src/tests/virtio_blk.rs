// SPDX-License-Identifier: MIT
//! Host tests of the virtio block driver (spec 03, BL-17 to BL-21) against
//! the simulated virtio-mmio device, extended with the standard's block
//! request handling.

use std::cell::RefCell;
use std::rc::Rc;

use super::fakedev::FakeDevHal;
use super::virtsim::{Backend as SimBackend, Seen, SimVirtio};
use crate::block::virtio_blk::{self, F_BLK_SIZE, F_FLUSH, F_RO, POOL, S_IOERR, S_OK, S_UNSUPP, T_FLUSH, T_IN, T_OUT, VirtioBlkDriver};
use crate::block::{BlockId, Buffer, Completion, HasBlock, Op, Registry, Request, SECTOR, Status, Submit};
use crate::dev::{DevId, DeviceModel, Env, Identity, Resource, State};
use crate::hal::{IrqSpec, PhysMem};
use crate::mm::{FrameAlloc, PAGE};
use crate::testutil::FakeMem;
use crate::virtio::mmio::{self, MmioDriver};
use crate::virtio::{bit, status};

type H = FakeDevHal;

const SLOT: u64 = 0x0a00_0000;
const RAM: u64 = 0x8000_0000;
const V1: u64 = 1 << 32;
const T: u64 = 1_000_000_000;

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
struct DiskState {
    data: Vec<u8>,
    headers: Vec<(u32, u64)>,
    flushes: usize,
    force_status: Option<u8>,
    short: bool,
}

/// The standard's block request handling, for the simulator.
struct Disk(Rc<RefCell<DiskState>>);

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
                        mem.write(s.addr, &d.data[at..at + n]);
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
        let mut w = World { io, frames, sub: Subsys::default(), model: DeviceModel::new(), sim, disk, slot: DevId(0) };
        let (m, mut env) = w.env();
        m.register_driver(&mut env, Box::new(MmioDriver));
        m.register_driver(&mut env, Box::new(VirtioBlkDriver));
        let irq = IrqSpec::new(&[0, 16, 1]).unwrap();
        w.slot = m.add_record(
            &mut env,
            "/virtio_mmio@a000000".into(),
            Identity::Compatible(vec![mmio::COMPATIBLE.into()]),
            vec![Resource::Window(SLOT, mmio::REGION), Resource::Irq(irq)],
        );
        w
    }
    fn env(&mut self) -> (&mut DeviceModel<H, Subsys>, Env<'_, H, Subsys>) {
        (&mut self.model, Env { io: &mut self.io, frames: &mut self.frames, subsys: &mut self.sub })
    }
    fn blk(&self) -> BlockId {
        BlockId(0)
    }
    fn sync(&mut self, req: Request) -> Completion {
        let id = self.blk();
        self.sub.blk.sync(&mut self.io, id, req, T)
    }
    fn dma(&mut self, len: usize) -> Buffer {
        let id = self.blk();
        let mut b = self.sub.blk.get(id).unwrap().alloc_buffer().unwrap();
        b.set_len(len).unwrap();
        Buffer::Dma(b)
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
            if let Buffer::Dma(d) = s {
                self.sub.blk.get(id).unwrap().free_buffer(d);
            }
        }
    }
}

#[test]
fn binds_and_reports_geometry() {
    let w = World::new(2048, bit(F_FLUSH), 0, 64);
    let child = w.model.records()[1].id;
    assert_eq!(w.model.bound_driver(child), Some("virtio-blk"));
    assert_eq!(w.sub.blk.ids().count(), 1);
    assert!(w.io.logged("virtio-blk: blk0: 2048 sectors, block size 512, write cache"));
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
    let c = w.sync(Request::write(0, 8, vec![buf], 1));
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
    let c = w.sync(Request::read(6, 2, vec![buf], 1));
    assert_eq!(c.status, Status::Ok);
    w.give_back(c);
    let buf = w.dma(512);
    let c = w_sync_write(&mut w, 9, buf);
    w.give_back(c);
    w.sync(Request::flush(3));
    assert_eq!(w.disk.borrow().headers, [(T_IN, 6), (T_OUT, 9), (T_FLUSH, 0)]);
    let sim = w.sim.borrow();
    let shape: Vec<Vec<(u32, bool)>> = sim.chains.iter().map(|c| c.iter().map(|s| (s.len, s.writable)).collect()).collect();
    assert_eq!(shape, [vec![(16, false), (1024, true), (1, true)], vec![(16, false), (512, false), (1, true)], vec![(16, false), (1, true)]]);
}

fn w_sync_write(w: &mut World, sector: u64, buf: Buffer) -> Completion {
    let c = w.sync(Request::write(sector, 1, vec![buf], 2));
    assert_eq!(c.status, Status::Ok);
    c
}

#[test]
fn read_and_write_data_paths() {
    let mut w = World::new(64, 0, 0, 64);
    let a = w.dma(512);
    let b = w.dma(1024);
    let c = w.sync(Request::read(3, 3, vec![a, b], 1));
    assert_eq!(c.status, Status::Ok);
    assert_eq!(w.dma_bytes(&c.segs[0]), vec![3; 512]);
    assert_eq!(w.dma_bytes(&c.segs[1]), [vec![4; 512], vec![5; 512]].concat());
    w.give_back(c);

    let mut buf = w.dma(512);
    if let Buffer::Dma(d) = &mut buf {
        d.write(&mut w.io, 0, &[0xc3; 512]).unwrap();
    }
    let c = w_sync_write(&mut w, 10, buf);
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
    assert_eq!(w.sync(Request::flush(1)).status, Status::Ok);
    assert_eq!(w.disk.borrow().flushes, 1);

    let mut w = World::new(64, 0, 0, 64);
    assert_eq!(w.sync(Request::flush(1)).status, Status::Ok);
    assert_eq!(w.disk.borrow().flushes, 0);
    assert!(w.sim.borrow().chains.is_empty());
}

#[test]
fn status_byte_mapping() {
    for (byte, want) in [(S_OK, Status::Ok), (S_IOERR, Status::Io), (S_UNSUPP, Status::Unsupported), (7, Status::Io), (0xff, Status::Io)] {
        let mut w = World::new(64, bit(F_FLUSH), 0, 64);
        w.disk.borrow_mut().force_status = Some(byte);
        assert_eq!(w.sync(Request::flush(1)).status, want, "status byte {byte}");
        assert_eq!(virtio_blk::map_status(byte), want);
    }
}

#[test]
fn short_completion_is_an_io_error() {
    let mut w = World::new(64, 0, 0, 64);
    w.disk.borrow_mut().short = true;
    let buf = w.dma(512);
    let c = w.sync(Request::read(0, 1, vec![buf], 1));
    assert_eq!(c.status, Status::Io);
    assert_eq!(c.segs.len(), 1, "the buffer still comes back");
}

#[test]
fn heap_buffers_are_bounced() {
    let mut w = World::new(64, 0, 0, 64);
    // 3.5 pages across two segments
    let segs = vec![Buffer::Heap(vec![0; 3 * PAGE as usize]), Buffer::Heap(vec![0; 2048])];
    let c = w.sync(Request::read(8, 28, segs, 1));
    assert_eq!(c.status, Status::Ok);
    let got: Vec<u8> = c.segs.iter().flat_map(|s| if let Buffer::Heap(v) = s { v.clone() } else { vec![] }).collect();
    let want: Vec<u8> = (8 * 512..36 * 512).map(|i| (i / 512) as u8).collect();
    assert_eq!(got, want);

    let c = w.sync(Request::write(40, 5, vec![Buffer::Heap(vec![0x77; 5 * 512])], 2));
    assert_eq!(c.status, Status::Ok);
    assert_eq!(&w.disk.borrow().data[40 * 512..45 * 512], &[0x77; 5 * 512][..]);
    // each piece of a bounced request fits one frame
    assert!(w.sim.borrow().chains.iter().all(|c| c[1].len as u64 <= PAGE));
    // every bounce buffer went back
    let id = w.blk();
    let dev = w.sub.blk.get(id).unwrap();
    let mut n = 0;
    while let Some(b) = dev.alloc_buffer() {
        n += 1;
        std::mem::forget(b);
    }
    assert_eq!(n, POOL);

    // invalid requests are refused before any copying
    let c = w.sync(Request::read(63, 2, vec![Buffer::Heap(vec![0; 1024])], 3));
    assert_eq!(c.status, Status::OutOfRange);
    // a failing piece stops the request
    let mut w = World::new(64, 0, 0, 64);
    w.disk.borrow_mut().force_status = Some(S_IOERR);
    let c = w.sync(Request::write(0, 16, vec![Buffer::Heap(vec![1; 8192])], 4));
    assert_eq!(c.status, Status::Io);
    assert_eq!(w.sim.borrow().chains.len(), 1);
}

#[test]
fn bounce_without_spare_buffers_fails() {
    let mut w = World::new(64, 0, 0, 64);
    let id = w.blk();
    let dev = w.sub.blk.get(id).unwrap();
    let mut held = Vec::new();
    while let Some(b) = dev.alloc_buffer() {
        held.push(b);
    }
    let c = w.sync(Request::read(0, 1, vec![Buffer::Heap(vec![0; 512])], 1));
    assert_eq!(c.status, Status::Io);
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
    let mut done: Vec<_> = w.sub.blk.poll(&mut w.io, id).into_iter().map(|c| (c.token, c.status)).collect();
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
    let c = w.sync(Request::read(0, 3, segs, 1));
    assert_eq!(c.status, Status::Invalid);
}

#[test]
fn timeout_resets_and_fails_the_device() {
    let mut w = World::new(64, 0, 0, 64);
    w.sim.borrow_mut().hold = true;
    let id = w.blk();
    let a = w.dma(512);
    w.sub.blk.submit(&mut w.io, id, Request::read(0, 1, vec![a], 1));
    let b = w.dma(512);
    let c = w.sub.blk.sync(&mut w.io, id, Request::read(1, 1, vec![b], 2), 100_000);
    assert_eq!((c.token, c.status, c.segs.len()), (2, Status::Io, 1));
    assert_eq!(*w.sim.borrow().status_log.last().unwrap(), 0, "the device was reset");
    assert_eq!(w.sub.blk.poll(&mut w.io, id).iter().map(|c| (c.token, c.status)).collect::<Vec<_>>(), [(1, Status::Io)]);
    let d = w.dma(512);
    match w.sub.blk.submit(&mut w.io, id, Request::read(0, 1, vec![d], 3)) {
        Submit::Rejected(c) => assert_eq!(c.status, Status::Io),
        other => panic!("{other:?}"),
    }
    assert!(w.sub.blk.poll(&mut w.io, id).is_empty());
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
    let mut got: Vec<_> = w.sub.blk.poll(&mut w.io, id).into_iter().map(|c| (c.token, c.status, c.segs.len())).collect();
    got.sort_by_key(|g| g.0);
    assert_eq!(got, [(1, Status::Io, 1), (2, Status::Io, 1)]);
    assert!(w.io.logged("which is not outstanding"));

    // the device asking for a reset fails new requests
    let mut w = World::new(64, 0, 0, 64);
    w.sim.borrow_mut().status |= status::DEVICE_NEEDS_RESET;
    let a = w.dma(512);
    let c = w.sync(Request::read(0, 1, vec![a], 1));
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
    let got = w.sub.blk.poll(&mut w.io, id);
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
