//! Block devices from user space, on the fake machine: a system call on
//! `/dev/blkN` blocks its thread and the device's interrupt completes it.
//! The disk is the simulated virtio block device of the driver tests,
//! behind the kernel's own driver model and dispatch table.

use std::cell::RefCell;
use std::rc::Rc;

use super::signals::sigaction;
use super::virtio_blk::{Disk, DiskState};
use super::virtsim::SimVirtio;
use super::*;
use crate::block::virtio_blk::{F_FLUSH, F_RO, POOL};
use crate::block::{BlockId, SECTOR};
use crate::dev::Resource;
use crate::dev::platform::Node;
use crate::hal::{IrqChip, IrqSpec};
use crate::irq::{self, IrqReturn, Line, Raised, Trigger};
use crate::syscall::blk::BLK_TIMEOUT_NS;
use crate::testutil::{FAKE_GIC, FAKE_LINES};
use crate::virtio::mmio;

const SLOT: u64 = 0x0a00_0000;
/// The disk's interrupt: shared interrupt 16, rising edge, as QEMU's
/// `virt` machine describes its first virtio-mmio slot.
const IRQ: [u32; 3] = [0, 16, 1];
/// The line the machine's irq domain makes of it.
const LINE: u32 = 48;
const V1: u64 = 1 << 32;

/// The simulated disk behind a booted kernel.
struct Machine {
    sim: Rc<RefCell<SimVirtio>>,
    state: Rc<RefCell<DiskState>>,
}

/// Boot with a virtio disk of `sectors` sectors (sector n is filled with
/// the byte n) offering `features`, described by a platform node the way
/// the device tree describes it.
fn boot<F: TestFrame>(cmdline: &str, sectors: u64, features: u64) -> (Sim<F>, Machine) {
    let state = Rc::new(RefCell::new(DiskState { data: (0..sectors * SECTOR).map(|i| (i / SECTOR) as u8).collect(), ..Default::default() }));
    let mut sim = SimVirtio::new(2, V1 | features, 64);
    sim.config[0..8].copy_from_slice(&sectors.to_le_bytes());
    sim.backend = Box::new(Disk(state.clone()));
    let sim = Rc::new(RefCell::new(sim));
    let mut hal = FakeHal::<F>::default();
    let wire = sim.clone();
    hal.attach(SLOT, mmio::REGION, Box::new(sim.clone()), LINE, Rc::new(move || wire.borrow().interrupt != 0));
    let node = Node {
        path: "/virtio_mmio@a000000".into(),
        compatible: vec![mmio::COMPATIBLE.into()],
        resources: vec![Resource::Window(SLOT, mmio::REGION), Resource::Irq(IrqSpec::new(&IRQ).unwrap().with_parent(FAKE_GIC))],
    };
    (Sim::boot_on(hal, vec![node], cmdline), Machine { sim, state })
}

/// The machine loop, idle, takes whatever interrupt the devices raise.
fn deliver<F: TestFrame>(sim: &mut Sim<F>) {
    sim.pump();
    sim.k.hal.sample();
    sim.k.service_irqs(false);
    sim.pump();
}

fn pread<F: TestFrame>(sim: &mut Sim<F>, tid: Pid, fd: u64, buf: u64, len: u64, off: u64) -> Option<i64> {
    sim.try_sys(tid, Sys::Pread64, &[fd, buf, len, off])
}

/// A read that the interrupt completes: the bytes read.
fn read_at<F: TestFrame>(sim: &mut Sim<F>, tid: Pid, fd: u64, len: u64, off: u64) -> Vec<u8> {
    let buf = sim.alloc(tid, len);
    assert_eq!(pread(sim, tid, fd, buf, len, off), None, "the caller is parked until the interrupt");
    deliver(sim);
    let n = sim.woke(tid);
    assert!(n >= 0, "pread: {n}");
    sim.get(tid, buf, n as usize)
}

fn free_buffers<F: TestFrame>(sim: &mut Sim<F>) -> usize {
    let k = &mut sim.k;
    let dev = k.blocks.get(BlockId(0)).unwrap();
    let mut held = Vec::new();
    while let Some(b) = dev.buffer(&mut k.hal, 512) {
        held.push(b);
    }
    let n = held.len();
    for b in held {
        dev.release(b);
    }
    n
}

/// The driver model lives in the kernel: the disk's driver registered its
/// interrupt in the kernel's dispatch table next to the tick and the UART,
/// with the line and trigger mode the irq domain made of the specifier.
fn the_disk_is_found_bound_and_registered_for_its_interrupt<F: TestFrame>() {
    let (mut sim, _) = boot::<F>("init=/bin/init", 64, 0);
    let log = sim.console();
    assert!(log.contains("[mos] virtio-blk: blk0: 64 sectors, block size 512, irq 48 (edge)"), "{log}");
    assert!(log.contains("[mos] devices: 2 records, 2 bound") && log.contains("[mos] devices: /virtio_mmio@a000000/virtio: virtio-blk"), "{log}");
    let line = |name: &str| sim.k.irqs.find(name).and_then(|id| sim.k.irqs.line(id));
    assert_eq!(line("virtio0"), Some(Line { number: LINE, trigger: Trigger::Edge }));
    assert_eq!(line("timer"), Some(Line { number: FAKE_LINES.timer, trigger: Trigger::Level }));
    assert_eq!(line("uart"), Some(Line { number: FAKE_LINES.console, trigger: Trigger::Level }));
    // each line was configured from its specifier, then unmasked
    assert_eq!(sim.k.hal.configured.len(), 3);
    assert!(sim.k.hal.configured.contains(&Line { number: LINE, trigger: Trigger::Edge }));
    assert!([LINE, FAKE_LINES.timer, FAKE_LINES.console].iter().all(|l| sim.k.hal.enabled.contains(l)));
    let text = String::from_utf8(sim.slurp(1, "/proc/interrupts")).unwrap();
    assert!(text.contains(" 48:          0  edge   virtio0\n"), "{text}");
    // the device file
    let fd = sim.open(1, "/dev/blk0", abi::O_RDWR, 0);
    assert!(fd >= 0, "open: {fd}");
    let st = sim.k.stat_ofd(sim.k.ofd_of(1, fd as i32).unwrap()).unwrap();
    assert_eq!((st.mode & abi::S_IFMT, st.rdev), (abi::S_IFBLK, 0xfe00));
    let ino = sim.k.fs.resolve(&crate::fs::Ctx::kernel(), crate::fs::ROOT, b"/dev/blk0", true).unwrap();
    assert_eq!(sim.k.fs.stat(ino).unwrap().mode, abi::S_IFBLK | 0o600);
    assert_eq!(sim.open(1, "/dev/blk1", 0, 0), err(Errno::ENOENT));
}

