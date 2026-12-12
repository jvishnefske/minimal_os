// SPDX-License-Identifier: MIT
//! Device records, driver registration, matching and the binding lifecycle
//! (DM-6 to DM-15, DM-20, DM-21).
//!
//! Phases (DM-15) are encoded in the types a driver receives: resources can
//! be acquired only through a [`BindCx`], which exists only while bind runs;
//! while bound the driver uses the handles it kept; during unbind it gets an
//! [`UnbindCx`], which lends a [`Quiesce`] token and offers no way to
//! acquire anything.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::life::{Life, Quiesce};
use super::res::{DmaBuf, IrqHandle, RegWindow};
use super::{Bus, DevError, DevResult, Id, Identity, Resource};
use crate::hal::DevIo;
use crate::irq::{DevHandler, IrqId, Line, Registrar};
use crate::mm::{FrameAlloc, PAGE};

/// What drivers and the model work with: the HAL, the frame allocator (for
/// DMA memory), the kernel's interrupt dispatch table and `S`, the
/// subsystems drivers register their devices with (for example the block
/// registry, spec 03).
pub struct Env<'a, H, S> {
    /// register access, barriers, clock, interrupt controller, log
    pub io: &'a mut H,
    /// where DMA frames come from and go back to
    pub frames: &'a mut FrameAlloc,
    /// the one registry of interrupt handlers
    pub irqs: &'a mut dyn Registrar<H>,
    /// the subsystems drivers register with
    pub subsys: &'a mut S,
}

/// A device record's index in the model.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct DevId(pub usize);

/// The binding state of a record.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    /// no driver owns the device
    Unbound,
    /// a driver's bind operation is running
    Binding,
    /// a driver owns the device and its resources
    Bound,
    /// the driver's unbind operation is running, or resources are being
    /// reclaimed
    Unbinding,
    /// the record was created by a parent binding that has ended (VM-4);
    /// it can never be bound again (records are never removed, DM-6)
    Detached,
}

/// What a bus knows about one device (DM-4, DM-6). Everything but the state
/// is fixed when the record is created.
#[derive(Debug)]
pub struct Record {
    /// index in the model
    pub id: DevId,
    /// stable index among the records of its bus
    pub bus_index: usize,
    /// where it came from (a device-tree node path, or a description)
    pub name: String,
    /// identity for matching
    pub identity: Identity,
    /// registers, interrupts, delegated access
    pub resources: Vec<Resource>,
    /// the record whose binding created this one, if any
    pub parent: Option<DevId>,
    state: State,
}

impl Record {
    /// The bus the record belongs to.
    pub fn bus(&self) -> Bus {
        self.identity.bus()
    }
    /// The binding state.
    pub fn state(&self) -> State {
        self.state
    }
}

