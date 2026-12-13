// SPDX-License-Identifier: MIT
//! Host tests of the driver model (spec 01) and the typed registers
//! (spec 04, part C) against the fake device HAL.

use std::cell::RefCell;
use std::rc::Rc;

use super::fakedev::{Ev, FakeDevHal};
use crate::dev::platform::{self, Node};
use crate::dev::regs::RegValue;
use crate::dev::{
    BindCx, Bound, DevError, DevId, DevResult, DeviceModel, DmaBuf, Driver, Env, Id, Identity, IrqHandle, RegWindow, Released, Resource, State, UnbindCx,
};
use crate::fdt::build::{Node as DtNode, blob};
use crate::hal::{Barrier, DevIo, IrqSpec, PhysMem, Width};
use crate::irq::{Dispatch, IrqError, IrqReturn, Line, Table, Trigger};
use crate::mm::{FrameAlloc, PAGE};

/// Subsystems for the tests: a place where a driver can stash handles, and a
/// record of what drivers saw.
#[derive(Default)]
struct Stash {
    windows: Vec<RegWindow>,
    irqs: Vec<IrqHandle>,
    seen: Vec<String>,
}

type H = FakeDevHal;
type BindFn = dyn Fn(&mut BindCx<'_, H, Stash>) -> DevResult<Box<dyn Bound<H, Stash>>>;

struct TestDriver {
    name: &'static str,
    ids: &'static [Id],
    bind: Box<BindFn>,
}

impl Driver<H, Stash> for TestDriver {
    fn name(&self) -> &'static str {
        self.name
    }
    fn ids(&self) -> &'static [Id] {
        self.ids
    }
    fn bind(&self, cx: &mut BindCx<'_, H, Stash>) -> DevResult<Box<dyn Bound<H, Stash>>> {
        let line = format!("bind {} {}", self.name, cx.record().name);
        cx.subsys().seen.push(line);
        (self.bind)(cx)
    }
}