/// A reader blocks with its request in flight and stays blocked, whatever
/// else happens, until the device's interrupt is delivered: ticks pass,
/// other events make blocked calls run again, the device has long finished,
/// and still nothing looks at it. This is the test that fails if anything
/// polls: the read would return before `deliver`.
fn a_blocked_block_read_wakes_on_the_interrupt_not_on_a_tick<F: TestFrame>() {
    let (mut sim, disk) = boot::<F>("init=/bin/init", 64, 0);
    let fd = sim.open(1, "/dev/blk0", abi::O_RDWR, 0) as u64;
    let buf = sim.alloc(1, 1024);
    assert_eq!(pread(&mut sim, 1, fd, buf, 1024, 3 * 512), None, "the request is in flight and the caller parked");
    // the device has completed the request and raised its interrupt
    assert_eq!(disk.sim.borrow().interrupt, mmio::INT_USED_RING);
    assert_eq!(disk.state.borrow().headers.len(), 1);
    // ... which is not delivered yet. Time passes, the tick fires, console
    // input arrives (an event: every blocked call runs again)
    for _ in 0..50 {
        sim.k.hal.pending.push_back(Raised::Line(FAKE_LINES.timer));
        sim.k.service_irqs(false);
        sim.type_keys(b"x");
        sim.advance(1_000_000);
    }
    assert!(sim.blocked(1), "nothing but the device's interrupt completes the read");
    assert_eq!((sim.k.irqs.count("virtio0"), sim.k.irqs.count("timer"), sim.k.irqs.count("uart")), (0, 50, 50));
    assert_eq!(disk.sim.borrow().interrupt, mmio::INT_USED_RING, "nobody touched the device");
    // the interrupt
    deliver(&mut sim);
    assert_eq!(sim.woke(1), 1024);
    assert_eq!(sim.get(1, buf, 1024), [vec![3u8; 512], vec![4u8; 512]].concat());
    assert_eq!(sim.k.irqs.count("virtio0"), 1);
    // acknowledged at the device by the handler, ended at the controller once
    assert_eq!(disk.sim.borrow().interrupt, 0);
    assert_eq!(sim.k.hal.ended.iter().filter(|&&l| l == LINE).count(), 1);
    assert_eq!((sim.k.irqs.spurious, sim.k.irqs.unknown), (0, 0));
    assert_eq!(free_buffers(&mut sim), POOL, "the request's buffer went back");
    assert!(sim.k.blk_done.is_empty() && sim.k.blk_orphans.is_empty());
}

/// Reads and writes move data, the file position moves with them, `fsync`
/// reaches the device, and each request takes one interrupt.
fn block_reads_writes_and_flushes_go_through_the_device<F: TestFrame>() {
    let (mut sim, disk) = boot::<F>("init=/bin/init", 64, 1 << F_FLUSH);
    let fd = sim.open(1, "/dev/blk0", abi::O_RDWR, 0) as u64;
    // a write at an offset
    let data: Vec<u8> = (0..1024u32).map(|i| (i % 251) as u8).collect();
    let src = sim.put(1, &data);
    assert_eq!(sim.try_sys(1, Sys::Pwrite64, &[fd, src, 1024, 10 * 512]), None);
    deliver(&mut sim);
    assert_eq!(sim.woke(1), 1024);
    assert_eq!(&disk.state.borrow().data[10 * 512..12 * 512], &data[..]);
    // sequential I/O through the file position
    assert_eq!(sim.sys(1, Sys::Lseek, &[fd, 20 * 512, 0]), 20 * 512);
    let one = sim.put(1, &[0x5a; 512]);
    assert_eq!(sim.try_sys(1, Sys::Write, &[fd, one, 512]), None);
    deliver(&mut sim);
    assert_eq!(sim.woke(1), 512);
    assert_eq!(sim.sys(1, Sys::Lseek, &[fd, 0, 1]), 21 * 512);
    assert_eq!(sim.sys(1, Sys::Lseek, &[fd, (-512i64) as u64, 1]), 20 * 512);
    let buf = sim.alloc(1, 512);
    assert_eq!(sim.try_sys(1, Sys::Read, &[fd, buf, 512]), None);
    deliver(&mut sim);
    assert_eq!(sim.woke(1), 512);
    assert_eq!(sim.get(1, buf, 512), [0x5a; 512]);
    assert_eq!(sim.sys(1, Sys::Lseek, &[fd, 0, 1]), 21 * 512);
    assert_eq!(sim.sys(1, Sys::Lseek, &[fd, 0, 2]), 64 * 512, "SEEK_END is the device size");
    // a call moves at most a page: the rest is the caller's next call
    assert_eq!(read_at(&mut sim, 1, fd, 8192, 0).len(), 4096);
    // fsync is a request of its own on a device with a write cache
    assert_eq!(sim.try_sys(1, Sys::Fsync, &[fd]), None);
    assert_eq!(disk.state.borrow().flushes, 1);
    deliver(&mut sim);
    assert_eq!(sim.woke(1), 0);
    assert_eq!(sim.k.irqs.count("virtio0"), 5, "five requests, five interrupts");
    // other files still have nothing to flush
    assert_eq!(sim.sys(1, Sys::Fsync, &[0]), 0);
    assert_eq!(free_buffers(&mut sim), POOL);
}

