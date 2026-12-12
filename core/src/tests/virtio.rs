// SPDX-License-Identifier: MIT
//! Host tests of the virtio-mmio transport and split queues (spec 02)
//! against the simulated device.

use std::cell::RefCell;
use std::rc::Rc;

use super::fakedev::{Ev, FakeDevHal};
use super::virtsim::{Backend, Seen, SimVirtio};
use crate::dev::{BindCx, Bound, DevError, DevId, DevResult, DeviceModel, Driver, Env, Id, Identity, IrqHandle, Released, Resource, State, UnbindCx};
use crate::hal::{Barrier, IrqSpec, PhysMem, Width};
use crate::irq::{Dispatch, IrqReturn, Line, Table, Trigger};
use crate::mm::{FrameAlloc, PAGE};
use crate::testutil::FakeMem;
use crate::virtio::mmio::{self, MmioDriver, Notice, Transport};
use crate::virtio::queue::{Chain, DESC_NEXT, DESC_WRITE};
use crate::virtio::{SplitQueue, bit, feature, status};

type H = FakeDevHal;
type Q = SplitQueue<u64>;

const SLOT: u64 = 0x0a00_0000;
const LEN: u64 = 0x200;
const RAM: u64 = 0x8000_0000;
/// The line of the slot's interrupt (shared interrupt 16, rising edge).
const LINE: Line = Line { number: 48, trigger: Trigger::Edge };

#[derive(Default)]
struct Slots {
    transport: Option<Transport>,
    queue: Option<Q>,
    irq: Option<(IrqHandle, Notice)>,
    gone: Vec<(u64, u64)>,
    error: Option<DevError>,
}

type BindFn = dyn Fn(&mut BindCx<'_, H, Slots>) -> DevResult<()>;

/// A device-type driver whose bind runs a closure; it stores what it set up
/// in the subsystem slots, and on unbind resets the device and completes
/// every outstanding request as gone (VM-19).
struct TypeDriver {
    ids: &'static [Id],
    bind: Box<BindFn>,
}

struct TypeBound;

impl Driver<H, Slots> for TypeDriver {
    fn name(&self) -> &'static str {
        "test-type"
    }
    fn ids(&self) -> &'static [Id] {
        self.ids
    }
    fn bind(&self, cx: &mut BindCx<'_, H, Slots>) -> DevResult<Box<dyn Bound<H, Slots>>> {
        match (self.bind)(cx) {
            Ok(()) => Ok(Box::new(TypeBound)),
            Err(e) => {
                cx.subsys().error = Some(e);
                Err(e)
            }
        }
    }
}

impl Bound<H, Slots> for TypeBound {
    fn unbind(&mut self, cx: &mut UnbindCx<'_, H, Slots>) -> DevResult<()> {
        let (io, s, q) = cx.parts();
        if let Some(t) = s.transport.as_mut() {
            t.stop(io, Some(q))?;
        }
        if let Some(queue) = s.queue.as_mut() {
            for (token, payload) in queue.drain_after_reset() {
                s.gone.push((token, payload));
            }
        }
        Ok(())
    }
}