/// A driver: the identities it supports and its bind operation (DM-8).
pub trait Driver<H: DevIo, S> {
    /// A short name for logs.
    fn name(&self) -> &'static str;
    /// The supported identities, all of one bus.
    fn ids(&self) -> &'static [Id];
    /// Take over the device. On error, the model releases whatever was
    /// acquired through `cx` (DM-11); the driver must have stopped the
    /// device before returning one.
    fn bind(&self, cx: &mut BindCx<'_, H, S>) -> DevResult<Box<dyn Bound<H, S>>>;
}

/// A driver's state for one bound device.
pub trait Bound<H: DevIo, S> {
    /// Quiesce the device: unregister from subsystems, stop DMA, reset it.
    /// Ordinary handle use already fails; use the `*_quiesce` methods with
    /// `cx.quiesce()`. The model releases the resources afterwards whether
    /// or not this succeeds (DM-13).
    fn unbind(&mut self, cx: &mut UnbindCx<'_, H, S>) -> DevResult<()>;
}

/// One resource given back when a binding ended, for diagnostics and tests.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Released {
    /// an interrupt's handler was removed from the dispatch table and its
    /// controller line (this number) masked
    IrqOff(u32),
    /// a register window was ungranted
    Window(u64),
    /// a DMA frame went back to the allocator
    Dma(u64),
}

enum Grant {
    Window(u64, u64),
    Dma(u64),
    Irq(IrqId, Line),
}

struct Binding<H: DevIo, S> {
    driver: usize,
    life: Arc<Life>,
    grants: Vec<Grant>,
    state: Option<Box<dyn Bound<H, S>>>,
    children: Vec<DevId>,
}

/// A child record a binding asked for.
struct ChildSpec {
    name: String,
    identity: Identity,
    resources: Vec<Resource>,
}

/// The phase "during bind": the only place resources are acquired.
pub struct BindCx<'a, H, S> {
    io: &'a mut H,
    frames: &'a mut FrameAlloc,
    irqs: &'a mut dyn Registrar<H>,
    subsys: &'a mut S,
    record: &'a Record,
    life: &'a Arc<Life>,
    granted: &'a mut Vec<(u64, u64, DevId)>,
    grants: &'a mut Vec<Grant>,
    children: &'a mut Vec<ChildSpec>,
}

impl<H: DevIo, S> BindCx<'_, H, S> {
    /// The record being bound.
    pub fn record(&self) -> &Record {
        self.record
    }
    /// The HAL.
    pub fn io(&mut self) -> &mut H {
        self.io
    }
    /// The subsystems.
    pub fn subsys(&mut self) -> &mut S {
        self.subsys
    }
    /// The HAL and the subsystems at once.
    pub fn io_subsys(&mut self) -> (&mut H, &mut S) {
        (self.io, self.subsys)
    }

    /// Map the register window that is resource `i` of the record. A window
    /// overlapping one granted to any binding is refused (DM-14).
    pub fn window(&mut self, i: usize) -> DevResult<RegWindow> {
        let Some(&Resource::Window(base, len)) = self.record.resources.get(i) else { return Err(DevError::OutOfRange) };
        let end = base.checked_add(len).ok_or(DevError::OutOfRange)?;
        if self.granted.iter().any(|&(b, l, _)| base < b + l && b < end) {
            return Err(DevError::AlreadyGranted);
        }
        self.granted.push((base, len, self.record.id));
        self.grants.push(Grant::Window(base, len));
        Ok(RegWindow::new(base, len, self.life.clone()))
    }

    /// Use the parent binding's window that is resource `i`. The handle is
    /// live only while both bindings are.
    pub fn delegated(&mut self, i: usize) -> DevResult<RegWindow> {
        match self.record.resources.get(i) {
            Some(Resource::Delegated(w)) => Ok(w.relife(self.life.clone())),
            _ => Err(DevError::OutOfRange),
        }
    }

    /// Request the interrupt that is resource `i` of the record (DM-18):
    /// the machine's irq domain translates the firmware specifier into a
    /// controller line, the line's trigger mode is programmed from the
    /// specifier, and `handler` is registered for it in the kernel's
    /// dispatch table under `name` (shown in `/proc/interrupts`). The line
    /// stays masked until [`IrqHandle::set_enabled`].
    ///
    /// The handler runs in the kernel's interrupt context: interrupts
    /// masked, between kernel paths. It gets the machine and must only make
    /// its device withdraw the request and say what happened; on a
    /// level-triggered line it must do that before it returns, because the
    /// controller's end-of-interrupt follows. The model masks the line and
    /// removes the handler before it releases the binding's resources.
    pub fn request_irq(&mut self, i: usize, name: &str, handler: DevHandler<H>) -> DevResult<IrqHandle> {
        let Some(&Resource::Irq(spec)) = self.record.resources.get(i) else { return Err(DevError::OutOfRange) };
        let line = self.io.irq_resolve(&spec).map_err(DevError::Irq)?;
        // registered first: a line somebody else has is refused before its
        // configuration is touched
        let id = self.irqs.request_irq(line, name, handler).map_err(DevError::Irq)?;
        if let Err(e) = self.io.irq_configure(line) {
            self.irqs.free_irq(id);
            return Err(DevError::Irq(e));
        }
        self.grants.push(Grant::Irq(id, line));
        Ok(IrqHandle::new(id, line, self.life.clone()))
    }

    /// DMA memory of `bytes` bytes: one zeroed frame (DM-17). More than one
    /// frame is refused until the frame allocator can hand out contiguous
    /// runs.
    pub fn dma(&mut self, bytes: usize) -> DevResult<DmaBuf> {
        if bytes as u64 > PAGE {
            return Err(DevError::TooLarge);
        }
        let pa = self.frames.alloc().map_err(|_| DevError::NoMemory)?;
        self.io.zero_frame(pa);
        self.grants.push(Grant::Dma(pa));
        Ok(DmaBuf::new(pa, bytes, self.life.clone()))
    }

    /// Ask for a record on another bus whose lifetime is tied to this
    /// binding (VM-4). It is created, and offered to drivers, once this
    /// bind succeeds.
    pub fn add_child(&mut self, name: String, identity: Identity, resources: Vec<Resource>) {
        self.children.push(ChildSpec { name, identity, resources });
    }
}

