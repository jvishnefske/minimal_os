// SPDX-License-Identifier: MIT
//! Boot-time device enumeration (clean-room specs 01 to 03): the platform's
//! device nodes from the device tree, with every register window declared
//! to the machine as device memory. The kernel's driver model
//! (`Kernel::add_devices`) makes records of the nodes and binds drivers,
//! which stay bound, interrupts and all, until power-off.

use alloc::vec::Vec;

use mos_core::dev::Resource;
use mos_core::dev::platform::{self, DeviceTree, Node};

use crate::klog;
use crate::machine::Machine;

/// The device nodes the tree describes. A window the linear mapping does
/// not map as device memory is reported; drivers are refused access to it.
pub fn discover(machine: &mut Machine, tree: &DeviceTree, ram: &[(u64, u64)]) -> Vec<Node> {
    let nodes = platform::discover_in(tree, ram, &mut |path, why| klog!("devices: {path}: {why}"));
    for n in &nodes {
        for r in &n.resources {
            if let Resource::Window(base, len) = *r
                && !machine.declare_window(base, len)
            {
                klog!("devices: {}: window {base:#x}+{len:#x} is not device memory", n.path);
            }
        }
    }
    nodes
}