/// The usual bind: initialise with `wanted`, set up queue 0, driver OK.
fn standard(wanted: u64, window: fn(&mut BindCx<'_, H, Slots>) -> DevResult<crate::dev::RegWindow>) -> Box<BindFn> {
    Box::new(move |cx| {
        let win = window(cx)?;
        let mut t = Transport::init(win, cx.io(), wanted)?;
        let q = match t.queue::<H, Slots, u64>(cx, 0) {
            Ok(q) => q,
            Err(e) => {
                t.fail(cx.io());
                return Err(e);
            }
        };
        // the device's interrupt, where the record has one: requested and
        // unmasked before the device is told the driver is ready
        let irq = match cx.record().resources.iter().position(|r| matches!(r, Resource::Irq(_))) {
            Some(res) => {
                let (irq, notice) = t.interrupt(cx, res, "virtio-test")?;
                irq.set_enabled(cx.io(), true)?;
                Some((irq, notice))
            }
            None => None,
        };
        t.ready(cx.io())?;
        let s = cx.subsys();
        s.transport = Some(t);
        s.queue = Some(q);
        s.irq = irq;
        Ok(())
    })
}

struct World {
    io: H,
    irqs: Table<H>,
    frames: FrameAlloc,
    slots: Slots,
    model: DeviceModel<H, Slots>,
    sim: Rc<RefCell<SimVirtio>>,
}

impl World {
    fn new(sim: SimVirtio) -> Self {
        let mut frames = FrameAlloc::new(RAM, RAM + 64 * PAGE);
        frames.add_free(RAM, RAM + 64 * PAGE);
        let sim = Rc::new(RefCell::new(sim));
        let mut io = FakeDevHal::default();
        io.attach(SLOT, LEN, Box::new(sim.clone()));
        World { io, irqs: Table::default(), frames, slots: Slots::default(), model: DeviceModel::new(), sim }
    }
    fn env(&mut self) -> (&mut DeviceModel<H, Slots>, Env<'_, H, Slots>) {
        (&mut self.model, Env { io: &mut self.io, frames: &mut self.frames, irqs: &mut self.irqs, subsys: &mut self.slots })
    }
    fn register(&mut self, d: Box<dyn Driver<H, Slots>>) {
        let (m, mut env) = self.env();
        m.register_driver(&mut env, d);
    }
    fn add_slot(&mut self, compat: &str) -> DevId {
        let (m, mut env) = self.env();
        let irq = IrqSpec::new(&[0, 16, 1]).unwrap();
        m.add_record(&mut env, "/virtio_mmio@a000000".into(), Identity::Compatible(vec![compat.into()]), vec![Resource::Window(SLOT, LEN), Resource::Irq(irq)])
    }
    fn unbind(&mut self, id: DevId) -> DevResult<()> {
        let (m, mut env) = self.env();
        m.unbind(&mut env, id)
    }
    /// A device-type driver bound straight to the slot (no transport
    /// driver), with the standard bind.
    fn direct(sim: SimVirtio, wanted: u64) -> (Self, DevId) {
        let mut w = World::new(sim);
        w.register(Box::new(TypeDriver { ids: &[Id::Compatible("test,virtio")], bind: standard(wanted, |cx| cx.window(0)) }));
        let id = w.add_slot("test,virtio");
        (w, id)
    }
    fn queue(&mut self) -> (&mut H, &mut Q) {
        (&mut self.io, self.slots.queue.as_mut().unwrap())
    }
    fn release(&mut self) {
        self.sim.borrow_mut().release(&mut self.io.mem);
    }
}

const V1: u64 = 1 << 32;

fn rd(chain: &[(u64, u32)]) -> Vec<Chain> {
    chain.iter().map(|&(addr, len)| Chain { addr, len, writable: false }).collect()
}

// --- discovery and identification (VM-1, VM-3, VM-4) ---

#[test]
fn transport_driver_creates_child_records() {
    let mut w = World::new(SimVirtio::new(2, V1, 64));
    w.register(Box::new(MmioDriver));
    w.register(Box::new(TypeDriver { ids: &[Id::Virtio(2)], bind: standard(0, |cx| cx.delegated(0)) }));
    let slot = w.add_slot(mmio::COMPATIBLE);
    assert_eq!(w.model.bound_driver(slot), Some("virtio-mmio"));
    let child = w.model.records()[1].id;
    let rec = w.model.record(child).unwrap();
    assert_eq!(rec.identity, Identity::Virtio(2));
    assert_eq!(rec.parent, Some(slot));
    assert_eq!(rec.name, "/virtio_mmio@a000000/virtio");
    assert!(matches!(rec.resources[0], Resource::Delegated(ref d) if d.base() == SLOT && d.len() == LEN));
    assert!(matches!(rec.resources[1], Resource::Irq(_)));
    assert_eq!(w.model.bound_driver(child), Some("test-type"));
    assert_eq!(w.sim.borrow().status, status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK | status::DRIVER_OK);

    // unbinding the transport unbinds the virtio device first (VM-4)
    w.unbind(slot).unwrap();
    assert_eq!(w.model.record(child).unwrap().state(), State::Detached);
    assert_eq!(w.model.record(slot).unwrap().state(), State::Unbound);
    assert_eq!(w.sim.borrow().status, 0);
    assert!(w.slots.queue.as_mut().unwrap().drain_after_reset().is_empty());
}

#[test]
fn empty_slot_binds_without_a_device() {
    let mut w = World::new(SimVirtio::new(0, V1, 64));
    w.register(Box::new(MmioDriver));
    let slot = w.add_slot(mmio::COMPATIBLE);
    assert_eq!(w.model.bound_driver(slot), Some("virtio-mmio"));
    assert_eq!(w.model.records().len(), 1, "no virtio record for an empty slot");
    // the transport version of an empty slot does not matter (QEMU's are
    // legacy unless told otherwise): there is nothing to drive, and nothing
    // to complain about
    let mut legacy = SimVirtio::new(0, V1, 64);
    legacy.version = 1;
    let mut w = World::new(legacy);
    w.register(Box::new(MmioDriver));
    let slot = w.add_slot(mmio::COMPATIBLE);
    assert_eq!(w.model.bound_driver(slot), Some("virtio-mmio"));
    assert!(w.io.logs.is_empty(), "{:?}", w.io.logs);
}

#[test]
fn legacy_and_foreign_devices_are_refused() {
    let mut legacy = SimVirtio::new(2, V1, 64);
    legacy.version = 1;
    let mut w = World::new(legacy);
    w.register(Box::new(MmioDriver));
    let slot = w.add_slot(mmio::COMPATIBLE);
    assert_eq!(w.model.record(slot).unwrap().state(), State::Unbound);
    assert!(w.io.logged("transport version 1 is not supported"));
    assert_eq!(w.model.records().len(), 1);
    assert_eq!(w.model.last_release(), [Released::Window(SLOT)]);

    let mut foreign = SimVirtio::new(2, V1, 64);
    foreign.magic = 0x1234_5678;
    let mut w = World::new(foreign);
    w.register(Box::new(MmioDriver));
    let slot = w.add_slot(mmio::COMPATIBLE);
    assert_eq!(w.model.record(slot).unwrap().state(), State::Unbound);
    assert!(w.io.logged("not a virtio-mmio device"));

    // a device-type driver refuses the legacy transport too
    let mut legacy = SimVirtio::new(2, V1, 64);
    legacy.version = 1;
    let (w, _) = World::direct(legacy, 0);
    assert_eq!(w.slots.error, Some(DevError::Unsupported));
    assert!(w.sim.borrow().status_log.is_empty(), "nothing written to a legacy device");
}

#[test]
fn slot_without_registers_is_refused() {
    let mut w = World::new(SimVirtio::new(2, V1, 64));
    w.register(Box::new(MmioDriver));
    let (m, mut env) = w.env();
    let id = m.add_record(&mut env, "odd".into(), Identity::Compatible(vec![mmio::COMPATIBLE.into()]), vec![]);
    assert_eq!(w.model.record(id).unwrap().state(), State::Unbound);
    assert!(w.io.logged("no register range"));
}

// --- initialisation and features (steps 1-6, VM-5, VM-6) ---

#[test]
fn initialisation_sequence() {
    let offered = V1 | bit(5) | bit(9) | bit(feature::RING_INDIRECT_DESC) | bit(feature::RING_EVENT_IDX) | bit(feature::RING_PACKED);
    let wanted = bit(5) | bit(6) | bit(feature::RING_INDIRECT_DESC) | bit(feature::RING_PACKED);
    let (w, id) = World::direct(SimVirtio::new(2, offered, 64), wanted);
    assert_eq!(w.model.record(id).unwrap().state(), State::Bound);
    let sim = w.sim.borrow();
    let (a, d, f, ok) = (status::ACKNOWLEDGE, status::DRIVER, status::FEATURES_OK, status::DRIVER_OK);
    assert_eq!(sim.status_log, [0, a, a | d, a | d | f, a | d | f | ok]);
    // only what was both offered and implemented, plus the modern feature
    assert_eq!(sim.accepted, V1 | bit(5));
    let t = w.slots.transport.as_ref().unwrap();
    assert_eq!(t.features(), V1 | bit(5));
    assert!(t.has(5) && !t.has(9));
    assert_eq!(t.window().base(), SLOT);
}

#[test]
fn queue_is_set_up_before_driver_ok() {
    let (w, _) = World::direct(SimVirtio::new(2, V1, 64), 0);
    let ev = w.io.accesses();
    let pos = |pred: &dyn Fn(&Ev) -> bool| ev.iter().position(pred).unwrap();
    let ready = pos(&|e| *e == Ev::Write(SLOT + 0x44, Width::W32, 1));
    let ok = pos(&|e| matches!(*e, Ev::Write(a, _, v) if a == SLOT + 0x70 && v & u64::from(status::DRIVER_OK) != 0));
    let feat = pos(&|e| matches!(*e, Ev::Write(a, _, v) if a == SLOT + 0x70 && v & u64::from(status::FEATURES_OK) != 0));
    assert!(feat < ready && ready < ok);
}

#[test]
fn device_without_modern_feature_fails() {
    let (w, id) = World::direct(SimVirtio::new(2, bit(5), 64), bit(5));
    assert_eq!(w.model.record(id).unwrap().state(), State::Unbound);
    assert_eq!(w.slots.error, Some(DevError::Unsupported));
    assert_eq!(*w.sim.borrow().status_log.last().unwrap() & status::FAILED, status::FAILED);
    assert!(w.io.logged("modern-device feature"));
}

#[test]
fn refused_features_fail_with_failed_bit() {
    let mut sim = SimVirtio::new(2, V1 | bit(5), 64);
    sim.refuse_features = true;
    let (w, id) = World::direct(sim, bit(5));
    assert_eq!(w.model.record(id).unwrap().state(), State::Unbound);
    assert_eq!(w.slots.error, Some(DevError::Refused));
    let sim = w.sim.borrow();
    let last = *sim.status_log.last().unwrap();
    assert_eq!(last & status::FAILED, status::FAILED);
    assert_eq!(last & status::DRIVER_OK, 0);
    assert!(sim.status & status::FEATURES_OK == 0);
    assert!(w.io.logged("refused features"));
}

#[test]
fn failure_after_queue_setup_resets_before_release() {
    let mut w = World::new(SimVirtio::new(2, V1, 64));
    w.register(Box::new(TypeDriver {
        ids: &[Id::Compatible("test,virtio")],
        bind: Box::new(|cx| {
            let win = cx.window(0)?;
            let mut t = Transport::init(win, cx.io(), 0)?;
            let _q = t.queue::<H, Slots, u64>(cx, 0)?;
            // the second queue does not exist
            match t.queue::<H, Slots, u64>(cx, 1) {
                Ok(_) => Ok(()),
                Err(e) => {
                    t.fail(cx.io());
                    Err(e)
                }
            }
        }),
    }));
    let id = w.add_slot("test,virtio");
    assert_eq!(w.model.record(id).unwrap().state(), State::Unbound);
    assert_eq!(w.slots.error, Some(DevError::Unsupported));
    let log = w.sim.borrow().status_log.clone();
    let n = log.len();
    assert_eq!(log[n - 2] & status::FAILED, status::FAILED);
    assert_eq!(log[n - 1], 0, "reset after the failure bit, before the frames go back");
    let rel = w.model.last_release();
    assert_eq!(rel.iter().filter(|r| matches!(r, Released::Dma(_))).count(), 3);
    assert_eq!(w.frames.free_frames(), 64);
}

#[test]
fn reset_that_never_completes_times_out() {
    let mut sim = SimVirtio::new(2, V1, 64);
    sim.status = status::ACKNOWLEDGE;
    sim.reset_lag = u32::MAX;
    let (w, _) = World::direct(sim, 0);
    assert_eq!(w.slots.error, Some(DevError::Timeout));

    let mut sim = SimVirtio::new(2, V1, 64);
    sim.status = status::ACKNOWLEDGE;
    sim.reset_lag = 3;
    let (w, id) = World::direct(sim, 0);
    assert_eq!(w.model.record(id).unwrap().state(), State::Bound);
}

// --- configuration space (VM-8, VM-9) ---

#[test]
fn config_reads_by_width_and_little_endian() {
    let mut sim = SimVirtio::new(2, V1, 64);
    sim.config[0..8].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
    sim.config[20..24].copy_from_slice(&4096u32.to_le_bytes());
    sim.config[30] = 0xab;
    sim.config[32..34].copy_from_slice(&0x1234u16.to_le_bytes());
    let (mut w, _) = World::direct(sim, 0);
    let t = w.slots.transport.take().unwrap();
    w.io.events.clear();
    assert_eq!(t.config(&mut w.io, 0, Width::W64).unwrap(), 0x1122_3344_5566_7788);
    // the 64-bit field was read as two 32-bit halves, low first
    let reads: Vec<_> = w.io.accesses().into_iter().filter(|e| matches!(e, Ev::Read(a, _) if *a >= SLOT + 0x100)).collect();
    assert_eq!(reads, [Ev::Read(SLOT + 0x100, Width::W32), Ev::Read(SLOT + 0x104, Width::W32)]);
    assert_eq!(t.config(&mut w.io, 20, Width::W32).unwrap(), 4096);
    assert_eq!(t.config(&mut w.io, 30, Width::W8).unwrap(), 0xab);
    assert_eq!(t.config(&mut w.io, 32, Width::W16).unwrap(), 0x1234);
    assert_eq!(t.config(&mut w.io, u64::MAX, Width::W8), Err(DevError::OutOfRange));
}

#[test]
fn config_generation_retry() {
    let mut sim = SimVirtio::new(2, V1, 64);
    sim.config[0] = 7;
    let (mut w, _) = World::direct(sim, 0);
    let t = w.slots.transport.take().unwrap();
    w.sim.borrow_mut().config_churn = 2;
    w.sim.borrow_mut().generation_reads = 0;
    let v = t.config_consistent(&mut w.io, |io, c| Ok((c.field(io, 0, Width::W8)?, c.field(io, 1, Width::W8)?))).unwrap();
    assert_eq!(v, (7, 0));
    // the first attempt saw the counter move under it; the second was
    // consistent
    assert_eq!(w.sim.borrow().generation_reads, 4);

    w.sim.borrow_mut().config_churn = u32::MAX;
    assert_eq!(t.config(&mut w.io, 0, Width::W8), Err(DevError::Io));
    assert!(w.io.logged("configuration kept changing"));
}

// --- queues (VM-10 to VM-16) ---

#[test]
fn queue_sizing_and_placement() {
    for (max, size) in [(1024, 256), (256, 256), (100, 64), (1, 1)] {
        let (w, _) = World::direct(SimVirtio::new(2, V1, max), 0);
        let q = w.slots.queue.as_ref().unwrap();
        assert_eq!(q.size(), size);
        assert_eq!(q.free_descriptors(), size as usize);
        let sim = w.sim.borrow();
        let sq = &sim.queues[0];
        assert_eq!(sq.num, u32::from(size));
        assert_eq!(sq.ready, 1);
        let areas = [sq.desc, sq.driver, sq.device];
        assert!(areas.iter().all(|a| a % PAGE == 0 && (RAM..RAM + 64 * PAGE).contains(a)), "each area at a frame start");
        assert!(areas[0] != areas[1] && areas[1] != areas[2] && areas[0] != areas[2]);
    }
    let (w, _) = World::direct(SimVirtio::new(2, V1, 0), 0);
    assert_eq!(w.slots.error, Some(DevError::Unsupported));
    assert_eq!(w.frames.free_frames(), 64);
}

#[test]
fn queue_already_ready_is_refused() {
    // a queue the device reports as already in use is not set up again
    let mut sim = SimVirtio::new(2, V1, 8);
    sim.queues.push(Default::default());
    let mut w = World::new(sim);
    w.register(Box::new(TypeDriver {
        ids: &[Id::Compatible("test,virtio")],
        bind: Box::new(|cx| {
            let win = cx.window(0)?;
            let mut t = Transport::init(win.clone(), cx.io(), 0)?;
            win.set::<mmio::QueueSel, H>(cx.io(), 1)?;
            win.set::<mmio::QueueReady, H>(cx.io(), 1)?;
            t.queue::<H, Slots, u64>(cx, 1).map(|_| ())
        }),
    }));
    w.add_slot("test,virtio");
    assert_eq!(w.slots.error, Some(DevError::BadState));
}

#[test]
fn chains_reach_the_device_in_order() {
    let (mut w, _) = World::direct(SimVirtio::new(2, V1, 8), 0);
    let chain =
        [Chain { addr: 0x1000, len: 16, writable: false }, Chain { addr: 0x2000, len: 512, writable: false }, Chain { addr: 0x3000, len: 1, writable: true }];
    let (io, q) = w.queue();
    let head = q.submit(io, &chain, 42, 7).unwrap();
    let sim = w.sim.borrow();
    assert_eq!(sim.order_violations, 0);
    assert_eq!(sim.chains[0], chain.iter().map(|c| Seen { addr: c.addr, len: c.len, writable: c.writable }).collect::<Vec<_>>());
    // raw descriptor flags as the standard lays them out
    let desc = sim.queues[0].desc;
    let mut raw = [0u8; 16];
    w.io.mem.read(desc + 16 * u64::from(head), &mut raw);
    assert_eq!(u16::from_le_bytes([raw[12], raw[13]]), DESC_NEXT);
    let last = u16::from_le_bytes([raw[14], raw[15]]);
    w.io.mem.read(desc + 16 * u64::from(last), &mut raw);
    let last = u16::from_le_bytes([raw[14], raw[15]]);
    w.io.mem.read(desc + 16 * u64::from(last), &mut raw);
    assert_eq!(u16::from_le_bytes([raw[12], raw[13]]), DESC_WRITE);
    assert_eq!(sim.notifies, 1);
    drop(sim);
    let (io, q) = w.queue();
    let done = q.reap(io).unwrap();
    assert_eq!(done.len(), 1);
    assert_eq!((done[0].token, done[0].payload, done[0].written), (42, 7, 0));
}

#[test]
fn bad_chains_change_nothing() {
    let (mut w, _) = World::direct(SimVirtio::new(2, V1, 4), 0);
    w.sim.borrow_mut().hold = true;
    let (io, q) = w.queue();
    let before = (io.events.len(), q.free_descriptors());
    let misordered = [Chain { addr: 0x1000, len: 1, writable: true }, Chain { addr: 0x2000, len: 1, writable: false }];
    assert_eq!(q.submit(io, &misordered, 1, 10).unwrap_err(), (DevError::BadState, 10));
    assert_eq!(q.submit(io, &[], 1, 11).unwrap_err(), (DevError::BadState, 11));
    assert_eq!(q.submit(io, &rd(&[(0, 1); 5]), 1, 12).unwrap_err(), (DevError::TooLarge, 12));
    // each attempt read the status register (VM-7) and nothing else
    assert_eq!(io.events.len(), before.0 + 3);
    assert_eq!(q.free_descriptors(), before.1);

    q.submit(io, &rd(&[(0x1000, 1); 3]), 1, 20).unwrap();
    io.start_trace();
    let free = q.free_descriptors();
    assert_eq!(q.submit(io, &rd(&[(0x1000, 1); 2]), 2, 21).unwrap_err(), (DevError::QueueFull, 21));
    let trace = io.take_trace();
    assert_eq!(trace, [Ev::Read(SLOT + 0x70, Width::W32)], "a full queue writes nothing");
    assert_eq!(q.free_descriptors(), free);
    q.submit(io, &rd(&[(0x1000, 1)]), 3, 22).unwrap();
    assert_eq!(q.outstanding(), 2);
    assert_eq!(w.sim.borrow().chains.len(), 2);
}

#[test]
fn barrier_order_on_submit_and_reap() {
    let (mut w, _) = World::direct(SimVirtio::new(2, V1, 8), 0);
    let (desc, avail, used) = {
        let s = w.sim.borrow();
        (s.queues[0].desc, s.queues[0].driver, s.queues[0].device)
    };
    w.sim.borrow_mut().hold = true;
    let (io, q) = w.queue();
    io.start_trace();
    q.submit(io, &rd(&[(0x1000, 4), (0x2000, 4)]), 1, 1).unwrap();
    let t: Vec<Ev> = io.take_trace().into_iter().filter(|e| !matches!(e, Ev::MemRead(..))).collect();
    // VM-13: descriptors, ring slot, write barrier, index, full barrier,
    // notify (the device's own reads of the rings are left out)
    let i = |e: &Ev| t.iter().position(|x| x == e).unwrap();
    let d0 = t.iter().position(|e| matches!(*e, Ev::MemWrite(a, 16) if (desc..desc + PAGE).contains(&a))).unwrap();
    let slot = i(&Ev::MemWrite(avail + 4, 2));
    let wb = i(&Ev::Barrier(Barrier::Write));
    let idx = i(&Ev::MemWrite(avail + 2, 2));
    let fb = i(&Ev::Barrier(Barrier::Full));
    let notify = i(&Ev::Write(SLOT + 0x50, Width::W32, 0));
    assert!(d0 < slot && slot < wb && wb < idx && idx < fb && fb < notify, "{t:?}");
    assert_eq!(t.iter().filter(|e| matches!(e, Ev::MemWrite(_, 16))).count(), 2);

    w.release();
    let (io, q) = w.queue();
    io.start_trace();
    assert_eq!(q.reap(io).unwrap().len(), 1);
    let t = io.take_trace();
    // VM-14: device index, read barrier, then the entries
    let i = |e: &Ev| t.iter().position(|x| x == e).unwrap();
    assert!(i(&Ev::MemRead(used + 2, 2)) < i(&Ev::Barrier(Barrier::Read)));
    assert!(i(&Ev::Barrier(Barrier::Read)) < i(&Ev::MemRead(used + 4, 8)));
}

#[test]
fn out_of_order_completions_and_tokens() {
    let (mut w, _) = World::direct(SimVirtio::new(2, V1, 8), 0);
    w.sim.borrow_mut().hold = true;
    let (io, q) = w.queue();
    for t in 0..4u64 {
        q.submit(io, &rd(&[(0x1000 * (t + 1), 8)]), 100 + t, t).unwrap();
    }
    assert_eq!(q.free_descriptors(), 4);
    assert!(q.reap(io).unwrap().is_empty());
    w.release();
    let (io, q) = w.queue();
    let done = q.reap(io).unwrap();
    let got: Vec<_> = done.iter().map(|d| (d.token, d.payload)).collect();
    assert_eq!(got, [(103, 3), (102, 2), (101, 1), (100, 0)]);
    assert_eq!(q.free_descriptors(), 8);
    assert_eq!(q.outstanding(), 0);
}

#[test]
fn index_wraps_after_many_requests() {
    let (mut w, _) = World::direct(SimVirtio::new(2, V1, 4), 0);
    let (io, q) = w.queue();
    let n = 70_000u64;
    for t in 0..n {
        q.submit(io, &rd(&[(0x1000, 4), (0x2000, 4)]), t, t).unwrap();
        let done = q.reap(io).unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].token, t);
    }
    assert_eq!(q.free_descriptors(), 4);
    let sim = w.sim.borrow();
    let mut idx = [0u8; 2];
    w.io.mem.read(sim.queues[0].driver + 2, &mut idx);
    assert_eq!(u16::from_le_bytes(idx), (n % 65_536) as u16);
    assert_eq!(sim.chains.len() as u64, n);
}

