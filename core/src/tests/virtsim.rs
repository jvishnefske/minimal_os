// SPDX-License-Identifier: MIT
//! A simulated virtio-mmio device for host tests: the register behaviour of
//! the modern MMIO transport and a split-queue consumer, written from the
//! VIRTIO 1.2 standard. What a request does is up to a [`Backend`].

use crate::hal::{PhysMem, Width};
use crate::testutil::FakeMem;
use crate::virtio::status;

use super::fakedev::FakeDevice;

/// One buffer of a chain as the device saw it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Seen {
    /// physical address
    pub addr: u64,
    /// length
    pub len: u32,
    /// device-writable
    pub writable: bool,
}

/// What a simulated device does with a chain.
pub trait Backend {
    /// Handle one chain; return the number of bytes the device wrote.
    fn handle(&mut self, chain: &[Seen], mem: &mut FakeMem) -> u32;
}

/// A backend that writes nothing.
pub struct Sink;

impl Backend for Sink {
    fn handle(&mut self, _: &[Seen], _: &mut FakeMem) -> u32 {
        0
    }
}

/// One queue's registers and consumer state.
#[derive(Clone, Default, Debug)]
pub struct SimQueue {
    /// largest size offered
    pub num_max: u32,
    /// size chosen by the driver
    pub num: u32,
    /// ready flag
    pub ready: u32,
    /// descriptor table
    pub desc: u64,
    /// driver area
    pub driver: u64,
    /// device area
    pub device: u64,
    last_avail: u16,
    used_idx: u16,
}

/// The device.
pub struct SimVirtio {
    /// magic value register
    pub magic: u32,
    /// transport version
    pub version: u32,
    /// device type
    pub device_type: u32,
    /// offered features
    pub offered: u64,
    /// features written by the driver
    pub accepted: u64,
    /// refuse any feature set (clear "features OK")
    pub refuse_features: bool,
    /// status register
    pub status: u32,
    /// every value written to the status register
    pub status_log: Vec<u32>,
    /// reads of the status register that still show the old value after a
    /// reset; `u32::MAX` never finishes
    pub reset_lag: u32,
    lag_left: u32,
    lag_value: u32,
    feat_sel: u32,
    drv_sel: u32,
    queue_sel: u32,
    /// the queues
    pub queues: Vec<SimQueue>,
    /// device-specific configuration bytes
    pub config: Vec<u8>,
    /// generation counter
    pub generation: u32,
    /// configuration reads that each bump the generation counter
    pub config_churn: u32,
    /// reads of the generation counter
    pub generation_reads: u32,
    /// what requests do
    pub backend: Box<dyn Backend>,
    /// keep completions until [`SimVirtio::release`] instead of completing
    /// on notify
    pub hold: bool,
    /// held completions: queue, head, bytes written
    pub pending: Vec<(usize, u16, u32)>,
    /// complete the next request with this head instead of the right one
    pub bogus_head: Option<u32>,
    /// chains seen with a device-readable buffer after a writable one
    pub order_violations: usize,
    /// every chain seen
    pub chains: Vec<Vec<Seen>>,
    /// interrupt status register
    pub interrupt: u32,
    /// notifications received
    pub notifies: usize,
}

impl SimVirtio {
    /// A modern device of `device_type` with one queue of up to
    /// `num_max` entries, offering `offered` features.
    pub fn new(device_type: u32, offered: u64, num_max: u32) -> Self {
        SimVirtio {
            magic: crate::virtio::mmio::MAGIC,
            version: 2,
            device_type,
            offered,
            accepted: 0,
            refuse_features: false,
            status: 0,
            status_log: Vec::new(),
            reset_lag: 0,
            lag_left: 0,
            lag_value: 0,
            feat_sel: 0,
            drv_sel: 0,
            queue_sel: 0,
            queues: vec![SimQueue { num_max, ..Default::default() }],
            config: vec![0; 64],
            generation: 0,
            config_churn: 0,
            generation_reads: 0,
            backend: Box::new(Sink),
            hold: false,
            pending: Vec::new(),
            bogus_head: None,
            order_violations: 0,
            chains: Vec::new(),
            interrupt: 0,
            notifies: 0,
        }
    }

    fn reset(&mut self) {
        self.lag_value = self.status;
        self.lag_left = self.reset_lag;
        self.status = 0;
        self.accepted = 0;
        for q in self.queues.iter_mut() {
            *q = SimQueue { num_max: q.num_max, ..Default::default() };
        }
        self.pending.clear();
    }

    fn queue(&mut self) -> Option<&mut SimQueue> {
        self.queues.get_mut(self.queue_sel as usize)
    }

    fn rd16(mem: &FakeMem, pa: u64) -> u16 {
        let mut b = [0; 2];
        mem.read(pa, &mut b);
        u16::from_le_bytes(b)
    }