/// Offset and length must be whole blocks; the ends of the device behave
/// like the ends of a file; the device answers the size questions.
fn block_io_arguments_are_checked<F: TestFrame>() {
    let (mut sim, disk) = boot::<F>("init=/bin/init", 64, 0);
    let fd = sim.open(1, "/dev/blk0", abi::O_RDWR, 0) as u64;
    let buf = sim.alloc(1, 4096);
    let size = 64 * 512;
    assert_eq!(pread(&mut sim, 1, fd, buf, 100, 0), Some(err(Errno::EINVAL)));
    assert_eq!(pread(&mut sim, 1, fd, buf, 512, 3), Some(err(Errno::EINVAL)));
    assert_eq!(sim.sys(1, Sys::Pwrite64, &[fd, buf, 513, 0]), err(Errno::EINVAL));
    assert_eq!(pread(&mut sim, 1, fd, buf, 512, size), Some(0), "end of device");
    assert_eq!(pread(&mut sim, 1, fd, buf, 512, size + 512), Some(0));
    assert_eq!(pread(&mut sim, 1, fd, buf, 0, 0), Some(0));
    assert_eq!(sim.sys(1, Sys::Pwrite64, &[fd, buf, 0, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Pwrite64, &[fd, buf, 512, size]), err(Errno::ENOSPC));
    assert!(disk.state.borrow().headers.is_empty(), "none of that reached the device");
    // a transfer across the end is cut short there
    assert_eq!(read_at(&mut sim, 1, fd, 1024, size - 512), vec![63u8; 512]);
    // size, block size, read-only
    let out = sim.alloc(1, 8);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[fd, abi::BLKGETSIZE64, out]), 0);
    assert_eq!(sim.u64_at(1, out), size);
    // the request number is 32 bits: a C library that declares it `int`
    // passes this one, whose top bit is set, sign-extended
    sim.put(1, &[0; 8]);
    let out = sim.alloc(1, 8);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[fd, abi::BLKGETSIZE64 | 0xffff_ffff_0000_0000, out]), 0);
    assert_eq!(sim.u64_at(1, out), size);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[fd, abi::BLKSSZGET, out]), 0);
    assert_eq!(sim.u32_at(1, out), 512);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[fd, abi::BLKROGET, out]), 0);
    assert_eq!(sim.u32_at(1, out), 0);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[fd, abi::TCGETS, out]), err(Errno::ENOTTY));
    // a device without a write cache has nothing to flush
    assert_eq!(sim.sys(1, Sys::Fsync, &[fd]), 0);
    // a block device is one side of a read or a write, never both sides of
    // a copy inside the kernel
    let file = sim.open(1, "/tmp/copy", abi::O_RDWR | abi::O_CREAT, 0o600) as u64;
    assert_eq!(sim.sys(1, Sys::Sendfile, &[file, fd, 0, 512]), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::Sendfile, &[fd, file, 0, 512]), err(Errno::EINVAL));
    // poll never waits for one
    let set = sim.put(1, &[(fd as u32).to_le_bytes().to_vec(), (abi::POLLIN | abi::POLLOUT).to_le_bytes().to_vec(), vec![0, 0]].concat());
    assert_eq!(sim.sys(1, Sys::Ppoll, &[set, 1, 0, 0, 8]), 1);
}

/// A read-only disk refuses writes before anything reaches the device.
fn a_read_only_disk_refuses_writes<F: TestFrame>() {
    let (mut sim, disk) = boot::<F>("init=/bin/init", 64, 1 << F_RO);
    let fd = sim.open(1, "/dev/blk0", abi::O_RDWR, 0) as u64;
    let buf = sim.alloc(1, 512);
    assert_eq!(sim.sys(1, Sys::Pwrite64, &[fd, buf, 512, 0]), err(Errno::EPERM));
    let out = sim.alloc(1, 8);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[fd, abi::BLKROGET, out]), 0);
    assert_eq!(sim.u32_at(1, out), 1);
    assert!(disk.state.borrow().headers.is_empty());
    assert_eq!(read_at(&mut sim, 1, fd, 512, 512), vec![1u8; 512]);
}