#[test]
fn bogus_completion_breaks_the_queue() {
    let (mut w, _) = World::direct(SimVirtio::new(2, V1, 8), 0);
    w.sim.borrow_mut().bogus_head = Some(5);
    let (io, q) = w.queue();
    q.submit(io, &rd(&[(0x1000, 4)]), 1, 1).unwrap();
    assert!(q.reap(io).unwrap().is_empty());
    assert!(q.is_broken());
    assert!(io.logged("completion names descriptor 5, which is not outstanding"));
    assert_eq!(q.reap(io).unwrap_err(), DevError::Io);
    assert_eq!(q.submit(io, &rd(&[(0x1000, 4)]), 2, 2).unwrap_err(), (DevError::Io, 2));

    // a device index running ahead of the queue is a device error too
    let (mut w, _) = World::direct(SimVirtio::new(2, V1, 8), 0);
    let used = w.sim.borrow().queues[0].device;
    w.io.mem.write(used + 2, &100u16.to_le_bytes());
    let (io, q) = w.queue();
    assert!(q.reap(io).unwrap().is_empty());
    assert!(q.is_broken());
    assert!(io.logged("ran 100 entries ahead"));
}

#[test]
fn needs_reset_breaks_the_device() {
    let (mut w, _) = World::direct(SimVirtio::new(2, V1, 8), 0);
    w.sim.borrow_mut().status |= status::DEVICE_NEEDS_RESET;
    let (io, q) = w.queue();
    assert_eq!(q.submit(io, &rd(&[(0x1000, 4)]), 1, 1).unwrap_err(), (DevError::Io, 1));
    assert!(q.is_broken());
    assert!(io.logged("device needs a reset"));

    // seen after a poll: the completions collected are still returned
    let (mut w, _) = World::direct(SimVirtio::new(2, V1, 8), 0);
    let (io, q) = w.queue();
    q.submit(io, &rd(&[(0x1000, 4)]), 1, 1).unwrap();
    w.sim.borrow_mut().status |= status::DEVICE_NEEDS_RESET;
    let (io, q) = w.queue();
    assert_eq!(q.reap(io).unwrap().len(), 1);
    assert!(q.is_broken());
    // the driver resets the device and fails what is left (VM-7)
    w.sim.borrow_mut().hold = true;
    let t = w.slots.transport.as_mut().unwrap();
    t.stop(&mut w.io, None).unwrap();
    assert!(w.slots.queue.as_mut().unwrap().drain_after_reset().is_empty());
}