    fn notify(&mut self, qi: usize, mem: &mut FakeMem) {
        self.notifies += 1;
        let Some(q) = self.queues.get(qi).cloned() else { return };
        if q.ready == 0 || q.num == 0 {
            return;
        }
        let num = q.num as u16;
        let idx = Self::rd16(mem, q.driver + 2);
        let mut last = q.last_avail;
        while last != idx {
            let head = Self::rd16(mem, q.driver + 4 + 2 * u64::from(last % num));
            last = last.wrapping_add(1);
            let mut chain = Vec::new();
            let mut d = head;
            for _ in 0..num {
                let mut raw = [0u8; 16];
                mem.read(q.desc + 16 * u64::from(d), &mut raw);
                let addr = u64::from_le_bytes(raw[0..8].try_into().unwrap());
                let len = u32::from_le_bytes(raw[8..12].try_into().unwrap());
                let flags = u16::from_le_bytes([raw[12], raw[13]]);
                let next = u16::from_le_bytes([raw[14], raw[15]]);
                chain.push(Seen { addr, len, writable: flags & 2 != 0 });
                if flags & 1 == 0 {
                    break;
                }
                d = next;
            }
            if chain.windows(2).any(|p| p[0].writable && !p[1].writable) {
                self.order_violations += 1;
            }
            let written = self.backend.handle(&chain, mem);
            self.chains.push(chain);
            if self.hold {
                self.pending.push((qi, head, written));
            } else {
                self.complete(qi, u32::from(head), written, mem);
            }
        }
        self.queues[qi].last_avail = last;
    }

    fn complete(&mut self, qi: usize, head: u32, written: u32, mem: &mut FakeMem) {
        let head = self.bogus_head.take().unwrap_or(head);
        let q = &mut self.queues[qi];
        let slot = q.device + 4 + 8 * u64::from(q.used_idx % q.num as u16);
        let mut e = [0u8; 8];
        e[0..4].copy_from_slice(&head.to_le_bytes());
        e[4..8].copy_from_slice(&written.to_le_bytes());
        mem.write(slot, &e);
        q.used_idx = q.used_idx.wrapping_add(1);
        mem.write(q.device + 2, &q.used_idx.to_le_bytes());
        self.interrupt |= 1;
    }

    /// Complete the held requests, newest first (so completions come out
    /// of order).
    pub fn release(&mut self, mem: &mut FakeMem) {
        while let Some((qi, head, written)) = self.pending.pop() {
            self.complete(qi, u32::from(head), written, mem);
        }
    }
}

impl FakeDevice for SimVirtio {
    fn read(&mut self, off: u64, w: Width, _mem: &mut FakeMem) -> u64 {
        if off >= 0x100 {
            if self.config_churn > 0 {
                self.config_churn -= 1;
                self.generation += 1;
            }
            let at = (off - 0x100) as usize;
            let mut v = 0u64;
            for i in 0..w.bytes() as usize {
                v |= u64::from(self.config.get(at + i).copied().unwrap_or(0)) << (8 * i);
            }
            return v;
        }
        u64::from(match off {
            0x000 => self.magic,
            0x004 => self.version,
            0x008 => self.device_type,
            0x00c => 0x554d_4551,
            0x010 => match self.feat_sel {
                0 => self.offered as u32,
                1 => (self.offered >> 32) as u32,
                _ => 0,
            },
            0x034 => self.queue().map_or(0, |q| q.num_max),
            0x044 => self.queue().map_or(0, |q| q.ready),
            0x060 => self.interrupt,
            0x070 => {
                if self.lag_left > 0 {
                    if self.lag_left != u32::MAX {
                        self.lag_left -= 1;
                    }
                    self.lag_value
                } else {
                    self.status
                }
            }
            0x0fc => {
                self.generation_reads += 1;
                self.generation
            }
            _ => 0,
        })
    }

    fn write(&mut self, off: u64, _w: Width, v: u64, mem: &mut FakeMem) {
        let v32 = v as u32;
        match off {
            0x014 => self.feat_sel = v32,
            0x020 => match self.drv_sel {
                0 => self.accepted = (self.accepted & !0xffff_ffff) | u64::from(v32),
                1 => self.accepted = (self.accepted & 0xffff_ffff) | (u64::from(v32) << 32),
                _ => {}
            },
            0x024 => self.drv_sel = v32,
            0x030 => self.queue_sel = v32,
            0x038 => {
                if let Some(q) = self.queue() {
                    q.num = v32
                }
            }
            0x044 => {
                if let Some(q) = self.queue() {
                    q.ready = v32
                }
            }
            0x050 => self.notify(v32 as usize, mem),
            0x064 => self.interrupt &= !v32,
            0x070 => {
                self.status_log.push(v32);
                if v32 == 0 {
                    self.reset();
                } else {
                    let mut s = v32;
                    let bad = self.refuse_features || self.accepted & !self.offered != 0;
                    if s & status::FEATURES_OK != 0 && self.status & status::FEATURES_OK == 0 && bad {
                        s &= !status::FEATURES_OK;
                    }
                    // the device keeps its own needs-reset bit
                    self.status = s | (self.status & status::DEVICE_NEEDS_RESET);
                }
            }
            0x080 => self.queue_lo(v32, |q| &mut q.desc),
            0x084 => self.queue_hi(v32, |q| &mut q.desc),
            0x090 => self.queue_lo(v32, |q| &mut q.driver),
            0x094 => self.queue_hi(v32, |q| &mut q.driver),
            0x0a0 => self.queue_lo(v32, |q| &mut q.device),
            0x0a4 => self.queue_hi(v32, |q| &mut q.device),
            _ => {}
        }
    }
}

impl SimVirtio {
    fn queue_lo(&mut self, v: u32, f: impl FnOnce(&mut SimQueue) -> &mut u64) {
        if let Some(q) = self.queue() {
            let a = f(q);
            *a = (*a & !0xffff_ffff) | u64::from(v);
        }
    }
    fn queue_hi(&mut self, v: u32, f: impl FnOnce(&mut SimQueue) -> &mut u64) {
        if let Some(q) = self.queue() {
            let a = f(q);
            *a = (*a & 0xffff_ffff) | (u64::from(v) << 32);
        }
    }
}