/// A request the device fails comes back as an I/O error, buffer returned.
fn a_failed_request_is_an_io_error<F: TestFrame>() {
    let (mut sim, disk) = boot::<F>("init=/bin/init", 64, 1 << F_FLUSH);
    let fd = sim.open(1, "/dev/blk0", abi::O_RDWR, 0) as u64;
    disk.state.borrow_mut().force_status = Some(crate::block::virtio_blk::S_IOERR);
    let buf = sim.alloc(1, 512);
    assert_eq!(pread(&mut sim, 1, fd, buf, 512, 0), None);
    deliver(&mut sim);
    assert_eq!(sim.woke(1), err(Errno::EIO));
    assert_eq!(sim.try_sys(1, Sys::Pwrite64, &[fd, buf, 512, 0]), None);
    deliver(&mut sim);
    assert_eq!(sim.woke(1), err(Errno::EIO));
    assert_eq!(sim.try_sys(1, Sys::Fsync, &[fd]), None);
    deliver(&mut sim);
    assert_eq!(sim.woke(1), err(Errno::EIO));
    disk.state.borrow_mut().force_status = Some(crate::block::virtio_blk::S_UNSUPP);
    assert_eq!(sim.try_sys(1, Sys::Fsync, &[fd]), None);
    deliver(&mut sim);
    assert_eq!(sim.woke(1), err(Errno::EOPNOTSUPP));
    assert_eq!(free_buffers(&mut sim), POOL);
    // bad user memory fails before a request is made, and gives the
    // buffer back
    let n = disk.state.borrow().headers.len();
    assert_eq!(sim.sys(1, Sys::Pwrite64, &[fd, 0x10, 512, 0]), err(Errno::EFAULT));
    assert_eq!((disk.state.borrow().headers.len(), free_buffers(&mut sim)), (n, POOL));
}

/// The negative control of the QEMU test (`mos.irq_off=virtio0`): with the
/// line masked at the controller the request never completes, although the
/// device has done its part and the machine loop keeps running. After the
/// time limit the kernel stops the device and fails the request.
fn with_the_line_masked_a_block_request_never_completes<F: TestFrame>() {
    let (mut sim, disk) = boot::<F>("init=/bin/init mos.irq_off=virtio0", 64, 0);
    assert!(sim.console().contains("[mos] irq: virtio0 left masked (mos.irq_off)"), "{}", sim.console());
    assert!(!sim.k.hal.enabled.contains(&LINE));
    let fd = sim.open(1, "/dev/blk0", abi::O_RDWR, 0) as u64;
    let buf = sim.alloc(1, 512);
    assert_eq!(pread(&mut sim, 1, fd, buf, 512, 0), None);
    assert_eq!(disk.sim.borrow().interrupt, mmio::INT_USED_RING, "the device is done and is asking");
    for _ in 0..2000 {
        sim.k.hal.pending.push_back(Raised::Line(FAKE_LINES.timer));
        deliver(&mut sim);
        sim.advance(1_000_000);
    }
    assert!(sim.blocked(1));
    assert_eq!((sim.k.irqs.count("virtio0"), sim.k.irqs.count("timer")), (0, 2000));
    // thirty seconds without a completion: the device is given up
    sim.advance(BLK_TIMEOUT_NS);
    assert_eq!(sim.woke(1), err(Errno::EIO));
    let log = sim.console();
    assert!(log.contains("[mos] blk0: no completion in 30 s") && log.contains("[mos] block: request timed out; stopping the device"), "{log}");
    assert_eq!(*disk.sim.borrow().status_log.last().unwrap(), 0, "reset, so it no longer uses the buffer");
    assert_eq!(free_buffers(&mut sim), POOL);
    // it takes nothing more
    assert_eq!(pread(&mut sim, 1, fd, buf, 512, 0), Some(err(Errno::EIO)));
    assert_eq!(free_buffers(&mut sim), POOL);
    // a name that is no line's is reported, not ignored
    let (sim, _) = boot::<F>("init=/bin/init mos.irq_off=nobody", 64, 0);
    assert!(sim.console().contains("[mos] irq: no line named nobody (mos.irq_off)"));
}

/// A wait for a block device is not cut short by a signal, as on Linux:
/// the handler runs once the request has completed, and the call returns
/// its data, not `EINTR`.
fn a_signal_waits_for_the_block_request<F: TestFrame>() {
    let (mut sim, _) = boot::<F>("init=/bin/init", 64, 0);
    let c = sim.fork(1);
    const HANDLER: u64 = 0x40_1800;
    assert_eq!(sigaction(&mut sim, c, abi::SIGUSR1, HANDLER, 0, 0), 0);
    let fd = sim.open(c, "/dev/blk0", 0, 0) as u64;
    let buf = sim.alloc(c, 512);
    assert_eq!(pread(&mut sim, c, fd, buf, 512, 5 * 512), None);
    assert_eq!(sim.sys(1, Sys::Kill, &[c as u64, abi::SIGUSR1 as u64]), 0);
    sim.advance(1_000_000);
    assert!(sim.blocked(c), "the signal is pending; the request goes on");
    deliver(&mut sim);
    // the read completed with its data, and now the handler runs
    let f = &sim.k.threads[&c].frame;
    assert_eq!((f.pc(), f.arg0()), (HANDLER, abi::SIGUSR1 as u64));
    assert_eq!(sim.get(c, buf, 512), [5u8; 512]);
}