/// The phase "during unbind".
pub struct UnbindCx<'a, H, S> {
    io: &'a mut H,
    subsys: &'a mut S,
    record: &'a Record,
    quiesce: &'a Quiesce,
}

impl<H: DevIo, S> UnbindCx<'_, H, S> {
    /// The record being unbound.
    pub fn record(&self) -> &Record {
        self.record
    }
    /// The HAL.
    pub fn io(&mut self) -> &mut H {
        self.io
    }
    /// The subsystems.
    pub fn subsys(&mut self) -> &mut S {
        self.subsys
    }
    /// The HAL, the subsystems and the quiesce token at once.
    pub fn parts(&mut self) -> (&mut H, &mut S, &Quiesce) {
        (self.io, self.subsys, self.quiesce)
    }
    /// The token that lets this binding's handles reach the device to stop
    /// it.
    pub fn quiesce(&self) -> &Quiesce {
        self.quiesce
    }
}

/// The driver model: every record, every driver, every binding.
pub struct DeviceModel<H: DevIo, S> {
    records: Vec<Record>,
    bindings: Vec<Option<Binding<H, S>>>,
    drivers: Vec<Box<dyn Driver<H, S>>>,
    granted: Vec<(u64, u64, DevId)>,
    bus_counts: [usize; 2],
    released: Vec<Released>,
}

impl<H: DevIo, S> Default for DeviceModel<H, S> {
    fn default() -> Self {
        DeviceModel { records: Vec::new(), bindings: Vec::new(), drivers: Vec::new(), granted: Vec::new(), bus_counts: [0; 2], released: Vec::new() }
    }
}

fn bus_slot(b: Bus) -> usize {
    match b {
        Bus::Platform => 0,
        Bus::Virtio => 1,
    }
}

fn driver_bus<H: DevIo, S>(d: &dyn Driver<H, S>) -> Option<Bus> {
    d.ids().first().map(|id| match id {
        Id::Compatible(_) => Bus::Platform,
        Id::Virtio(_) => Bus::Virtio,
    })
}

impl<H: DevIo, S> DeviceModel<H, S> {
    /// An empty model.
    pub fn new() -> Self {
        Self::default()
    }

    /// Every record, in creation order.
    pub fn records(&self) -> &[Record] {
        &self.records
    }

    /// One record.
    pub fn record(&self, id: DevId) -> Option<&Record> {
        self.records.get(id.0)
    }