#[test]
fn the_interrupt_handler_acknowledges_and_leaves_a_notice() {
    let (mut w, id) = World::direct(SimVirtio::new(2, V1, 8), 0);
    let (irq, notice) = w.slots.irq.clone().unwrap();
    assert_eq!((irq.line(), w.irqs.find("virtio-test")), (LINE, Some(irq.id())));
    // nothing happened yet: no notice, and an interrupt is not the device's
    assert_eq!(notice.take(), 0);
    assert_eq!(w.irqs.run(&mut w.io, LINE.number), Dispatch::Ran(IrqReturn::None));
    assert_eq!(notice.take(), 0);
    // the device uses a buffer and raises its interrupt
    w.sim.borrow_mut().hold = true;
    let (io, q) = w.queue();
    q.submit(io, &rd(&[(0x1000, 4)]), 1, 1).unwrap();
    q.submit(io, &rd(&[(0x2000, 4)]), 2, 2).unwrap();
    w.release();
    assert_eq!(w.sim.borrow().interrupt, mmio::INT_USED_RING);
    // the handler reads the status, acknowledges it (the device drops its
    // line) and asks for waiters to be woken; it does not touch the queue
    let before = w.io.accesses().len();
    assert_eq!(w.irqs.run(&mut w.io, LINE.number), Dispatch::Ran(IrqReturn::Wake));
    assert_eq!(w.io.accesses()[before..], [Ev::Read(SLOT + 0x60, Width::W32), Ev::Write(SLOT + 0x64, Width::W32, 1)]);
    assert_eq!(w.sim.borrow().interrupt, 0);
    // a configuration change is a cause too; causes add up until taken
    w.sim.borrow_mut().interrupt = mmio::INT_CONFIG;
    assert_eq!(w.irqs.run(&mut w.io, LINE.number), Dispatch::Ran(IrqReturn::Wake));
    assert_eq!(notice.take(), mmio::INT_USED_RING | mmio::INT_CONFIG);
    assert_eq!(notice.take(), 0, "taken once");
    // the waiter, told there is news, reads the ring once and finds both
    let (io, q) = w.queue();
    assert_eq!(q.reap(io).unwrap().iter().map(|d| d.token).collect::<Vec<_>>(), [2, 1]);
    // once the binding ends the handler is gone; a copy of its window kept
    // anywhere would be dead anyway
    w.unbind(id).unwrap();
    assert!(w.irqs.is_empty());
    assert_eq!(*w.io.events.iter().rfind(|e| matches!(e, Ev::Irq(..))).unwrap(), Ev::Irq(LINE.number, false));
}