/// SIGKILL does end the wait. The request is still in flight: when its
/// completion arrives nobody waits for it, and its buffer goes back to the
/// device.
fn a_killed_reader_gives_its_buffer_back<F: TestFrame>() {
    let (mut sim, disk) = boot::<F>("init=/bin/init", 64, 0);
    disk.sim.borrow_mut().hold = true;
    let c = sim.fork(1);
    let fd = sim.open(c, "/dev/blk0", 0, 0) as u64;
    let buf = sim.alloc(c, 512);
    assert_eq!(pread(&mut sim, c, fd, buf, 512, 0), None);
    assert_eq!(free_buffers(&mut sim), POOL - 1);
    assert_eq!(sim.sys(1, Sys::Kill, &[c as u64, abi::SIGKILL as u64]), 0);
    sim.pump();
    assert_eq!(sim.wait4(1, c as i64, 0), Some((c as i64, abi::SIGKILL as u32)));
    assert_eq!((sim.k.blk_orphans.len(), free_buffers(&mut sim)), (1, POOL - 1), "the device still has the buffer");
    // the device completes it; the next request's reap finds it
    disk.sim.borrow_mut().release(&mut sim.k.hal.mem);
    disk.sim.borrow_mut().hold = false;
    let fd = sim.open(1, "/dev/blk0", 0, 0) as u64;
    assert_eq!(read_at(&mut sim, 1, fd, 512, 512), vec![1u8; 512]);
    assert!(sim.k.blk_orphans.is_empty() && sim.k.blk_done.is_empty());
    assert_eq!(free_buffers(&mut sim), POOL);

    // killed after another reader's reap had already collected its
    // completion: the buffer goes back at once
    disk.sim.borrow_mut().hold = true;
    let (a, b) = (sim.fork(1), sim.fork(1));
    let (fa, fb) = (sim.open(a, "/dev/blk0", 0, 0) as u64, sim.open(b, "/dev/blk0", 0, 0) as u64);
    let (ba, bb) = (sim.alloc(a, 512), sim.alloc(b, 512));
    assert_eq!(pread(&mut sim, a, fa, ba, 512, 0), None);
    assert_eq!(pread(&mut sim, b, fb, bb, 512, 512), None);
    disk.sim.borrow_mut().release(&mut sim.k.hal.mem);
    sim.k.hal.sample();
    sim.k.service_irqs(false);
    // one of them runs first and reaps both completions
    assert!(matches!(sim.k.schedule(), Next::Run(_)));
    let (done, waiting) = if sim.ret(a).is_some() { (a, b) } else { (b, a) };
    assert_eq!((sim.ret(done), sim.k.blk_done.len()), (Some(512), 1));
    sim.k.exit_process(waiting, 9);
    assert!(sim.k.blk_done.is_empty() && sim.k.blk_orphans.is_empty());
    assert_eq!(free_buffers(&mut sim), POOL);
}

/// A request belongs to the system call that made it. When that call ends
/// another way (here its descriptor is closed under it by another thread,
/// and the retry fails), the thread's next block call must start a request
/// of its own, not take over the old one: that would report a write that
/// was never made.
fn a_request_whose_call_ended_is_not_taken_over_by_the_next_call<F: TestFrame>() {
    let (mut sim, disk) = boot::<F>("init=/bin/init", 64, 0);
    disk.sim.borrow_mut().hold = true;
    let ctid = sim.alloc(1, 8);
    let other = sim.thread(1, ctid);
    let fd = sim.open(1, "/dev/blk0", abi::O_RDWR, 0) as u64;
    let buf = sim.alloc(1, 512);
    assert_eq!(pread(&mut sim, 1, fd, buf, 512, 7 * 512), None);
    // the other thread closes the descriptor; the parked read runs again
    // and fails
    assert_eq!(sim.sys(other, Sys::Close, &[fd]), 0);
    assert_eq!(sim.woke(1), err(Errno::EBADF));
    assert!(sim.k.threads[&1].blk.is_none(), "the request is nobody's now");
    assert_eq!((sim.k.blk_orphans.len(), free_buffers(&mut sim)), (1, POOL - 1));
    // the thread's next call on the device is a request of its own
    let fd = sim.open(1, "/dev/blk0", abi::O_RDWR, 0) as u64;
    let data = sim.put(1, &[0xc4; 512]);
    assert_eq!(sim.try_sys(1, Sys::Pwrite64, &[fd, data, 512, 2 * 512]), None);
    assert_eq!(disk.state.borrow().headers.len(), 2, "submitted, not answered from the old request");
    disk.sim.borrow_mut().release(&mut sim.k.hal.mem);
    deliver(&mut sim);
    assert_eq!(sim.woke(1), 512);
    assert_eq!(&disk.state.borrow().data[2 * 512..3 * 512], &[0xc4; 512][..]);
    assert!(sim.k.blk_orphans.is_empty() && sim.k.blk_done.is_empty());
    assert_eq!(free_buffers(&mut sim), POOL);

    // the same when the retry parks for something else: the descriptor now
    // names a pipe, and the thread waits for that, as any reader of a pipe
    // does (a signal interrupts it)
    const HANDLER: u64 = 0x40_1800;
    assert_eq!(sigaction(&mut sim, 1, abi::SIGUSR1, HANDLER, 0, 0), 0);
    assert_eq!(sim.try_sys(1, Sys::Read, &[fd, buf, 512]), None);
    let pipe = sim.alloc(1, 8);
    assert_eq!(sim.sys(other, Sys::Pipe2, &[pipe, 0]), 0);
    let rd = sim.u32_at(other, pipe) as u64;
    assert_eq!(sim.sys(other, Sys::Dup3, &[rd, fd, 0]), fd as i64);
    sim.pump();
    assert!(sim.blocked(1) && sim.k.threads[&1].blk.is_none());
    assert_eq!(sim.k.blk_orphans.len(), 1);
    assert_eq!(sim.sys(other, Sys::Tgkill, &[1, 1, abi::SIGUSR1 as u64]), 0);
    sim.pump();
    let f = &sim.k.threads[&1].frame;
    assert_eq!((f.pc(), f.arg0()), (HANDLER, abi::SIGUSR1 as u64), "the signal interrupted the wait: it is no block device wait any more");
}

