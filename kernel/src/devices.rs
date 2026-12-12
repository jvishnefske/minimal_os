// SPDX-License-Identifier: MIT
//! Boot-time device enumeration (clean-room specs 01 to 03): platform
//! records from the device tree, the virtio-mmio and virtio-blk drivers,
//! and, with `mos.blktest=1`, a self-test of every block device. The model
//! is torn down again before the kernel proper starts, so every driver's
//! DMA memory goes back to the frame allocator.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use mos_core::block::ram::RamDisk;
use mos_core::block::virtio_blk::VirtioBlkDriver;
use mos_core::block::{BlockDev, BlockId, Buffer, Registry, Request, Status};
use mos_core::cmdline::Cmdline;
use mos_core::dev::platform;
use mos_core::dev::{DeviceModel, Env, Resource};
use mos_core::mm::FrameAlloc;
use mos_core::virtio::MmioDriver;

use crate::klog;
use crate::machine::Machine;

/// Sector 0 of a test disk starts with these bytes.
const TEST_MAGIC: &[u8] = b"minimal_os block test";
/// The byte the self-test writes over sector 1.
const TEST_PATTERN: u8 = 0xa5;
/// One sector, in bytes.
const SECTOR: usize = mos_core::block::SECTOR as usize;
/// How long one self-test request may take.
const TEST_TIMEOUT_NS: u64 = 1_000_000_000;

/// Enumerate the devices the tree describes, bind drivers, run the block
/// self-test when asked, then unbind everything.
pub fn boot(machine: &mut Machine, frames: &mut FrameAlloc, dtb: &[u8], ram: &[(u64, u64)], cmdline: &Cmdline) {
    let Some(nodes) = platform::discover(dtb, ram, &mut |path, why| klog!("devices: {path}: {why}")) else {
        klog!("devices: the device tree is unusable");
        return;
    };
    for n in &nodes {
        for r in &n.resources {
            if let Resource::Window(base, len) = *r
                && !machine.declare_window(base, len)
            {
                klog!("devices: {}: window {base:#x}+{len:#x} is not device memory", n.path);
            }
        }
    }
    let free_before = frames.free_frames();
    let mut registry: Registry<Machine> = Registry::new();
    let mut model: DeviceModel<Machine, Registry<Machine>> = DeviceModel::new();
    let mut env = Env { io: machine, frames, subsys: &mut registry };
    model.register_driver(&mut env, Box::new(MmioDriver));
    model.register_driver(&mut env, Box::new(VirtioBlkDriver));
    platform::add_records(&mut model, &mut env, nodes);
    let bound = model.records().iter().filter(|r| model.bound_driver(r.id).is_some()).count();
    klog!("devices: {} records, {bound} bound", model.records().len());
    // the devices found on buses (virtio devices on their transports)
    for r in model.records().iter().filter(|r| r.parent.is_some()) {
        klog!("devices: {}: {}", r.name, model.bound_driver(r.id).unwrap_or("no driver"));
    }
    if cmdline.blk_test {
        if let Some(ram_disk) = RamDisk::new(64, 512, 4) {
            env.subsys.register(BlockDev::new(Box::new(ram_disk)));
        }
        let ids: Vec<BlockId> = env.subsys.ids().collect();
        for id in ids {
            self_test(env.io, env.subsys, id);
        }
    }
    model.unbind_all(&mut env);
    let leaked = free_before.saturating_sub(env.frames.free_frames());
    klog!("devices: all unbound, {leaked} DMA frames not returned");
}

/// Read sector 0 (checking the test magic on disks that carry it), write
/// sector 1, flush, and read it back.
fn self_test(io: &mut Machine, reg: &mut Registry<Machine>, id: BlockId) {
    let name = reg.name(id).unwrap_or_default();
    let read = |io: &mut Machine, reg: &mut Registry<Machine>, sector: u64| {
        let c = reg.sync(io, id, Request::read(sector, 1, vec![Buffer::Heap(vec![0; SECTOR])], sector), TEST_TIMEOUT_NS);
        match (c.status, c.segs.into_iter().next()) {
            (Status::Ok, Some(Buffer::Heap(v))) => Ok(v),
            (s, _) => Err(s),
        }
    };
    match read(io, reg, 0) {
        Ok(v) if v.starts_with(TEST_MAGIC) => klog!("{name}: read ok"),
        Ok(_) => klog!("{name}: read ok (no test magic)"),
        Err(s) => {
            klog!("{name}: read failed: {s:?}");
            return;
        }
    }
    let w = reg.sync(io, id, Request::write(1, 1, vec![Buffer::Heap(vec![TEST_PATTERN; SECTOR])], 2), TEST_TIMEOUT_NS);
    let f = reg.sync(io, id, Request::flush(3), TEST_TIMEOUT_NS);
    match (w.status, f.status, read(io, reg, 1)) {
        (Status::Ok, Status::Ok, Ok(v)) if v.iter().all(|&b| b == TEST_PATTERN) => klog!("{name}: write, flush and read back ok"),
        (ws, fs, r) => klog!("{name}: write test failed: write {ws:?}, flush {fs:?}, read back {:?}", r.map(|_| "wrong data")),
    }
}