    /// The name of the driver bound to a record, if any.
    pub fn bound_driver(&self, id: DevId) -> Option<&'static str> {
        let b = self.bindings.get(id.0)?.as_ref()?;
        self.drivers.get(b.driver).map(|d| d.name())
    }

    /// DMA frames the bound drivers hold (DM-17).
    pub fn dma_frames(&self) -> usize {
        self.bindings.iter().flatten().map(|b| b.grants.iter().filter(|g| matches!(g, Grant::Dma(_))).count()).sum()
    }

    /// Create a record on a bus (DM-4, DM-5) and offer it to the registered
    /// drivers (DM-9).
    pub fn add_record(&mut self, env: &mut Env<'_, H, S>, name: String, identity: Identity, resources: Vec<Resource>) -> DevId {
        let id = self.push_record(name, identity, resources, None);
        let _ = self.probe(env, id);
        id
    }

    fn push_record(&mut self, name: String, identity: Identity, resources: Vec<Resource>, parent: Option<DevId>) -> DevId {
        let id = DevId(self.records.len());
        let slot = bus_slot(identity.bus());
        let bus_index = self.bus_counts[slot];
        self.bus_counts[slot] += 1;
        self.records.push(Record { id, bus_index, name, identity, resources, parent, state: State::Unbound });
        self.bindings.push(None);
        id
    }

    /// Register a driver and try it against every unbound record of its
    /// bus that it matches (DM-9). Returns the driver's index.
    pub fn register_driver(&mut self, env: &mut Env<'_, H, S>, driver: Box<dyn Driver<H, S>>) -> usize {
        let d = self.drivers.len();
        self.drivers.push(driver);
        for i in 0..self.records.len() {
            let r = &self.records[i];
            if r.state == State::Unbound && self.drivers[d].ids().iter().any(|id| r.identity.rank(id).is_some()) {
                let _ = self.try_bind(env, DevId(i), d);
            }
        }
        d
    }

    /// Offer an unbound record to its matching drivers, most specific
    /// identity first, then in registration order (DM-9), one at a time
    /// until one binds (DM-10).
    pub fn probe(&mut self, env: &mut Env<'_, H, S>, id: DevId) -> DevResult<()> {
        let rec = self.records.get(id.0).ok_or(DevError::OutOfRange)?;
        if rec.state != State::Unbound {
            return Err(DevError::BadState);
        }
        let mut candidates: Vec<(usize, usize)> = self
            .drivers
            .iter()
            .enumerate()
            .filter(|(_, d)| driver_bus(&***d) == Some(rec.bus()))
            .filter_map(|(i, d)| d.ids().iter().filter_map(|x| rec.identity.rank(x)).min().map(|rank| (rank, i)))
            .collect();
        candidates.sort_unstable();
        let mut last = DevError::NoDriver;
        for (_, d) in candidates {
            match self.try_bind(env, id, d) {
                Ok(()) => return Ok(()),
                Err(e) => last = e,
            }
        }
        if last != DevError::NoDriver {
            let name = &self.records[id.0].name;
            env.io.log(format_args!("device {name}: no driver bound (last error {last:?})"));
        }
        Err(last)
    }

    fn try_bind(&mut self, env: &mut Env<'_, H, S>, id: DevId, d: usize) -> DevResult<()> {
        let parent_life = match self.records[id.0].parent {
            Some(p) => match self.bindings[p.0].as_ref() {
                Some(b) => Some(b.life.clone()),
                None => return Err(DevError::Gone),
            },
            None => None,
        };
        let life = Life::new(parent_life);
        let mut grants = Vec::new();
        let mut children = Vec::new();
        self.records[id.0].state = State::Binding;
        let Self { records, drivers, granted, .. } = self;
        let mut cx = BindCx {
            io: &mut *env.io,
            frames: &mut *env.frames,
            irqs: &mut *env.irqs,
            subsys: &mut *env.subsys,
            record: &records[id.0],
            life: &life,
            granted,
            grants: &mut grants,
            children: &mut children,
        };
        let result = drivers[d].bind(&mut cx);
        match result {
            Ok(state) => {
                life.set_bound();
                self.records[id.0].state = State::Bound;
                self.bindings[id.0] = Some(Binding { driver: d, life, grants, state: Some(state), children: Vec::new() });
                for c in children {
                    let child = self.push_record(c.name, c.identity, c.resources, Some(id));
                    if let Some(b) = self.bindings[id.0].as_mut() {
                        b.children.push(child);
                    }
                    let _ = self.probe(env, child);
                }
                Ok(())
            }
            Err(e) => {
                // DM-11: as if unbind had run, without the driver's help
                life.set_dead();
                self.release(env, id, grants);
                self.records[id.0].state = State::Unbound;
                let (name, drv) = (&self.records[id.0].name, self.drivers[d].name());
                env.io.log(format_args!("device {name}: driver {drv} failed to bind: {e:?}"));
                Err(e)
            }
        }
    }

    /// Give back a binding's resources: interrupt lines masked and their
    /// handlers removed from the dispatch table first (DM-18), then
    /// everything in reverse order of acquisition (DM-11, DM-13).
    fn release(&mut self, env: &mut Env<'_, H, S>, id: DevId, grants: Vec<Grant>) {
        self.released.clear();
        for g in &grants {
            if let Grant::Irq(irq, line) = *g {
                env.io.irq_set_enabled(line.number, false);
                env.irqs.free_irq(irq);
                self.released.push(Released::IrqOff(line.number));
            }
        }
        for g in grants.into_iter().rev() {
            match g {
                Grant::Window(base, len) => {
                    self.granted.retain(|&(b, l, owner)| (b, l, owner) != (base, len, id));
                    self.released.push(Released::Window(base));
                }
                Grant::Dma(pa) => {
                    env.frames.free(pa);
                    self.released.push(Released::Dma(pa));
                }
                Grant::Irq(..) => {}
            }
        }
    }

    /// What the most recent release gave back, in order.
    pub fn last_release(&self) -> &[Released] {
        &self.released
    }

    /// End a binding (DM-13): the records it created first (VM-4), then
    /// handles start failing, the driver quiesces the device, the resources
    /// are released, the driver state is dropped and the record is unbound.
    /// The driver's error, if any, is returned after the release.
    pub fn unbind(&mut self, env: &mut Env<'_, H, S>, id: DevId) -> DevResult<()> {
        if self.records.get(id.0).map(|r| r.state) != Some(State::Bound) {
            return Err(DevError::BadState);
        }
        let children = self.bindings[id.0].as_ref().map(|b| b.children.clone()).unwrap_or_default();
        for c in children {
            if self.records[c.0].state == State::Bound {
                let _ = self.unbind(env, c);
            }
            self.records[c.0].state = State::Detached;
        }
        let Some(mut b) = self.bindings[id.0].take() else { return Err(DevError::BadState) };
        self.records[id.0].state = State::Unbinding;
        b.life.set_unbinding();
        let quiesce = Quiesce { life: b.life.clone() };
        let mut state = b.state.take();
        let result = match state.as_mut() {
            Some(s) => {
                let mut cx = UnbindCx { io: &mut *env.io, subsys: &mut *env.subsys, record: &self.records[id.0], quiesce: &quiesce };
                s.unbind(&mut cx)
            }
            None => Ok(()),
        };
        if let Err(e) = result {
            let name = &self.records[id.0].name;
            env.io.log(format_args!("device {name}: unbind reported {e:?}; releasing anyway"));
        }
        self.release(env, id, b.grants);
        drop(state);
        b.life.set_dead();
        self.records[id.0].state = State::Unbound;
        result
    }

    /// Unbind every bound record, newest first.
    pub fn unbind_all(&mut self, env: &mut Env<'_, H, S>) {
        for i in (0..self.records.len()).rev() {
            if self.records[i].state == State::Bound {
                let _ = self.unbind(env, DevId(i));
            }
        }
    }
}