/// Requests whose threads are gone still hold their buffers until their
/// completions are collected, and nobody is waiting to collect them. The
/// next caller does it before it asks for a buffer, so that killing a
/// process with the whole pool in flight does not take the disk with it.
fn orphans_holding_every_buffer_do_not_wedge_the_device<F: TestFrame>() {
    let (mut sim, disk) = boot::<F>("init=/bin/init", 64, 0);
    disk.sim.borrow_mut().hold = true;
    for i in 0..POOL as u64 {
        let c = sim.fork(1);
        let fd = sim.open(c, "/dev/blk0", 0, 0) as u64;
        let buf = sim.alloc(c, 512);
        assert_eq!(pread(&mut sim, c, fd, buf, 512, i * 512), None);
        sim.k.exit_process(c, 9);
    }
    assert_eq!((sim.k.blk_orphans.len(), free_buffers(&mut sim)), (POOL, 0));
    // a reader that comes now has to wait: no buffer, no request
    let fd = sim.open(1, "/dev/blk0", 0, 0) as u64;
    let buf = sim.alloc(1, 512);
    assert_eq!(pread(&mut sim, 1, fd, buf, 512, 9 * 512), None);
    assert_eq!(disk.state.borrow().headers.len(), POOL);
    // the device completes the orphans; the interrupt runs the reader
    // again, which collects them, gets a buffer and submits
    disk.sim.borrow_mut().hold = false;
    disk.sim.borrow_mut().release(&mut sim.k.hal.mem);
    deliver(&mut sim);
    assert!(sim.k.blk_orphans.is_empty());
    assert_eq!(disk.state.borrow().headers.len(), POOL + 1);
    deliver(&mut sim);
    assert_eq!(sim.woke(1), 512);
    assert_eq!(sim.get(1, buf, 512), [9u8; 512]);
    assert_eq!(free_buffers(&mut sim), POOL);
}

/// The same with a device that never answers: nobody waits for the
/// orphans, so nobody would give the device up on their behalf. The caller
/// that finds no buffer does, once an orphan has run out of time.
fn orphans_of_a_dead_device_are_given_up_by_the_next_caller<F: TestFrame>() {
    let (mut sim, disk) = boot::<F>("init=/bin/init", 64, 0);
    disk.sim.borrow_mut().hold = true;
    for i in 0..POOL as u64 {
        let c = sim.fork(1);
        let fd = sim.open(c, "/dev/blk0", 0, 0) as u64;
        let buf = sim.alloc(c, 512);
        assert_eq!(pread(&mut sim, c, fd, buf, 512, i * 512), None);
        sim.k.exit_process(c, 9);
    }
    let fd = sim.open(1, "/dev/blk0", 0, 0) as u64;
    let buf = sim.alloc(1, 512);
    assert_eq!(pread(&mut sim, 1, fd, buf, 512, 0), None);
    sim.advance(BLK_TIMEOUT_NS / 2);
    assert!(sim.blocked(1));
    sim.advance(BLK_TIMEOUT_NS / 2 + 1);
    assert_eq!(sim.woke(1), err(Errno::EIO), "the device was stopped and takes nothing more");
    assert!(sim.console().contains("[mos] blk0: no completion in 30 s"), "{}", sim.console());
    assert_eq!(*disk.sim.borrow().status_log.last().unwrap(), 0, "reset");
    assert!(sim.k.blk_orphans.is_empty() && sim.k.blk_done.is_empty());
    assert_eq!(free_buffers(&mut sim), POOL);
}

/// A device whose reset does not complete may still be using the buffers,
/// so they are not taken back; the waiting thread is released all the
/// same, and should its completion ever turn up, nobody waits for it.
fn a_device_that_cannot_be_stopped_keeps_its_buffer_but_not_the_thread<F: TestFrame>() {
    let (mut sim, disk) = boot::<F>("init=/bin/init", 64, 0);
    disk.sim.borrow_mut().hold = true;
    let fd = sim.open(1, "/dev/blk0", 0, 0) as u64;
    let buf = sim.alloc(1, 512);
    assert_eq!(pread(&mut sim, 1, fd, buf, 512, 0), None);
    // the reset never reads back; the driver's bounded wait for it runs
    // on the clock drivers read
    disk.sim.borrow_mut().reset_lag = u32::MAX;
    sim.k.hal.driver_clock_step = 1_000_000;
    sim.advance(BLK_TIMEOUT_NS);
    assert_eq!(sim.woke(1), err(Errno::EIO));
    assert!(sim.console().contains("[mos] virtio-blk: reset failed"), "{}", sim.console());
    assert_eq!(free_buffers(&mut sim), POOL - 1, "the device may still write to it");
    assert_eq!(sim.k.blk_orphans.len(), 1);
    assert_eq!(pread(&mut sim, 1, fd, buf, 512, 0), Some(err(Errno::EIO)));
}

/// SIGKILL ends the wait whatever else is pending with it.
fn sigkill_ends_a_block_wait_even_behind_another_signal<F: TestFrame>() {
    let (mut sim, disk) = boot::<F>("init=/bin/init", 64, 0);
    disk.sim.borrow_mut().hold = true;
    let c = sim.fork(1);
    let fd = sim.open(c, "/dev/blk0", 0, 0) as u64;
    let buf = sim.alloc(c, 512);
    assert_eq!(pread(&mut sim, c, fd, buf, 512, 0), None);
    // a signal with a lower number, which is the one a blocked call would
    // be asked about first
    assert_eq!(sim.sys(1, Sys::Kill, &[c as u64, abi::SIGINT as u64]), 0);
    sim.advance(1_000_000);
    assert!(sim.blocked(c), "not SIGKILL: the request goes on");
    assert_eq!(sim.sys(1, Sys::Kill, &[c as u64, abi::SIGKILL as u64]), 0);
    sim.pump();
    let (pid, status) = sim.wait4(1, c as i64, 0).unwrap();
    assert_eq!(pid, c as i64);
    assert!(status == abi::SIGINT as u32 || status == abi::SIGKILL as u32, "killed: {status:#x}");
    assert_eq!(sim.k.blk_orphans.len(), 1);
}