#[test]
fn unbind_with_requests_outstanding() {
    let (mut w, id) = World::direct(SimVirtio::new(2, V1, 8), 0);
    w.sim.borrow_mut().hold = true;
    let (io, q) = w.queue();
    q.submit(io, &rd(&[(0x1000, 4)]), 7, 70).unwrap();
    q.submit(io, &rd(&[(0x2000, 4), (0x3000, 1)]), 8, 80).unwrap();
    w.unbind(id).unwrap();
    let mut gone = w.slots.gone.clone();
    gone.sort();
    assert_eq!(gone, [(7, 70), (8, 80)]);
    // the device was reset before the queue frames went back (VM-19)
    assert_eq!(*w.sim.borrow().status_log.last().unwrap(), 0);
    assert_eq!(w.model.last_release().iter().filter(|r| matches!(r, Released::Dma(_))).count(), 3);
    assert_eq!(w.frames.free_frames(), 64);
    // the queue's handles are dead now
    let (io, q) = w.queue();
    assert_eq!(q.submit(io, &rd(&[(0x1000, 4)]), 9, 90).unwrap_err(), (DevError::Gone, 90));
}

#[test]
fn interrupt_status_is_acknowledged() {
    let (mut w, _) = World::direct(SimVirtio::new(2, V1, 8), 0);
    let (io, q) = w.queue();
    q.submit(io, &rd(&[(0x1000, 4)]), 1, 1).unwrap();
    let win = w.slots.transport.as_ref().unwrap().window().clone();
    assert_eq!(mmio::ack_interrupt(&win, &mut w.io).unwrap(), 1);
    assert_eq!(w.sim.borrow().interrupt, 0);
    assert_eq!(mmio::ack_interrupt(&win, &mut w.io).unwrap(), 0);
}

/// A backend that echoes how many bytes it was asked to write.
struct Echo;

impl Backend for Echo {
    fn handle(&mut self, chain: &[Seen], mem: &mut FakeMem) -> u32 {
        let mut n = 0;
        for s in chain.iter().filter(|s| s.writable) {
            mem.write(s.addr, &vec![0x5a; s.len as usize]);
            n += s.len;
        }
        n
    }
}

#[test]
fn written_byte_counts_come_back() {
    let (mut w, _) = World::direct(SimVirtio::new(2, V1, 8), 0);
    w.sim.borrow_mut().backend = Box::new(Echo);
    let (io, q) = w.queue();
    q.submit(io, &[Chain { addr: 0x1000, len: 4, writable: false }, Chain { addr: 0x5000, len: 3, writable: true }], 1, 1).unwrap();
    let done = q.reap(io).unwrap();
    assert_eq!(done[0].written, 3);
    let mut b = [0u8; 3];
    w.io.mem.read(0x5000, &mut b);
    assert_eq!(b, [0x5a; 3]);
}