type UnbindFn = dyn FnMut(&mut UnbindCx<'_, H, Stash>) -> DevResult<()>;

struct TestBound(Box<UnbindFn>);

impl Bound<H, Stash> for TestBound {
    fn unbind(&mut self, cx: &mut UnbindCx<'_, H, Stash>) -> DevResult<()> {
        (self.0)(cx)
    }
}

fn plain() -> Box<dyn Bound<H, Stash>> {
    Box::new(TestBound(Box::new(|_| Ok(()))))
}

fn driver(
    name: &'static str,
    ids: &'static [Id],
    bind: impl Fn(&mut BindCx<'_, H, Stash>) -> DevResult<Box<dyn Bound<H, Stash>>> + 'static,
) -> Box<dyn Driver<H, Stash>> {
    Box::new(TestDriver { name, ids, bind: Box::new(bind) })
}

struct World {
    io: H,
    irqs: Table<H>,
    frames: FrameAlloc,
    stash: Stash,
    model: DeviceModel<H, Stash>,
}

impl World {
    fn new(windows: &[(u64, u64)]) -> Self {
        let mut frames = FrameAlloc::new(0x8000_0000, 0x8000_0000 + 64 * PAGE);
        frames.add_free(0x8000_0000, 0x8000_0000 + 64 * PAGE);
        World { io: FakeDevHal::with_windows(windows), irqs: Table::default(), frames, stash: Stash::default(), model: DeviceModel::new() }
    }
    fn env(&mut self) -> (&mut DeviceModel<H, Stash>, Env<'_, H, Stash>) {
        (&mut self.model, Env { io: &mut self.io, frames: &mut self.frames, irqs: &mut self.irqs, subsys: &mut self.stash })
    }
    fn add(&mut self, name: &str, compat: &[&str], resources: Vec<Resource>) -> DevId {
        let (m, mut env) = self.env();
        m.add_record(&mut env, name.into(), Identity::Compatible(compat.iter().map(ToString::to_string).collect()), resources)
    }
    fn register(&mut self, d: Box<dyn Driver<H, Stash>>) {
        let (m, mut env) = self.env();
        m.register_driver(&mut env, d);
    }
    fn unbind(&mut self, id: DevId) -> DevResult<()> {
        let (m, mut env) = self.env();
        m.unbind(&mut env, id)
    }
    fn state(&self, id: DevId) -> State {
        self.model.record(id).unwrap().state()
    }
}

fn be(cells: &[u32]) -> Vec<u8> {
    cells.iter().flat_map(|c| c.to_be_bytes()).collect()
}

fn leaf<'a>(name: &'a str, props: Vec<(&'a str, Vec<u8>)>) -> DtNode<'a> {
    DtNode { name, props, children: Vec::new() }
}

/// A tree shaped like QEMU's `virt` machine, plus malformed and unusual
/// nodes.
fn virt_like() -> Vec<u8> {
    let mmio = |base: u32, irq: u32| vec![("compatible", b"virtio,mmio\0".to_vec()), ("reg", be(&[0, base, 0, 0x200])), ("interrupts", be(&[0, irq, 1]))];
    let mut disabled = mmio(0x0a00_0400, 18);
    disabled.push(("status", b"disabled\0".to_vec()));
    let mut okay = mmio(0x0a00_0600, 19);
    okay.push(("status", b"okay\0".to_vec()));
    blob(&DtNode {
        name: "",
        props: vec![("#address-cells", be(&[2])), ("#size-cells", be(&[2])), ("interrupt-parent", be(&[1])), ("compatible", b"linux,dummy-virt\0".to_vec())],
        children: vec![
            leaf(
                "intc@8000000",
                vec![
                    ("compatible", b"arm,cortex-a15-gic\0".to_vec()),
                    ("reg", be(&[0, 0x0800_0000, 0, 0x1_0000, 0, 0x0801_0000, 0, 0x1_0000])),
                    ("#interrupt-cells", be(&[3])),
                    ("interrupt-controller", Vec::new()),
                    ("phandle", be(&[1])),
                ],
            ),
            leaf("memory@40000000", vec![("device_type", b"memory\0".to_vec()), ("reg", be(&[0, 0x4000_0000, 0, 0x2000_0000]))]),
            leaf(
                "pl011@9000000",
                vec![("compatible", b"arm,pl011\0arm,primecell\0".to_vec()), ("reg", be(&[0, 0x0900_0000, 0, 0x1000])), ("interrupts", be(&[0, 1, 4]))],
            ),
            leaf("virtio_mmio@a000000", mmio(0x0a00_0000, 16)),
            leaf("virtio_mmio@a000200", mmio(0x0a00_0200, 17)),
            leaf("virtio_mmio@a000400", disabled),
            leaf("virtio_mmio@a000600", okay),
            DtNode {
                name: "cpus",
                props: vec![("#address-cells", be(&[1])), ("#size-cells", be(&[0]))],
                children: vec![leaf("cpu@0", vec![("compatible", b"arm,cortex-a72\0".to_vec()), ("reg", be(&[0]))])],
            },
            DtNode {
                name: "platform-bus@c000000",
                props: vec![
                    ("compatible", b"qemu,platform\0simple-bus\0".to_vec()),
                    ("#address-cells", be(&[1])),
                    ("#size-cells", be(&[1])),
                    ("ranges", be(&[0, 0, 0x0c00_0000, 0x0200_0000])),
                ],
                children: vec![leaf("dev@1000", vec![("compatible", b"test,child\0".to_vec()), ("reg", be(&[0x1000, 0x100]))])],
            },
            DtNode {
                name: "opaque-bus",
                props: vec![("#address-cells", be(&[1])), ("#size-cells", be(&[1]))],
                children: vec![leaf("hidden@0", vec![("compatible", b"test,hidden\0".to_vec()), ("reg", be(&[0, 0x10]))])],
            },
            leaf("bad-reg", vec![("compatible", b"test,bad\0".to_vec()), ("reg", be(&[0, 0x0b00_0000, 0]))]),
            leaf("in-ram", vec![("compatible", b"test,ram\0".to_vec()), ("reg", be(&[0, 0x4100_0000, 0, 0x1000]))]),
            leaf("overlap", vec![("compatible", b"test,overlap\0".to_vec()), ("reg", be(&[0, 0x0900_0800, 0, 0x1000]))]),
            leaf("wraps", vec![("compatible", b"test,wrap\0".to_vec()), ("reg", be(&[0xffff_ffff, 0xffff_f000, 0, 0x2000]))]),
            leaf("bad-irq", vec![("compatible", b"test,irq\0".to_vec()), ("reg", be(&[0, 0x0b10_0000, 0, 0x100])), ("interrupts", be(&[0, 1]))]),
            leaf("bad-compat", vec![("compatible", vec![0xff, 0]), ("reg", be(&[0, 0x0b20_0000, 0, 0x100]))]),
        ],
    })
}

#[test]
fn discovery_from_a_generated_device_tree() {
    let dtb = virt_like();
    let mut warnings = Vec::new();
    let nodes = platform::discover(&dtb, &[(0x4000_0000, 0x6000_0000)], &mut |p, w| warnings.push(format!("{p}: {w}"))).unwrap();
    let paths: Vec<&str> = nodes.iter().map(|n| n.path.as_str()).collect();
    assert_eq!(
        paths,
        ["/intc@8000000", "/pl011@9000000", "/virtio_mmio@a000000", "/virtio_mmio@a000200", "/virtio_mmio@a000600", "/platform-bus@c000000/dev@1000"]
    );
    // every interrupt is addressed to the controller (phandle 1)
    let gic = IrqSpec::new(&[0, 1, 4]).unwrap().with_parent(1);
    assert_eq!(
        nodes[1],
        Node {
            path: "/pl011@9000000".into(),
            compatible: vec!["arm,pl011".into(), "arm,primecell".into()],
            resources: vec![Resource::Window(0x0900_0000, 0x1000), Resource::Irq(gic)]
        }
    );
    assert_eq!(nodes[0].resources, [Resource::Window(0x0800_0000, 0x1_0000), Resource::Window(0x0801_0000, 0x1_0000)]);
    assert_eq!(nodes[2].resources[1], Resource::Irq(IrqSpec::new(&[0, 16, 1]).unwrap().with_parent(1)));
    // translated through the parent bus's ranges
    assert_eq!(nodes[5].resources, [Resource::Window(0x0c00_1000, 0x100)]);
    assert_eq!(
        warnings,
        [
            "/bad-reg: reg does not match #address-cells and #size-cells",
            "/in-ram: register range overlaps RAM",
            "/overlap: register range overlaps another device",
            "/wraps: register range is empty or wraps around",
            "/bad-irq: interrupts does not match #interrupt-cells",
            "/bad-compat: bad compatible property",
        ]
    );
    assert_eq!(platform::discover(b"junk", &[], &mut |_, _| {}), None);
}

#[test]
fn discovered_records_are_created_and_numbered_per_bus() {
    let mut w = World::new(&[]);
    let nodes = platform::discover(&virt_like(), &[(0x4000_0000, 0x6000_0000)], &mut |_, _| {}).unwrap();
    let ids = {
        let (m, mut env) = w.env();
        platform::add_records(m, &mut env, nodes)
    };
    assert_eq!(ids.len(), 6);
    let r = w.model.record(ids[3]).unwrap();
    assert_eq!((r.bus_index, r.state(), r.parent, r.bus()), (3, State::Unbound, None, crate::dev::Bus::Platform));
    assert_eq!(w.model.records().len(), 6);
    // nothing matched, nothing logged
    assert!(w.io.logs.is_empty());
}

static PL011: &[Id] = &[Id::Compatible("arm,pl011")];
static PRIMECELL: &[Id] = &[Id::Compatible("arm,primecell")];

#[test]
fn matching_prefers_the_most_specific_identity_then_registration_order() {
    let mut w = World::new(&[]);
    w.register(driver("generic", PRIMECELL, |_| Ok(plain())));
    w.register(driver("first", PL011, |_| Err(DevError::BindFailed("no"))));
    w.register(driver("second", PL011, |_| Ok(plain())));
    let id = w.add("uart", &["arm,pl011", "arm,primecell"], vec![]);
    assert_eq!(w.stash.seen, ["bind first uart", "bind second uart"]);
    assert_eq!(w.model.bound_driver(id), Some("second"));
    assert!(w.io.logged("driver first failed to bind: BindFailed(\"no\")"));
    // a record that only the generic identity matches
    let other = w.add("other", &["vendor,thing", "arm,primecell"], vec![]);
    assert_eq!(w.model.bound_driver(other), Some("generic"));
    // a driver of another bus never matches a platform record
    static VIRTIO: &[Id] = &[Id::Virtio(2)];
    w.register(driver("virtio", VIRTIO, |_| Ok(plain())));
    let lone = w.add("lone", &["nobody,home"], vec![]);
    assert_eq!(w.state(lone), State::Unbound);
    let (m, mut env) = w.env();
    assert_eq!(m.probe(&mut env, lone), Err(DevError::NoDriver));
    assert_eq!(m.probe(&mut env, id), Err(DevError::BadState));
    assert_eq!(m.probe(&mut env, DevId(99)), Err(DevError::OutOfRange));
}

#[test]
fn a_late_driver_binds_unbound_records_and_failures_stay_unbound() {
    let mut w = World::new(&[]);
    let a = w.add("a", &["arm,pl011"], vec![]);
    let b = w.add("b", &["arm,pl011"], vec![]);
    w.register(driver("picky", PL011, |cx| if cx.record().name == "a" { Ok(plain()) } else { Err(DevError::Unsupported) }));
    assert_eq!((w.state(a), w.state(b)), (State::Bound, State::Unbound));
    assert!(w.io.logged("device b: driver picky failed to bind: Unsupported"));
    // registering another driver tries only that driver on the unbound record
    w.register(driver("fallback", PRIMECELL, |_| Ok(plain())));
    assert_eq!(w.state(b), State::Unbound);
    w.register(driver("also", PL011, |_| Ok(plain())));
    assert_eq!(w.model.bound_driver(b), Some("also"));
    assert_eq!(w.stash.seen, ["bind picky a", "bind picky b", "bind also b"]);
}

const WIN: (u64, u64) = (0x0900_0000, 0x1000);
/// The line the fake machine's irq domain makes of the UART's specifier
/// (shared interrupt 1, active high level).
const UART_LINE: Line = Line { number: 33, trigger: Trigger::Level };

fn uart(w: &mut World) -> DevId {
    let irq = IrqSpec::new(&[0, 1, 4]).unwrap();
    w.add("uart", &["arm,pl011"], vec![Resource::Window(WIN.0, WIN.1), Resource::Irq(irq)])
}

#[test]
fn a_failed_bind_releases_everything_in_reverse_order() {
    let mut w = World::new(&[WIN]);
    let free = w.frames.free_frames();
    let kept: Rc<RefCell<Option<(RegWindow, DmaBuf)>>> = Rc::default();
    let k = kept.clone();
    w.register(driver("leaky", PL011, move |cx| {
        let win = cx.window(0)?;
        let dma = cx.dma(512)?;
        cx.request_irq(1, "leaky", Box::new(|_| IrqReturn::Handled))?;
        win.write(cx.io(), 0, Width::W32, 1)?;
        *k.borrow_mut() = Some((win, dma));
        Err(DevError::BindFailed("late failure"))
    }));
    let id = uart(&mut w);
    assert_eq!(w.state(id), State::Unbound);
    let r = w.model.last_release();
    let Released::Dma(pa) = r[1] else { panic!("{r:?}") };
    assert_eq!(r, [Released::IrqOff(UART_LINE.number), Released::Dma(pa), Released::Window(WIN.0)]);
    assert_eq!(w.frames.free_frames(), free);
    assert!(w.irqs.is_empty(), "the handler of the failed attempt is out of the dispatch table");
    // the handles from the failed attempt are dead
    let (win, dma) = kept.borrow_mut().take().unwrap();
    let before = w.io.events.len();
    assert_eq!(win.read(&mut w.io, 0, Width::W32), Err(DevError::Gone));
    assert_eq!(dma.read(&w.io, 0, &mut [0; 4]), Err(DevError::Gone));
    assert_eq!(w.io.events.len(), before, "a dead handle touches nothing");
    // and the window can be granted again
    w.register(driver("good", PL011, |cx| {
        cx.window(0)?;
        Ok(plain())
    }));
    assert_eq!(w.state(id), State::Bound);
}

struct Handles {
    win: RegWindow,
    dma: DmaBuf,
    irq: IrqHandle,
}

#[test]
fn unbind_cuts_off_handles_quiesces_then_releases() {
    let mut w = World::new(&[WIN]);
    let log: Rc<RefCell<Vec<String>>> = Rc::default();
    let l = log.clone();
    w.register(driver("uart", PL011, move |cx| {
        let h = Handles { win: cx.window(0)?, dma: cx.dma(64)?, irq: cx.request_irq(1, "uart", Box::new(|_| IrqReturn::Handled))? };
        cx.subsys().windows.push(h.win.clone());
        let l = l.clone();
        let mut h = Some(h);
        Ok(Box::new(TestBound(Box::new(move |cx| {
            let h = h.take().unwrap();
            let state = cx.record().state();
            let (io, stash, q) = cx.parts();
            // ordinary use already fails
            l.borrow_mut().push(format!("{state:?} {:?} {:?} {:?}", h.win.read(io, 0, Width::W32), h.dma.read(io, 0, &mut [0]), h.irq.set_enabled(io, false)));
            assert_eq!(stash.windows[0].read(io, 0, Width::W32), Err(DevError::Gone));
            // the quiesce token reaches the device
            h.win.write_quiesce(io, q, 0x30, Width::W32, 0)?;
            l.borrow_mut().push(format!("{:?} {:?}", h.win.read_quiesce(io, q, 0x30, Width::W32), h.dma.read_quiesce(io, q, 0, &mut [0])));
            Err(DevError::Io)
        }))))
    }));
    let id = uart(&mut w);
    assert_eq!(w.state(id), State::Bound);
    w.io.events.clear();
    // the driver's error is reported, but everything is released anyway
    assert_eq!(w.unbind(id), Err(DevError::Io));
    assert_eq!(*log.borrow(), ["Unbinding Err(Gone) Err(Gone) Err(Gone)", "Ok(0) Ok(())"]);
    assert_eq!(w.io.events, [Ev::Write(WIN.0 + 0x30, Width::W32, 0), Ev::Read(WIN.0 + 0x30, Width::W32), Ev::Irq(UART_LINE.number, false)]);
    assert!(w.io.logged("device uart: unbind reported Io; releasing anyway"));
    assert_eq!(w.state(id), State::Unbound);
    assert_eq!(w.model.last_release().len(), 3);
    // a handle stashed elsewhere stays dead and touches nothing
    let n = w.io.events.len();
    assert_eq!(w.stash.windows[0].read(&mut w.io, 0, Width::W32), Err(DevError::Gone));
    assert!(!w.stash.windows[0].is_live());
    assert_eq!(w.io.events.len(), n);
    assert_eq!(w.unbind(id), Err(DevError::BadState));
}

#[test]
fn windows_are_granted_once_and_accesses_are_checked() {
    let mut w = World::new(&[(0x1000, 0x200), (0x1100, 0x100)]);
    let got: Rc<RefCell<Vec<DevResult<()>>>> = Rc::default();
    let g = got.clone();
    w.register(driver("win", PRIMECELL, move |cx| {
        let win = cx.window(0);
        g.borrow_mut().push(win.as_ref().map(|_| ()).map_err(|e| *e));
        g.borrow_mut().push(cx.window(0).map(|_| ()));
        g.borrow_mut().push(cx.window(1).map(|_| ()));
        g.borrow_mut().push(cx.request_irq(0, "x", Box::new(|_| IrqReturn::None)).map(|_| ()));
        g.borrow_mut().push(cx.delegated(0).map(|_| ()));
        if let Ok(win) = win {
            let io = cx.io();
            let r = [
                win.read(io, 3, Width::W16).map(|_| ()),
                win.read(io, 0x100, Width::W32).map(|_| ()),
                win.write(io, 0, Width::W8, 0x100),
                win.write(io, 0xf8, Width::W64, u64::MAX),
                win.read(io, u64::MAX - 1, Width::W16).map(|_| ()),
            ];
            g.borrow_mut().extend(r);
            let back = win.read(io, 0xf8, Width::W64).map(|v| assert_eq!(v, u64::MAX));
            g.borrow_mut().push(back);
            assert_eq!((win.len(), win.is_empty()), (0x100, false));
            win.barrier(io, None, Barrier::Full)?;
        }
        Ok(plain())
    }));
    // overlapping windows on two records: the second bind is refused
    w.add("one", &["arm,primecell"], vec![Resource::Window(0x1000, 0x100), Resource::Window(u64::MAX, 2)]);
    w.add("two", &["arm,primecell"], vec![Resource::Window(0x1080, 0x100)]);
    // a window outside declared device memory: the HAL refuses the access
    let three = w.add("three", &["arm,primecell"], vec![Resource::Window(0x9000, 0x100)]);
    use DevError::*;
    let one = [
        Ok(()),
        Err(AlreadyGranted),
        Err(OutOfRange),
        Err(OutOfRange),
        Err(OutOfRange),
        Err(Misaligned),
        Err(OutOfRange),
        Err(OutOfRange),
        Ok(()),
        Err(OutOfRange),
        Ok(()),
    ];
    let two = [Err(AlreadyGranted), Err(AlreadyGranted), Err(OutOfRange), Err(OutOfRange), Err(OutOfRange)];
    // the same checks pass for "three", but the HAL refuses what reaches it
    let three_ = [
        Ok(()),
        Err(AlreadyGranted),
        Err(OutOfRange),
        Err(OutOfRange),
        Err(OutOfRange),
        Err(Misaligned),
        Err(OutOfRange),
        Err(OutOfRange),
        Err(Refused),
        Err(OutOfRange),
        Err(Refused),
    ];
    assert_eq!(*got.borrow(), [&one[..], &two[..], &three_[..]].concat());
    assert_eq!(w.state(three), State::Bound);
}

#[test]
fn dma_memory_is_zeroed_single_frames_from_the_allocator() {
    let mut w = World::new(&[]);
    // leave three frames
    while w.frames.free_frames() > 3 {
        w.frames.alloc().unwrap();
    }
    let pa = w.frames.alloc().unwrap();
    w.io.mem.write(pa, &[0xaa; 16]);
    w.frames.free(pa);
    let got: Rc<RefCell<Vec<String>>> = Rc::default();
    let g = got.clone();
    w.register(driver("dma", PRIMECELL, move |cx| {
        g.borrow_mut().push(format!("{:?}", cx.dma(2 * PAGE as usize).map(|_| ())));
        let mut a = cx.dma(PAGE as usize)?;
        let mut b = [0xffu8; 16];
        a.read(cx.io(), 0, &mut b)?;
        assert_eq!(b, [0; 16], "zeroed");
        a.write(cx.io(), PAGE as usize - 2, &[1, 2])?;
        g.borrow_mut().push(format!("{:?} {:?}", a.write(cx.io(), PAGE as usize - 1, &[1, 2]), a.read(cx.io(), usize::MAX, &mut [0])));
        a.set_len(16)?;
        a.write(cx.io(), 0, &[9; 16])?;
        a.zero(cx.io())?;
        a.read(cx.io(), 0, &mut b)?;
        assert_eq!((b, a.len(), a.is_empty(), a.is_live()), ([0; 16], 16, false, true));
        g.borrow_mut().push(format!("{:?}", a.set_len(PAGE as usize + 1)));
        cx.dma(1)?;
        cx.dma(1)?;
        g.borrow_mut().push(format!("{:?}", cx.dma(1).map(|_| ())));
        Ok(plain())
    }));
    w.add("d", &["arm,primecell"], vec![]);
    assert_eq!(*got.borrow(), ["Err(TooLarge)", "Err(OutOfRange) Err(OutOfRange)", "Err(OutOfRange)", "Err(NoMemory)"]);
    assert_eq!(w.frames.free_frames(), 0);
    w.unbind(DevId(0)).unwrap();
    assert_eq!(w.frames.free_frames(), 3);
}

#[test]
fn barriers_are_recorded_around_a_dma_hand_off() {
    const DOORBELL: u64 = 0x0;
    const DONE: u64 = 0x4;
    let mut w = World::new(&[WIN]);
    w.io.regs.insert(WIN.0 + DONE, 1);
    w.register(driver("dma", PL011, |cx| {
        let win = cx.window(0)?;
        let mut buf = cx.dma(16)?;
        let io = cx.io();
        // (a) memory written before the register write that says "look"
        buf.write(io, 0, b"request")?;
        win.barrier(io, None, Barrier::Write)?;
        win.write(io, DOORBELL, Width::W32, buf.phys() & 0xffff_ffff)?;
        // (b) the device's "done" read before its data is read
        while win.read(io, DONE, Width::W32)? == 0 {}
        win.barrier(io, None, Barrier::Read)?;
        let mut out = [0; 7];
        buf.read(io, 0, &mut out)?;
        Ok(plain())
    }));
    let id = uart(&mut w);
    let ev = &w.io.events;
    assert!(
        matches!(ev[..], [Ev::Barrier(Barrier::Write), Ev::Write(a, Width::W32, _), Ev::Read(b, Width::W32), Ev::Barrier(Barrier::Read)] if a == WIN.0 && b == WIN.0 + DONE)
    );
    w.unbind(id).unwrap();
}

#[test]
fn interrupt_handlers_run_while_bound_and_are_removed_before_release() {
    let mut w = World::new(&[WIN]);
    let hits = Rc::new(RefCell::new(0));
    let h = hits.clone();
    w.register(driver("irq", PL011, move |cx| {
        let h = h.clone();
        let irq = cx.request_irq(
            1,
            "pl011",
            Box::new(move |io: &mut H| {
                *h.borrow_mut() += 1;
                io.log(format_args!("in the handler"));
                IrqReturn::Handled
            }),
        )?;
        // resolved by the machine's irq domain, trigger mode included
        assert_eq!(irq.line(), UART_LINE);
        // the line is taken now: a second request for it is refused, and
        // the line's configuration is not touched for it
        assert_eq!(cx.request_irq(1, "again", Box::new(|_| IrqReturn::None)).map(|_| ()), Err(DevError::Irq(IrqError::Busy)));
        irq.set_enabled(cx.io(), true)?;
        let stray = IrqHandle::clone(&irq);
        assert_eq!((stray.id(), stray.line()), (irq.id(), irq.line()));
        cx.subsys().irqs.push(stray);
        Ok(plain())
    }));
    let id = uart(&mut w);
    assert_eq!(w.io.events, [Ev::IrqConfig(UART_LINE), Ev::Irq(UART_LINE.number, true)], "configured from the specifier once, then unmasked");
    // the handler is in the dispatch table: that is where interrupts go
    assert_eq!(w.irqs.find("pl011"), Some(w.stash.irqs[0].id()));
    assert_eq!(w.irqs.run(&mut w.io, UART_LINE.number), Dispatch::Ran(IrqReturn::Handled));
    assert_eq!(w.irqs.run(&mut w.io, UART_LINE.number + 1), Dispatch::Unowned);
    assert_eq!(*hits.borrow(), 1);
    assert!(w.io.logged("in the handler"), "the handler was given the machine");
    w.unbind(id).unwrap();
    // masked and removed, before anything else is released
    assert_eq!(*w.io.events.last().unwrap(), Ev::Irq(UART_LINE.number, false));
    assert_eq!(w.model.last_release()[0], Released::IrqOff(UART_LINE.number));
    assert!(w.irqs.is_empty());
    assert_eq!(w.irqs.run(&mut w.io, UART_LINE.number), Dispatch::Unowned);
    assert_eq!(*hits.borrow(), 1);
    // the handle a driver left somewhere is dead with its binding
    let n = w.io.events.len();
    assert_eq!(w.stash.irqs[0].set_enabled(&mut w.io, true), Err(DevError::Gone));
    assert_eq!(w.io.events.len(), n, "a dead handle touches nothing");
}

#[test]
fn an_interrupt_the_machine_cannot_provide_is_refused_and_leaves_nothing_behind() {
    let mut w = World::new(&[WIN]);
    static ANY: &[Id] = &[Id::Compatible("x,irq")];
    let seen: Rc<RefCell<Vec<DevResult<()>>>> = Rc::default();
    let s = seen.clone();
    w.register(driver("asks", ANY, move |cx| {
        for i in 0..4 {
            s.borrow_mut().push(cx.request_irq(i, "x", Box::new(|_| IrqReturn::None)).map(|_| ()));
        }
        Ok(plain())
    }));
    // what the irq domain cannot translate: the wrong shape, a specifier
    // addressed to another controller, an invalid trigger type; and no
    // resource at all
    let specs = [IrqSpec::new(&[7]).unwrap(), IrqSpec::new(&[0, 1, 4]).unwrap().with_parent(5), IrqSpec::new(&[0, 1, 8]).unwrap()];
    let other = w.add("x", &["x,irq"], specs.into_iter().map(Resource::Irq).collect());
    assert_eq!(w.state(other), State::Bound);
    let no = |e| Err(DevError::Irq(e));
    assert_eq!(*seen.borrow(), [no(IrqError::BadSpec), no(IrqError::NoDomain), no(IrqError::BadTrigger), Err(DevError::OutOfRange)]);
    assert!(w.irqs.is_empty());
    assert!(w.io.events.is_empty(), "nothing was configured or unmasked");
    // a controller that cannot give the line its trigger mode: the handler
    // registered a moment before is taken out again
    w.io.refuse_config = true;
    seen.borrow_mut().clear();
    w.add("y", &["x,irq"], vec![Resource::Irq(IrqSpec::new(&[0, 1, 4]).unwrap())]);
    assert_eq!(seen.borrow()[0], no(IrqError::BadTrigger));
    assert!(w.irqs.is_empty());
    assert!(IrqSpec::new(&[1, 2, 3, 4, 5]).is_none());
}

static TRANSPORT: &[Id] = &[Id::Compatible("test,transport")];
static CHILD: &[Id] = &[Id::Virtio(7)];

#[test]
fn child_records_live_and_die_with_their_parent_binding() {
    let mut w = World::new(&[WIN]);
    w.register(driver("transport", TRANSPORT, |cx| {
        let win = cx.window(0)?;
        cx.add_child("child".into(), Identity::Virtio(7), vec![Resource::Delegated(win)]);
        Ok(plain())
    }));
    let order: Rc<RefCell<Vec<&str>>> = Rc::default();
    let o = order.clone();
    w.register(driver("child", CHILD, move |cx| {
        let win = cx.delegated(0)?;
        win.write(cx.io(), 8, Width::W32, 5)?;
        cx.subsys().windows.push(win.clone());
        let o = o.clone();
        Ok(Box::new(TestBound(Box::new(move |cx| {
            o.borrow_mut().push("child unbind");
            let (io, _, q) = cx.parts();
            win.write_quiesce(io, q, 8, Width::W32, 0)
        }))))
    }));
    let parent = w.add("t", &["test,transport"], vec![Resource::Window(WIN.0, WIN.1)]);
    let child = DevId(1);
    let rec = w.model.record(child).unwrap();
    assert_eq!((rec.parent, rec.bus(), rec.state(), rec.bus_index), (Some(parent), crate::dev::Bus::Virtio, State::Bound, 0));
    assert_eq!(w.model.bound_driver(child), Some("child"));
    assert_eq!(w.stash.windows[0].read(&mut w.io, 8, Width::W32), Ok(5));
    // unbinding the transport unbinds the child first, which detaches it
    w.unbind(parent).unwrap();
    assert_eq!(*order.borrow(), ["child unbind"]);
    assert_eq!(w.io.regs[&(WIN.0 + 8)], 0);
    assert_eq!((w.state(parent), w.state(child)), (State::Unbound, State::Detached));
    assert_eq!(w.stash.windows[0].read(&mut w.io, 8, Width::W32), Err(DevError::Gone));
    let (m, mut env) = w.env();
    assert_eq!(m.probe(&mut env, child), Err(DevError::BadState));
    // binding the transport again creates a fresh child
    m.probe(&mut env, parent).unwrap();
    assert_eq!(m.records().len(), 3);
    assert_eq!(m.record(DevId(2)).unwrap().state(), State::Bound);
    m.unbind_all(&mut env);
    assert!(m.records().iter().all(|r| matches!(r.state(), State::Unbound | State::Detached)));
}

#[test]
fn records_equal_resources_compare_by_value() {
    let mut w = World::new(&[WIN]);
    w.register(driver("t", TRANSPORT, |cx| {
        let win = cx.window(0)?;
        assert_eq!(Resource::Delegated(win.clone()), Resource::Delegated(win));
        Ok(plain())
    }));
    w.add("t", &["test,transport"], vec![Resource::Window(WIN.0, WIN.1)]);
    assert_ne!(Resource::Window(1, 2), Resource::Irq(IrqSpec::default()));
    assert_eq!(Identity::Virtio(2).rank(&Id::Compatible("x")), None);
}

// ---- typed registers (spec 04, part C) ----

crate::bitfield! {
    /// a control register
    pub struct Ctl(u32);
    /// go
    go, set_go: bool = 0;
    /// speed: a 3-bit field, named so it is not read as a file mode
    speed, set_speed: uint u8 = 3..1;
}
crate::reg_value!(Ctl, u32);

crate::registers! {
    /// identification
    Ident: R u32 = 0x00;
    /// control
    Control: RW Ctl = 0x04;
    /// a byte doorbell
    Bell: W u8 = 0x09;
    /// a 16-bit status
    Stat: R u16 = 0x0a;
    /// a 64-bit counter
    Counter: RW u64 = 0x10;
    /// per-queue registers
    Slot: RW u32 = 0x20 [4, 8];
}

#[test]
fn typed_registers_land_at_their_offset_and_width() {
    let mut w = World::new(&[(0x2000, 0x100)]);
    w.io.regs.insert(0x2000, 0x7472_6976);
    w.io.regs.insert(0x200a, 0xbeef);
    let win: Rc<RefCell<Option<RegWindow>>> = Rc::default();
    let k = win.clone();
    static ANY: &[Id] = &[Id::Compatible("x,regs")];
    w.register(driver("regs", ANY, move |cx| {
        *k.borrow_mut() = Some(cx.window(0)?);
        Ok(plain())
    }));
    w.add("r", &["x,regs"], vec![Resource::Window(0x2000, 0x100)]);
    let win = win.borrow_mut().take().unwrap();
    let io = &mut w.io;
    io.events.clear();
    assert_eq!(win.get::<Ident, _>(io), Ok(0x7472_6976));
    win.set::<Control, _>(io, Ctl::new().set_go(true).set_speed(5).unwrap()).unwrap();
    win.set::<Bell, _>(io, 1).unwrap();
    assert_eq!(win.get::<Stat, _>(io), Ok(0xbeef));
    win.set::<Counter, _>(io, 1 << 40).unwrap();
    assert_eq!(
        io.events,
        [
            Ev::Read(0x2000, Width::W32),
            Ev::Write(0x2004, Width::W32, 0xb),
            Ev::Write(0x2009, Width::W8, 1),
            Ev::Read(0x200a, Width::W16),
            Ev::Write(0x2010, Width::W64, 1 << 40)
        ]
    );
    assert_eq!(Ctl::from_raw(0xb).to_raw(), 0xb);
    // read-modify-write: exactly one read and one write
    io.events.clear();
    let v = win.modify::<Control, _>(io, |c| c.set_go(false)).unwrap();
    assert_eq!((v.speed(), v.go()), (5, false));
    assert_eq!(io.events, [Ev::Read(0x2004, Width::W32), Ev::Write(0x2004, Width::W32, 0xa)]);
    // arrays: element offsets and index bounds
    io.events.clear();
    win.set_at::<Slot, _>(io, 3, 9).unwrap();
    assert_eq!(win.get_at::<Slot, _>(io, 3), Ok(9));
    assert_eq!(io.events, [Ev::Write(0x2038, Width::W32, 9), Ev::Read(0x2038, Width::W32)]);
    assert_eq!(win.get_at::<Slot, _>(io, 4), Err(DevError::OutOfRange));
    assert_eq!(win.set_at::<Slot, _>(io, usize::MAX, 0), Err(DevError::OutOfRange));
}

#[test]
fn register_polling_succeeds_or_times_out_on_the_clock() {
    let mut w = World::new(&[(0x2000, 0x100)]);
    let win: Rc<RefCell<Option<RegWindow>>> = Rc::default();
    let k = win.clone();
    static ANY: &[Id] = &[Id::Compatible("x,poll")];
    w.register(driver("poll", ANY, move |cx| {
        *k.borrow_mut() = Some(cx.window(0)?);
        Ok(plain())
    }));
    w.add("p", &["x,poll"], vec![Resource::Window(0x2000, 0x100)]);
    let win = win.borrow_mut().take().unwrap();
    w.io.regs.insert(0x2004, 1);
    let mut reads = 0;
    let v = win.poll::<Control, _>(&mut w.io, 1_000_000, |c| {
        reads += 1;
        reads == 3 && c.go()
    });
    assert_eq!(v.map(|c| c.raw()), Ok(1));
    // the fake clock moves 1 us per read: a 10 us limit gives up
    w.io.events.clear();
    assert_eq!(win.poll::<Ident, _>(&mut w.io, 10_000, |v| v == 0xffff), Err(DevError::Timeout));
    let reads = w.io.events.len();
    assert!((5..=11).contains(&reads), "{reads} reads before the time limit");
    // after unbind the typed accessors fail like the raw ones
    w.unbind(DevId(0)).unwrap();
    assert_eq!(win.get::<Ident, _>(&mut w.io), Err(DevError::Gone));
}