/// A buffer is cleared before it is used again: a device that claims to
/// have written a read's data without writing it cannot hand one caller
/// what another caller put into the same frame.
fn a_reused_buffer_does_not_carry_old_data<F: TestFrame>() {
    let (mut sim, disk) = boot::<F>("init=/bin/init", 64, 0);
    let fd = sim.open(1, "/dev/blk0", abi::O_RDWR, 0) as u64;
    let secret = sim.put(1, &[0x5e; 512]);
    assert_eq!(sim.try_sys(1, Sys::Pwrite64, &[fd, secret, 512, 0]), None);
    deliver(&mut sim);
    assert_eq!(sim.woke(1), 512);
    disk.state.borrow_mut().lie = true;
    assert_eq!(read_at(&mut sim, 1, fd, 512, 512), vec![0u8; 512]);
}

/// More readers than the device has buffers: the extra one waits without a
/// request in flight, and gets its turn when a completion frees a buffer.
/// (Two readers refused at once must not keep waking each other: the
/// scheduler has to go idle for the interrupt to be taken at all.)
fn readers_beyond_the_buffer_pool_wait_their_turn<F: TestFrame>() {
    let (mut sim, disk) = boot::<F>("init=/bin/init", 64, 0);
    disk.sim.borrow_mut().hold = true;
    let n = POOL + 2;
    let mut readers = Vec::new();
    for i in 0..n as u64 {
        let c = sim.fork(1);
        let fd = sim.open(c, "/dev/blk0", 0, 0) as u64;
        let buf = sim.alloc(c, 512);
        assert_eq!(pread(&mut sim, c, fd, buf, 512, i * 512), None);
        readers.push((c, buf));
    }
    // `pump` returned: the scheduler is idle although two readers were
    // refused a buffer
    assert_eq!(disk.state.borrow().headers.len(), POOL, "two readers have no request in flight");
    assert_eq!(free_buffers(&mut sim), 0);
    disk.sim.borrow_mut().hold = false;
    disk.sim.borrow_mut().release(&mut sim.k.hal.mem);
    deliver(&mut sim);
    // the first eight are done; that let the other two submit
    assert_eq!(readers.iter().filter(|(c, _)| sim.ret(*c) == Some(512)).count(), POOL);
    assert_eq!(disk.state.borrow().headers.len(), n);
    deliver(&mut sim);
    for (i, (c, buf)) in readers.into_iter().enumerate() {
        assert_eq!(sim.ret(c), Some(512), "reader {i}");
        assert_eq!(sim.get(c, buf, 512), vec![i as u8; 512]);
    }
    assert_eq!(free_buffers(&mut sim), POOL);
}

/// `mos.ramdisk=KIB`: a block device without an interrupt. Its requests are
/// complete by the time the submitting call looks, so the call returns
/// without ever parking the thread.
fn a_ram_disk_completes_without_an_interrupt<F: TestFrame>() {
    let mut sim = Sim::<F>::boot_with("init=/bin/init mos.ramdisk=32");
    assert!(sim.console().contains("[mos] ramdisk: blk0: 32 KiB"), "{}", sim.console());
    let fd = sim.open(1, "/dev/blk0", abi::O_RDWR, 0) as u64;
    assert!((fd as i64) >= 0);
    let out = sim.alloc(1, 8);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[fd, abi::BLKGETSIZE64, out]), 0);
    assert_eq!(sim.u64_at(1, out), 32 * 1024);
    let data = sim.put(1, &[0xa5; 1024]);
    assert_eq!(sim.sys(1, Sys::Pwrite64, &[fd, data, 1024, 512]), 1024);
    assert_eq!(sim.sys(1, Sys::Fsync, &[fd]), 0);
    let buf = sim.alloc(1, 2048);
    assert_eq!(sim.sys(1, Sys::Pread64, &[fd, buf, 2048, 0]), 2048);
    assert_eq!(sim.get(1, buf, 2048), [vec![0u8; 512], vec![0xa5; 1024], vec![0u8; 512]].concat());
    assert!(sim.k.irqs.find("virtio0").is_none() && sim.k.blk_done.is_empty());
    // a size the heap cannot hold is reported and skipped
    let sim = Sim::<F>::boot_with("init=/bin/init mos.ramdisk=18014398509481984");
    assert!(sim.console().contains("[mos] ramdisk: cannot make one of 18014398509481984 KiB"));
    let mut sim = sim;
    assert_eq!(sim.open(1, "/dev/blk0", 0, 0), err(Errno::ENOENT));
}

/// Before power-off every driver is unbound: the device is reset, its line
/// masked and its handler removed, its DMA frames returned.
fn shutdown_unbinds_the_drivers<F: TestFrame>() {
    let (mut sim, disk) = boot::<F>("init=/bin/init", 64, 0);
    disk.sim.borrow_mut().hold = true;
    let fd = sim.open(1, "/dev/blk0", abi::O_RDWR, 0) as u64;
    let buf = sim.alloc(1, 512);
    assert_eq!(pread(&mut sim, 1, fd, buf, 512, 0), None);
    let free = sim.k.frames.free_frames();
    let held = sim.k.devices.dma_frames();
    assert_eq!(held, 3 + 1 + POOL, "queue, request slots and buffer pool");
    sim.k.shutdown_devices();
    assert!(sim.console().contains("[mos] devices: all unbound, 0 DMA frames not returned"), "{}", sim.console());
    assert_eq!(sim.k.frames.free_frames(), free + held);
    assert_eq!((sim.k.devices.dma_frames(), sim.k.irqs.len()), (0, 2));
    assert!(!sim.k.hal.enabled.contains(&LINE) && sim.k.irqs.find("virtio0").is_none());
    assert_eq!(*disk.sim.borrow().status_log.last().unwrap(), 0);
    // the request that was in flight ends with "no such device"
    assert_eq!(sim.woke(1), err(Errno::ENODEV));
    assert_eq!(pread(&mut sim, 1, fd, buf, 512, 0), Some(err(Errno::ENODEV)));
    assert_eq!(sim.sys(1, Sys::Lseek, &[fd, 0, 2]), err(Errno::ENODEV));
    // an interrupt from the line now is nobody's: masked, counted, logged
    sim.k.hal.pending.push_back(Raised::Line(LINE));
    sim.k.service_irqs(false);
    assert_eq!(sim.k.irqs.unknown, 1);
}

/// A level-triggered line whose handler never claims the interrupt would
/// be raised for ever: at the limit the kernel masks it and says so. An
/// edge-triggered line in the same position is only counted.
fn a_level_line_nobody_quiets_is_masked<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let (level, edge) = (Line { number: 60, trigger: Trigger::Level }, Line { number: 61, trigger: Trigger::Edge });
    sim.k.irqs.request(level, "stuck", Box::new(|_| IrqReturn::None)).unwrap();
    sim.k.irqs.request(edge, "idle", Box::new(|_| IrqReturn::None)).unwrap();
    sim.k.hal.irq_set_enabled(60, true);
    sim.k.hal.irq_set_enabled(61, true);
    for _ in 0..irq::STUCK_LIMIT {
        sim.k.hal.pending.extend([Raised::Line(60), Raised::Line(61)]);
        sim.k.service_irqs(true);
    }
    assert!(!sim.k.hal.enabled.contains(&60), "masked: nobody quiets the device");
    assert!(sim.k.hal.enabled.contains(&61), "an edge line cannot storm");
    assert_eq!(sim.console().matches("[mos] irq 60: raised 1000 times and never claimed by its handler, line masked").count(), 1);
    assert_eq!((sim.k.irqs.count("stuck"), sim.k.irqs.count("idle")), (1000, 1000));
    assert_eq!(sim.k.hal.ended.iter().filter(|&&l| l == 60).count(), 1000, "each one was still ended");
}

/// The tick and the console request their interrupts like any driver. A
/// machine that cannot provide one is reported, and the kernel goes on
/// without it.
fn built_in_sources_register_like_drivers<F: TestFrame>() {
    // firmware names no console interrupt
    let mut hal = FakeHal::<F>::default();
    hal.no_console_irq = true;
    let mut sim = Sim::boot_on(hal, Vec::new(), "init=/bin/init");
    assert!(sim.console().contains("[mos] console: no receive interrupt: no console input"), "{}", sim.console());
    assert_eq!((sim.k.irqs.len(), sim.k.irqs.find("uart")), (1, None));
    assert!(!sim.k.hal.console_irq);
    let text = String::from_utf8(sim.slurp(1, "/proc/interrupts")).unwrap();
    assert!(text.starts_with("           CPU0\n 30:          0  level  timer\nSPU:"), "{text}");
    // the controller refuses the tick's line: registered, then taken out
    // again, and reported
    let mut hal = FakeHal::<F>::default();
    hal.refuse_line = Some(FAKE_LINES.timer);
    let sim = Sim::boot_on(hal, Vec::new(), "init=/bin/init");
    assert!(sim.console().contains("[mos] irq: no interrupt for timer: BadTrigger (specifier [1, e, 4])"), "{}", sim.console());
    assert_eq!((sim.k.irqs.len(), sim.k.irqs.find("timer")), (1, None));
    assert!(!sim.k.hal.enabled.contains(&FAKE_LINES.timer));
}

both_arches!(
    the_disk_is_found_bound_and_registered_for_its_interrupt,
    a_blocked_block_read_wakes_on_the_interrupt_not_on_a_tick,
    block_reads_writes_and_flushes_go_through_the_device,
    block_io_arguments_are_checked,
    a_read_only_disk_refuses_writes,
    a_failed_request_is_an_io_error,
    with_the_line_masked_a_block_request_never_completes,
    a_signal_waits_for_the_block_request,
    a_killed_reader_gives_its_buffer_back,
    a_request_whose_call_ended_is_not_taken_over_by_the_next_call,
    orphans_holding_every_buffer_do_not_wedge_the_device,
    orphans_of_a_dead_device_are_given_up_by_the_next_caller,
    a_device_that_cannot_be_stopped_keeps_its_buffer_but_not_the_thread,
    sigkill_ends_a_block_wait_even_behind_another_signal,
    a_reused_buffer_does_not_carry_old_data,
    readers_beyond_the_buffer_pool_wait_their_turn,
    a_ram_disk_completes_without_an_interrupt,
    shutdown_unbinds_the_drivers,
    a_level_line_nobody_quiets_is_masked,
    built_in_sources_register_like_drivers,
);
