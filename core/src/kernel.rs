//! The kernel proper: all state, the scheduler, signal delivery, process
//! lifecycle and program loading.
//!
//! # Execution model
//!
//! There is one kernel stack and no kernel preemption. The machine-specific
//! loop asks [`Kernel::schedule`] what to do next, enters user mode for the
//! chosen thread, and hands the trap that ends it to [`Kernel::handle_trap`].
//! A syscall that cannot complete does not sleep inside the kernel: it
//! returns [`SysErr::Block`], the thread is parked with its registers
//! untouched, and the call is simply run again when something has changed.
//! Futex waits and sleeps are completed by their waker instead.
//!
//! # Interrupts
//!
//! The kernel runs with interrupts masked. One ends a thread's stay in user
//! mode ([`Trap::Irq`]) or the machine's idle wait; either way the machine
//! loop calls [`Kernel::service_irqs`] before anything else. That is the
//! only place device input enters the kernel: nothing polls a device from
//! the scheduler. Every handler is registered in one table
//! ([`Kernel::irqs`]): the tick's and the console's by the kernel itself,
//! the device drivers' through the driver model ([`Kernel::devices`]), which
//! lives as long as the kernel does. See [`crate::irq`].

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::abi::{self, Timespec};
use crate::arch::{Arch, Trap, UserFrame};
use crate::block::virtio_blk::VirtioBlkDriver;
use crate::block::{self, BlockDev, RamDisk};
use crate::cmdline::Cmdline;
use crate::dev::{DeviceModel, Env, platform};
use crate::elf;
use crate::errno::{Errno, KResult};
use crate::fs::{self, Ctx, Dev, Ino, Kind, Tmpfs};
use crate::hal::{Hal, IrqSpec};
use crate::irq::{self, Dispatch, IrqReturn, Raised};
use crate::mm::aspace::{SIGTRAMP, STACK_SIZE, STACK_TOP, Segv};
use crate::mm::{AddressSpace, Blob, FrameAlloc, Mm, PAGE, Prot, VmaKind, page_down, page_up};
use crate::pipe::Pipe;
use crate::slab::Slab;
use crate::sock::Sockets;
use crate::task::{
    Block, DefaultAction, FdTable, FileKind, OpenFile, Pid, ProcState, Process, SigAction, SigInfo, State, Thread, UNBLOCKABLE, default_action, sigbit,
    status_exited, status_signaled,
};
use crate::tty::Tty;
use crate::virtio::MmioDriver;

/// How a syscall ends when it does not simply return a value.
#[derive(Debug, PartialEq, Eq)]
pub enum SysErr {
    /// fail with this error
    Errno(Errno),
    /// park the thread; the deadline is in monotonic nanoseconds
    Block(Block, Option<u64>),
    /// the calling thread is gone, or its frame was replaced (`execve`,
    /// `rt_sigreturn`, `exit`): do not write a return value
    Gone,
}

impl From<Errno> for SysErr {
    fn from(e: Errno) -> Self {
        SysErr::Errno(e)
    }
}

/// Result of a syscall handler.
pub type SysResult = Result<u64, SysErr>;

/// What the machine loop should do next.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    /// enter user mode for this thread
    Run(Pid),
    /// nothing is runnable: wait for an interrupt, then ask again
    Idle,
    /// power off with this exit status
    Shutdown(i32),
}

/// Time slice of a thread, in nanoseconds.
const SLICE_NS: u64 = 10_000_000;

/// `mov eax, 15; syscall`: the x86_64 signal-return trampoline.
static TRAMP_X86: [u8; 7] = [0xb8, 0x0f, 0x00, 0x00, 0x00, 0x0f, 0x05];
/// `mov x8, #139; svc #0`: the aarch64 signal-return trampoline.
static TRAMP_A64: [u8; 8] = [0x68, 0x11, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4];

/// The kernel.
pub struct Kernel<H: Hal> {
    /// the machine
    pub hal: H,
    /// architecture of the user ABI
    pub arch: Arch,
    /// physical frames
    pub frames: FrameAlloc,
    /// the kernel's own top-level page table (template for x86_64 roots)
    pub kernel_root: u64,
    /// address spaces, shared by threads and `vfork` children
    pub spaces: Slab<AddressSpace>,
    /// the root filesystem
    pub fs: Tmpfs,
    /// open file descriptions
    pub ofds: Slab<OpenFile>,
    /// file descriptor tables
    pub fdtables: Slab<FdTable>,
    /// pipes
    pub pipes: Slab<Pipe>,
    /// sockets (loopback only)
    pub socks: Sockets,
    /// processes by pid
    pub procs: BTreeMap<Pid, Process>,
    /// threads by tid
    pub threads: BTreeMap<Pid, Thread<H::Frame>>,
    /// runnable threads
    pub runq: VecDeque<Pid>,
    /// futex wait queues by (address space, address)
    pub futexes: BTreeMap<(usize, u64), VecDeque<Pid>>,
    /// Threads blocked opening a FIFO: the pipe, whether for reading, and
    /// the peer's open count when the wait began.
    pub(crate) fifo_wait: BTreeMap<Pid, (usize, bool, u64)>,
    /// the console terminal
    pub tty: Tty,
    /// the one registry of interrupt handlers: lines, names and counts
    pub irqs: irq::Table<Kernel<H>>,
    /// the driver model: device records, drivers and their bindings
    pub devices: DeviceModel<H, block::Registry<H>>,
    /// the block devices drivers (and the kernel) registered
    pub blocks: block::Registry<H>,
    /// the console UART's line at the interrupt controller, if it has one
    pub(crate) console_line: Option<u32>,
    /// completions of block requests whose waiter has not run yet, by token
    pub(crate) blk_done: BTreeMap<u64, block::Completion>,
    /// block requests whose waiter is gone, by token: the device, and when
    /// the kernel gives up on it
    pub(crate) blk_orphans: BTreeMap<u64, (block::BlockId, u64)>,
    /// the next block request token
    pub(crate) blk_next: u64,
    /// the system call being run waited for a block request in this pass
    pub(crate) blk_pass: bool,
    /// bytes the console interrupt took from the UART, not yet through the
    /// terminal's line discipline
    pub console_rx: irq::Ring,
    /// Bumped by every event that could unblock a waiting syscall.
    pub generation: u64,
    /// set when the machine should power off
    pub shutdown: Option<i32>,
    /// log every syscall
    pub trace: bool,
    /// host name (`uname`, `sethostname`)
    pub hostname: Vec<u8>,
    pub(crate) next_pid: Pid,
    /// the running thread asked to go to the back of the run queue
    pub(crate) yield_now: bool,
    /// when the current time slice began, and whose it is
    pub(crate) slice_start: u64,
    pub(crate) slice_owner: Option<Pid>,
    pub(crate) unknown_logged: BTreeSet<u64>,
    pub(crate) rng: u64,
    /// advisory `flock` state by inode: holders (open file ids), exclusive
    pub(crate) flocks: BTreeMap<Ino, (Vec<usize>, bool)>,
    /// what `mount` added to the mount table, oldest first
    pub(crate) mounts: Vec<Mount>,
    /// what `clock_settime` moved the wall clock by, in nanoseconds
    pub(crate) wall_offset: i64,
}

/// A filesystem that `mount` put on a directory.
pub(crate) struct Mount {
    /// the directory it is mounted on
    pub dir: Ino,
    /// its type (`tmpfs`)
    pub fstype: Vec<u8>,
    /// the source the caller named, which `/proc/mounts` repeats
    pub source: Vec<u8>,
}

impl<H: Hal> Kernel<H> {
    /// A kernel with an empty filesystem and no processes. The scheduler
    /// tick and the console UART request their interrupts here, like any
    /// driver would: resolved through the machine's irq domain, configured,
    /// registered. The tick's line is enabled at once; the console's when
    /// the kernel boots ([`Kernel::boot`]).
    pub fn new(mut hal: H, frames: FrameAlloc, kernel_root: u64) -> Self {
        let rng = hal.entropy() | 1;
        let mut k = Kernel {
            hal,
            arch: <H::Frame as UserFrame>::ARCH,
            frames,
            kernel_root,
            spaces: Slab::new(),
            fs: Tmpfs::new(),
            ofds: Slab::new(),
            fdtables: Slab::new(),
            pipes: Slab::new(),
            socks: Sockets::default(),
            procs: BTreeMap::new(),
            threads: BTreeMap::new(),
            runq: VecDeque::new(),
            futexes: BTreeMap::new(),
            fifo_wait: BTreeMap::new(),
            tty: Tty::default(),
            irqs: irq::Table::default(),
            devices: DeviceModel::new(),
            blocks: block::Registry::new(),
            console_line: None,
            blk_done: BTreeMap::new(),
            blk_orphans: BTreeMap::new(),
            blk_next: 0,
            blk_pass: false,
            console_rx: irq::Ring::default(),
            generation: 0,
            shutdown: None,
            trace: false,
            hostname: b"mos".to_vec(),
            next_pid: 1,
            yield_now: false,
            slice_start: 0,
            slice_owner: None,
            unknown_logged: BTreeSet::new(),
            rng,
            flocks: BTreeMap::new(),
            mounts: Vec::new(),
            wall_offset: 0,
        };
        // the tick itself has no work: deadlines are checked by `schedule`
        // and the time slice by `handle_trap`
        let timer = k.hal.timer_irq();
        if let Some(line) = k.request_irq(timer, "timer", Box::new(|_| IrqReturn::Handled)) {
            k.hal.irq_set_enabled(line, true);
        }
        if let Some(spec) = k.hal.console_irq() {
            k.console_line = k.request_irq(spec, "uart", Box::new(|k: &mut Kernel<H>| k.console_irq()));
        }
        let mut env = Env { io: &mut k.hal, frames: &mut k.frames, irqs: &mut k.irqs, subsys: &mut k.blocks };
        k.devices.register_driver(&mut env, Box::new(MmioDriver));
        k.devices.register_driver(&mut env, Box::new(VirtioBlkDriver));
        k
    }

    /// Request an interrupt for the kernel itself: translate the firmware
    /// specifier through the machine's irq domain, program the trigger
    /// mode it asks for, and register `handler` under `name`. Returns the
    /// controller line, still masked; `None` (and a log line) if the
    /// machine cannot provide it.
    fn request_irq(&mut self, spec: IrqSpec, name: &str, handler: irq::Handler<Kernel<H>>) -> Option<u32> {
        // registered first: a line somebody else has is refused before its
        // configuration is touched
        let got = self.hal.irq_resolve(&spec).and_then(|line| {
            let id = self.irqs.request(line, name, handler)?;
            self.hal.irq_configure(line).map(|()| line).inspect_err(|_| {
                self.irqs.free(id);
            })
        });
        match got {
            Ok(line) => Some(line.number),
            Err(e) => {
                self.log(&format!("irq: no interrupt for {name}: {e:?} (specifier {:x?})", spec.as_slice()));
                None
            }
        }
    }

    /// Hand the platform's device nodes to the driver model: a record for
    /// each, offered to the drivers (the virtio-mmio transport and the
    /// virtio block driver), which request their interrupts and register
    /// their devices. Call it before [`Kernel::boot`], which makes the
    /// device files.
    pub fn add_devices(&mut self, nodes: Vec<platform::Node>) {
        let mut env = Env { io: &mut self.hal, frames: &mut self.frames, irqs: &mut self.irqs, subsys: &mut self.blocks };
        platform::add_records(&mut self.devices, &mut env, nodes);
        let records = self.devices.records();
        let bound = records.iter().filter(|r| self.devices.bound_driver(r.id).is_some()).count();
        let mut lines = vec![format!("devices: {} records, {bound} bound", records.len())];
        // the devices found on buses (virtio devices on their transports)
        for r in records.iter().filter(|r| r.parent.is_some()) {
            lines.push(format!("devices: {}: {}", r.name, self.devices.bound_driver(r.id).unwrap_or("no driver")));
        }
        for line in lines {
            self.log(&line);
        }
    }

    /// Unbind every driver before the machine powers off: each quiesces
    /// its device (a virtio device is reset, so it stops using queue
    /// memory), its interrupt line is masked and its handler removed, and
    /// its DMA frames go back to the frame allocator. Reports the frames
    /// that did not come back.
    pub fn shutdown_devices(&mut self) {
        let held = self.devices.dma_frames();
        let before = self.frames.free_frames();
        let mut env = Env { io: &mut self.hal, frames: &mut self.frames, irqs: &mut self.irqs, subsys: &mut self.blocks };
        self.devices.unbind_all(&mut env);
        let returned = self.frames.free_frames().saturating_sub(before);
        // whoever waited for one of these devices finds it gone
        self.generation += 1;
        self.log(&format!("devices: all unbound, {} DMA frames not returned", held.saturating_sub(returned)));
    }

    /// Write a kernel message to the console.
    pub fn log(&mut self, msg: &str) {
        self.hal.console_write(b"[mos] ");
        self.hal.console_write(msg.as_bytes());
        self.hal.console_write(b"\r\n");
    }

    /// Wall-clock time.
    pub fn realtime_ns(&self) -> u64 {
        (self.hal.boot_epoch_ns() + self.hal.now_ns()).saturating_add_signed(self.wall_offset)
    }

    /// The next pseudo-random word (xorshift64*; not cryptographic).
    pub fn random(&mut self) -> u64 {
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        self.rng = self.rng.wrapping_add(self.hal.now_ns());
        self.rng.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Unpack the initramfs, create the system nodes and start init.
    pub fn boot(&mut self, initrd: &'static [u8], cmdline: &Cmdline) -> KResult<()> {
        self.fs.now = Timespec::from_ns(self.realtime_ns());
        let n = self.fs.unpack_cpio(initrd)?;
        self.fs.populate_system()?;
        let machine = match self.arch {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
        };
        self.fs.write_file(b"/proc/version", format!("Linux version 6.6.0-mos (minimal_os {}) {machine}\n", env!("CARGO_PKG_VERSION")).as_bytes())?;
        self.fs.write_file(b"/proc/filesystems", b"nodev\ttmpfs\nnodev\tproc\nnodev\tdevtmpfs\n")?;
        self.fs.write_file(b"/proc/sys/kernel/hostname", b"mos\n")?;
        self.fs.write_file(b"/proc/cpuinfo", format!("processor\t: 0\nmodel name\t: minimal_os {machine}\n\n").as_bytes())?;
        self.log(&format!("initramfs: {n} entries, {} bytes", initrd.len()));
        self.trace = cmdline.trace;
        if let Some(kib) = cmdline.ramdisk {
            self.add_ramdisk(kib);
        }
        self.make_block_nodes()?;
        if cmdline.no_console_irq {
            self.log("console: receive interrupt left disabled (mos.console_irq=off): no console input");
        } else if let Some(line) = self.console_line {
            // the line first, then the device: an interrupt the UART already
            // has pending is then seen as a fresh request by the controller
            self.hal.irq_set_enabled(line, true);
            self.hal.console_rx_irq(true);
        } else {
            self.log("console: no receive interrupt: no console input");
        }
        if let Some(name) = &cmdline.irq_off {
            match self.irqs.find(name).and_then(|id| self.irqs.line(id)) {
                Some(line) => {
                    self.hal.irq_set_enabled(line.number, false);
                    self.log(&format!("irq: {name} left masked (mos.irq_off)"));
                }
                None => self.log(&format!("irq: no line named {name} (mos.irq_off)")),
            }
        }
        let init = match &cmdline.init {
            Some(p) => p.clone(),
            None => ["/sbin/init", "/init", "/bin/init", "/bin/sh"]
                .iter()
                .find(|p| self.fs.resolve(&Ctx::kernel(), fs::ROOT, p.as_bytes(), true).is_ok())
                .map(|p| String::from(*p))
                .ok_or(Errno::ENOENT)?,
        };
        let mut argv = vec![init.clone().into_bytes()];
        argv.extend(cmdline.args.iter().map(|a| a.clone().into_bytes()));
        let mut env: Vec<Vec<u8>> = vec![b"PATH=/sbin:/usr/sbin:/bin:/usr/bin".to_vec(), b"HOME=/".to_vec(), b"TERM=vt100".to_vec()];
        for e in &cmdline.env {
            let key = e.split('=').next().unwrap_or("");
            env.retain(|v| !v.starts_with(format!("{key}=").as_bytes()));
            env.push(e.clone().into_bytes());
        }
        self.log(&format!("init: {init}"));
        self.spawn_init(init.as_bytes(), argv, env)
    }

    /// `mos.ramdisk=KIB`: a RAM disk as the next block device.
    fn add_ramdisk(&mut self, kib: u64) {
        match kib.checked_mul(1024 / block::SECTOR).and_then(|sectors| RamDisk::new(sectors, block::SECTOR as u32, 4)) {
            Some(disk) => {
                let id = self.blocks.register(BlockDev::new(Box::new(disk)));
                self.log(&format!("ramdisk: blk{}: {kib} KiB", id.0));
            }
            None => self.log(&format!("ramdisk: cannot make one of {kib} KiB")),
        }
    }

    /// A device file `/dev/blkN` for every registered block device.
    fn make_block_nodes(&mut self) -> KResult<()> {
        let dev = self.fs.mkdir_all(b"/dev")?;
        for id in self.blocks.ids().collect::<Vec<_>>() {
            let name = format!("{}{}", block::PREFIX, id.0);
            match self.fs.mknod(dev, name.as_bytes(), 0o600, Kind::Dev(Dev::Block(id.0 as u32))) {
                Ok(_) | Err(Errno::EEXIST) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Create process 1 running `path`, with the console on fds 0 to 2.
    pub fn spawn_init(&mut self, path: &[u8], argv: Vec<Vec<u8>>, env: Vec<Vec<u8>>) -> KResult<()> {
        let pid = self.next_pid;
        self.next_pid += 1;
        let console = self.new_ofd(FileKind::Dev(Dev::Console), abi::O_RDWR, b"/dev/console".to_vec());
        let mut table = FdTable::default();
        for fd in 0..3 {
            table.fds.insert(fd, (console, false));
            if fd > 0 {
                self.ofds.retain(console);
            }
        }
        let files = self.fdtables.insert(table);
        let space = {
            let mut mm = Mm { mem: &mut self.hal, frames: &mut self.frames };
            AddressSpace::new(self.arch, &mut mm, self.kernel_root)?
        };
        let space = self.spaces.insert(space);
        self.procs.insert(
            pid,
            Process {
                pid,
                ppid: 0,
                pgid: pid,
                sid: pid,
                space,
                files,
                cwd: fs::ROOT,
                umask: 0o022,
                actions: [SigAction::default(); 64],
                pending: 0,
                info: BTreeMap::new(),
                threads: vec![pid],
                state: ProcState::Alive,
                exe: Vec::new(),
                cmdline: Vec::new(),
                auxv: Vec::new(),
                uid: 0,
                gid: 0,
                vfork_done: false,
                exit_signal: 0,
            },
        );
        self.threads.insert(pid, Self::new_thread(pid, pid, H::Frame::new_user(0, 0)));
        self.exec(pid, path, argv, env)?;
        if let Some(t) = self.threads.get_mut(&pid) {
            t.state = State::Ready;
        }
        self.runq.push_back(pid);
        Ok(())
    }

    pub(crate) fn new_thread(tid: Pid, pid: Pid, frame: H::Frame) -> Thread<H::Frame> {
        Thread {
            tid,
            pid,
            frame,
            state: State::Running,
            in_syscall: false,
            retrying: false,
            deadline: None,
            seen_gen: 0,
            sigmask: 0,
            saved_mask: None,
            pending: 0,
            info: BTreeMap::new(),
            altstack: (0, 0, abi::SS_DISABLE),
            clear_tid: 0,
            name: Vec::new(),
            vfork_child: None,
            blk: None,
        }
    }

    // ---- accessors for the machine loop ----

    /// The user registers of thread `tid`.
    pub fn frame_mut(&mut self, tid: Pid) -> Option<&mut H::Frame> {
        self.threads.get_mut(&tid).map(|t| &mut t.frame)
    }

    /// The page-table root of thread `tid`'s address space.
    pub fn space_root(&self, tid: Pid) -> Option<u64> {
        let p = self.procs.get(&self.threads.get(&tid)?.pid)?;
        self.spaces.get(p.space).map(|s| s.root)
    }

    /// True (once) if mappings of `tid`'s address space changed since the
    /// last call: the TLB must be flushed before entering user mode.
    pub fn take_tlb_dirty(&mut self, tid: Pid) -> bool {
        let Some(sid) = self.space_id(tid) else { return false };
        self.spaces.get_mut(sid).is_some_and(|s| core::mem::take(&mut s.dirty))
    }

    pub(crate) fn space_id(&self, tid: Pid) -> Option<usize> {
        Some(self.procs.get(&self.threads.get(&tid)?.pid)?.space)
    }

    pub(crate) fn proc_of(&self, tid: Pid) -> KResult<&Process> {
        self.procs.get(&self.threads.get(&tid).ok_or(Errno::ESRCH)?.pid).ok_or(Errno::ESRCH)
    }

    pub(crate) fn proc_of_mut(&mut self, tid: Pid) -> KResult<&mut Process> {
        let pid = self.threads.get(&tid).ok_or(Errno::ESRCH)?.pid;
        self.procs.get_mut(&pid).ok_or(Errno::ESRCH)
    }

    // ---- user memory ----

    pub(crate) fn with_space<R>(&mut self, tid: Pid, f: impl FnOnce(&mut AddressSpace, &mut Mm) -> KResult<R>) -> KResult<R> {
        let sid = self.space_id(tid).ok_or(Errno::EFAULT)?;
        let space = self.spaces.get_mut(sid).ok_or(Errno::EFAULT)?;
        let mut mm = Mm { mem: &mut self.hal, frames: &mut self.frames };
        f(space, &mut mm)
    }

    /// Read `len` bytes of user memory.
    pub fn uread(&mut self, tid: Pid, addr: u64, len: usize) -> KResult<Vec<u8>> {
        let mut buf = Vec::new();
        buf.try_reserve_exact(len).map_err(|_| Errno::ENOMEM)?;
        buf.resize(len, 0);
        self.with_space(tid, |s, mm| s.read(mm, addr, &mut buf))?;
        Ok(buf)
    }

    /// Write to user memory.
    pub fn uwrite(&mut self, tid: Pid, addr: u64, data: &[u8]) -> KResult<()> {
        self.with_space(tid, |s, mm| s.write(mm, addr, data))
    }

    /// Read a NUL-terminated path or string from user memory.
    pub fn ustr(&mut self, tid: Pid, addr: u64) -> KResult<Vec<u8>> {
        self.with_space(tid, |s, mm| s.read_cstr(mm, addr, fs::PATH_MAX))
    }

    pub(crate) fn uread_u64(&mut self, tid: Pid, addr: u64) -> KResult<u64> {
        let b = self.uread(tid, addr, 8)?;
        Ok(u64::from_le_bytes(b.try_into().unwrap_or([0; 8])))
    }

    pub(crate) fn uread_u32(&mut self, tid: Pid, addr: u64) -> KResult<u32> {
        let b = self.uread(tid, addr, 4)?;
        Ok(u32::from_le_bytes(b.try_into().unwrap_or([0; 4])))
    }

    // ---- open files ----

    /// Create an open file description (reference count one).
    pub(crate) fn new_ofd(&mut self, kind: FileKind, flags: u32, path: Vec<u8>) -> usize {
        match &kind {
            FileKind::File(i) | FileKind::Dir(i) | FileKind::Path(i) => self.fs.open_ref(*i),
            FileKind::PipeR(p) => {
                if let Some(p) = self.pipes.get_mut(*p) {
                    p.readers += 1;
                    p.r_opens += 1;
                }
            }
            FileKind::PipeW(p) => {
                if let Some(p) = self.pipes.get_mut(*p) {
                    p.writers += 1;
                    p.w_opens += 1;
                }
            }
            _ => {}
        }
        self.ofds.insert(OpenFile { kind, flags, pos: 0, path })
    }

    /// Drop a reference to an open file description, closing it at zero.
    pub(crate) fn release_ofd(&mut self, id: usize) {
        self.generation += 1;
        let Some(f) = self.ofds.release(id) else { return };
        match f.kind {
            FileKind::File(i) | FileKind::Dir(i) | FileKind::Path(i) => {
                if let Some((holders, _)) = self.flocks.get_mut(&i) {
                    holders.retain(|&h| h != id);
                    if holders.is_empty() {
                        self.flocks.remove(&i);
                    }
                }
                self.fs.close_ref(i);
            }
            FileKind::PipeR(p) | FileKind::PipeW(p) => {
                let gone = self.pipes.get_mut(p).is_some_and(|pipe| {
                    if matches!(f.kind, FileKind::PipeR(_)) {
                        pipe.readers -= 1;
                    } else {
                        pipe.writers -= 1;
                    }
                    pipe.readers == 0 && pipe.writers == 0
                });
                if gone {
                    self.pipes.release(p);
                }
            }
            FileKind::Socket(s) => {
                self.socks.close(s);
                // the peer may be waiting for exactly this
                self.generation += 1;
            }
            _ => {}
        }
        // forget the description in every epoll set that watched it
        let epolls: Vec<usize> = self.ofds.iter().filter(|(_, o)| matches!(o.kind, FileKind::Epoll(_))).map(|(i, _)| i).collect();
        for e in epolls {
            if let Some(OpenFile { kind: FileKind::Epoll(set), .. }) = self.ofds.get_mut(e) {
                set.retain(|_, v| v.ofd != id);
            }
        }
    }

    pub(crate) fn release_fdtable(&mut self, id: usize) {
        if let Some(table) = self.fdtables.release(id) {
            for (_, (ofd, _)) in table.fds {
                self.release_ofd(ofd);
            }
        }
    }

    /// The open file id behind `fd` of thread `tid`'s process.
    pub(crate) fn ofd_of(&self, tid: Pid, fd: i32) -> KResult<usize> {
        let p = self.proc_of(tid)?;
        self.fdtables.get(p.files).and_then(|t| t.fds.get(&fd)).map(|e| e.0).ok_or(Errno::EBADF)
    }

    /// Install `ofd` as the lowest free descriptor `>= min`.
    pub(crate) fn install_fd(&mut self, tid: Pid, ofd: usize, cloexec: bool, min: i32) -> KResult<i32> {
        let files = self.proc_of(tid)?.files;
        let table = self.fdtables.get_mut(files).ok_or(Errno::EBADF)?;
        let fd = table.lowest_free(min);
        if fd >= 1024 {
            return Err(Errno::EMFILE);
        }
        table.fds.insert(fd, (ofd, cloexec));
        Ok(fd)
    }

    // ---- interrupts ----

    /// Handle the interrupts pending at the controller. The machine loop
    /// calls this when an interrupt ended a thread's stay in user mode
    /// (`taken`: the CPU did take an interrupt exception) and when its idle
    /// wait returned (`taken` false: the wait may also end for no reason).
    pub fn service_irqs(&mut self, taken: bool) {
        let mut claimed = 0;
        while claimed < irq::MAX_PER_SERVICE {
            let Some(raised) = self.hal.irq_claim() else { break };
            claimed += 1;
            let line = match raised {
                Raised::Line(line) => line,
                Raised::Spurious => {
                    self.irqs.spurious += 1;
                    continue;
                }
            };
            match irq::dispatch(self, |k| &mut k.irqs, line) {
                // the handler left work for a waiting task: blocked system
                // calls run again
                Dispatch::Ran(IrqReturn::Wake) => self.generation += 1,
                Dispatch::Ran(_) => {}
                Dispatch::Stuck => {
                    // a level-triggered line that keeps being raised while
                    // its handler finds nothing to do would be raised for
                    // ever: nobody is quieting the device
                    self.hal.irq_set_enabled(line, false);
                    self.log(&format!("irq {line}: raised {} times and never claimed by its handler, line masked", irq::STUCK_LIMIT));
                }
                Dispatch::Unowned => {
                    // Nobody can quiet the device behind an unknown line, so
                    // the line itself is masked: a level-triggered one would
                    // otherwise be raised again forever.
                    self.hal.irq_set_enabled(line, false);
                    if self.irqs.first_unknown(line) {
                        self.log(&format!("irq {line}: no handler, line masked"));
                    }
                }
            }
            // after the handler: by now the device has withdrawn its request
            self.hal.irq_end(line);
        }
        // an interrupt was taken and the controller had nothing to show
        if claimed == 0 && taken {
            self.irqs.spurious += 1;
        }
    }

    /// The console UART has received bytes: move them all into the ring
    /// (emptying the UART is what withdraws its interrupt, so this never
    /// stops early) and run the line discipline. The ring is passed on to
    /// the terminal whenever it fills, so bytes are dropped (and counted)
    /// only when the terminal is full as well.
    fn console_irq(&mut self) -> IrqReturn {
        let mut any = false;
        while let Some(b) = self.hal.console_read() {
            any = true;
            if self.console_rx.is_full() {
                self.feed_tty();
            }
            self.console_rx.push(b);
        }
        self.feed_tty();
        if any { IrqReturn::Handled } else { IrqReturn::None }
    }

    /// Pass received bytes from the ring through the terminal's line
    /// discipline, as far as the terminal has room: echo, signals for the
    /// foreground group, and the wake-up of whoever waits for input.
    pub(crate) fn feed_tty(&mut self) {
        while self.tty.can_accept() {
            let Some(b) = self.console_rx.pop() else { break };
            let r = self.tty.input(b);
            if !r.echo.is_empty() {
                self.hal.console_write(&r.echo);
            }
            if let Some(sig) = r.signal {
                let pgrp = self.tty.pgrp;
                let pids: Vec<Pid> = self.procs.values().filter(|p| p.pgid == pgrp).map(|p| p.pid).collect();
                for pid in pids {
                    self.send_signal(pid, sig, SigInfo::default());
                }
            }
            // blocked readers and polls of the console run again
            self.generation += 1;
        }
    }

    // ---- scheduling ----

    fn make_ready(&mut self, tid: Pid, front: bool) {
        if let Some(t) = self.threads.get_mut(&tid)
            && t.state != State::Ready
        {
            t.state = State::Ready;
            if front {
                self.runq.push_front(tid);
            } else {
                self.runq.push_back(tid);
            }
        }
    }

    /// Finish the syscall thread `tid` is in with return value `ret`.
    pub(crate) fn complete(&mut self, tid: Pid, ret: u64) {
        self.fifo_wait.remove(&tid);
        if let Some(t) = self.threads.get_mut(&tid) {
            t.frame.set_ret(ret);
            t.in_syscall = false;
            t.retrying = false;
            t.deadline = None;
        }
        self.make_ready(tid, false);
    }

    fn remove_futex_waiter(&mut self, tid: Pid, key: (usize, u64)) {
        if let Some(q) = self.futexes.get_mut(&key) {
            q.retain(|&t| t != tid);
            if q.is_empty() {
                self.futexes.remove(&key);
            }
        }
    }

    /// Wake blocked threads whose deadline passed, that have a signal to
    /// handle, or whose syscall should be tried again.
    fn wake_blocked(&mut self) {
        let now = self.hal.now_ns();
        let blocked: Vec<(Pid, Block)> = self
            .threads
            .values()
            .filter_map(|t| match t.state {
                State::Blocked(b) => Some((t.tid, b)),
                _ => None,
            })
            .collect();
        for (tid, block) in blocked {
            let Some(t) = self.threads.get(&tid) else { continue };
            let expired = t.deadline.is_some_and(|d| now >= d);
            let (seen, in_block_io) = (t.seen_gen, t.blk.is_some());
            // a wait for a block device ends with the request, as on Linux;
            // only SIGKILL cuts it short (whatever else is pending with it)
            let signal = if in_block_io { self.kill_pending(tid) } else { self.peek_signal(tid) };
            match block {
                Block::Sleep if expired => self.complete(tid, 0),
                Block::Futex(s, a) if expired => {
                    self.remove_futex_waiter(tid, (s, a));
                    self.complete(tid, Errno::ETIMEDOUT.as_ret());
                }
                Block::Futex(s, a) if signal.is_some() => {
                    self.remove_futex_waiter(tid, (s, a));
                    self.interrupt(tid, signal.unwrap_or(0));
                }
                _ if signal.is_some() => self.interrupt(tid, signal.unwrap_or(0)),
                Block::Retry if expired || seen != self.generation => self.make_ready(tid, false),
                _ => {}
            }
        }
    }

    /// End a blocked syscall because signal `sig` is about to be handled:
    /// `EINTR`, or a transparent restart when the handler asked for one.
    fn interrupt(&mut self, tid: Pid, sig: i32) {
        self.blk_orphan(tid);
        let restart =
            self.proc_of(tid).ok().and_then(|p| p.actions.get(sig as usize - 1)).is_some_and(|a| a.handler > abi::SIG_IGN && a.flags & abi::SA_RESTART != 0);
        let Some(t) = self.threads.get_mut(&tid) else { return };
        let nr = t.frame.syscall_nr();
        // a call that swapped the signal mask or sleeps on a timeout is never restarted
        let restartable = t.saved_mask.is_none() && t.deadline.is_none() && crate::syscall::restartable(self.arch, nr);
        if restart && restartable {
            let pc = t.frame.pc();
            t.frame.set_pc(pc - H::Frame::SYSCALL_INSN_LEN);
            t.in_syscall = false;
            t.retrying = false;
            self.make_ready(tid, false);
        } else {
            self.complete(tid, Errno::EINTR.as_ret());
        }
    }

    /// Decide what runs next. After `Idle`, wait for an interrupt, hand it
    /// to [`Kernel::service_irqs`] and call again.
    pub fn schedule(&mut self) -> Next {
        loop {
            if let Some(code) = self.shutdown {
                return Next::Shutdown(code);
            }
            self.wake_blocked();
            let Some(tid) = self.runq.pop_front() else { return Next::Idle };
            let Some(t) = self.threads.get_mut(&tid) else { continue };
            if t.state != State::Ready {
                continue;
            }
            t.state = State::Running;
            if t.in_syscall {
                self.do_syscall(tid);
                // completed (now Ready at the back of the queue), blocked again, or gone
                if self.threads.get(&tid).is_some_and(|t| t.state == State::Running) {
                    self.make_ready(tid, true);
                }
                continue;
            }
            if !self.deliver_signals(tid) {
                continue;
            }
            // A slice belongs to a thread, not to one stay in user mode: a
            // thread resumed after an interrupt goes on with the slice it
            // has, or no tick would ever find a slice used up.
            if self.slice_owner != Some(tid) {
                self.slice_owner = Some(tid);
                self.slice_start = self.hal.now_ns();
            }
            return Next::Run(tid);
        }
    }

    /// Handle the trap that ended thread `tid`'s stay in user mode (its
    /// frame says which).
    pub fn handle_trap(&mut self, tid: Pid) {
        let Some(t) = self.threads.get(&tid) else { return };
        let trap = t.frame.trap();
        let mut preempt = false;
        match trap {
            Trap::Syscall => {
                if let Some(t) = self.threads.get_mut(&tid) {
                    t.in_syscall = true;
                }
                self.do_syscall(tid);
                preempt = core::mem::take(&mut self.yield_now);
            }
            Trap::PageFault { addr, write, exec } => {
                if let Err(why) = self.with_space(tid, |s, mm| Ok(s.fault(mm, addr, write, exec))).unwrap_or(Err(Segv::NotMapped)) {
                    let code = if why == Segv::Denied { 2 } else { 1 };
                    self.send_thread_signal(tid, abi::SIGSEGV, SigInfo { code, value: addr, status: 0, forced: true });
                }
            }
            Trap::Irq => preempt = self.hal.now_ns().saturating_sub(self.slice_start) >= SLICE_NS,
            Trap::Fault { signo, addr } => self.send_thread_signal(tid, signo, SigInfo { code: 1, value: addr, status: 0, forced: true }),
        }
        let running = self.threads.get(&tid).is_some_and(|t| t.state == State::Running);
        if preempt || (!running && self.slice_owner == Some(tid)) {
            // The slice is over: used up, or its owner blocked or is gone
            // (time spent blocked is not part of a slice). Whoever runs
            // next, this thread included, starts a new one.
            self.slice_owner = None;
        }
        if running {
            self.make_ready(tid, !preempt);
        }
    }

    fn do_syscall(&mut self, tid: Pid) {
        let Some(t) = self.threads.get(&tid) else { return };
        let (nr, args) = (t.frame.syscall_nr(), t.frame.syscall_args());
        self.fs.now = Timespec::from_ns(self.realtime_ns());
        self.blk_pass = false;
        let r = self.syscall(tid, nr, args);
        if self.trace {
            let name = crate::nr::Sys::from_nr(self.arch, nr).map_or("?", |s| s.name());
            let res = match &r {
                Ok(v) => format!("{:#x}", v),
                Err(SysErr::Errno(e)) => format!("-{}", e.0),
                Err(SysErr::Block(..)) => String::from("(blocked)"),
                Err(SysErr::Gone) => String::from("(no return)"),
            };
            if !matches!(r, Err(SysErr::Block(..))) {
                self.log(&format!("{tid}: {name}({:#x}, {:#x}, {:#x}, {:#x}) = {res}", args[0], args[1], args[2], args[3]));
            }
        }
        // A block request belongs to the call that made it, for as long
        // as each pass of the call comes back to wait for it. A pass that
        // ended, or parked for something else (the descriptor was closed
        // or replaced under the call, its buffer unmapped), leaves the
        // request to nobody: the thread's next call must not mistake it
        // for its own.
        if !(self.blk_pass && matches!(r, Err(SysErr::Block(..)))) {
            self.blk_orphan(tid);
        }
        match r {
            Ok(v) => self.finish(tid, v),
            Err(SysErr::Errno(e)) => self.finish(tid, e.as_ret()),
            Err(SysErr::Block(block, deadline)) => {
                let generation = self.generation;
                if let Some(t) = self.threads.get_mut(&tid) {
                    t.state = State::Blocked(block);
                    t.retrying = true;
                    t.deadline = deadline;
                    t.seen_gen = generation;
                }
            }
            Err(SysErr::Gone) => {
                if let Some(t) = self.threads.get_mut(&tid) {
                    t.in_syscall = false;
                    t.retrying = false;
                    t.deadline = None;
                }
            }
        }
    }

    fn finish(&mut self, tid: Pid, ret: u64) {
        self.fifo_wait.remove(&tid);
        if let Some(t) = self.threads.get_mut(&tid) {
            t.frame.set_ret(ret);
            t.in_syscall = false;
            t.retrying = false;
            t.deadline = None;
        }
    }

    // ---- signals ----

    /// Make `sig` pending for process `pid`.
    pub fn send_signal(&mut self, pid: Pid, sig: i32, info: SigInfo) {
        if let Some(p) = self.procs.get_mut(&pid)
            && p.state == ProcState::Alive
            && sigbit(sig) != 0
        {
            p.pending |= sigbit(sig);
            p.info.insert(sig, info);
            self.generation += 1;
        }
    }

    /// Make `sig` pending for thread `tid`.
    pub fn send_thread_signal(&mut self, tid: Pid, sig: i32, info: SigInfo) {
        if let Some(t) = self.threads.get_mut(&tid)
            && sigbit(sig) != 0
        {
            t.pending |= sigbit(sig);
            t.info.insert(sig, info);
            self.generation += 1;
        }
    }

    /// The signal thread `tid` would handle next, discarding ignored ones.
    pub(crate) fn peek_signal(&mut self, tid: Pid) -> Option<i32> {
        loop {
            let t = self.threads.get(&tid)?;
            let p = self.procs.get(&t.pid)?;
            let forced = t.info.iter().find(|(s, i)| i.forced && t.pending & sigbit(**s) != 0).map(|(s, _)| *s);
            let avail = (t.pending | p.pending) & !(t.sigmask & !UNBLOCKABLE);
            let sig = match forced {
                Some(s) => s,
                None if avail != 0 => avail.trailing_zeros() as i32 + 1,
                None => return None,
            };
            let act = p.actions[sig as usize - 1];
            // Linux never delivers a signal init has no handler for
            let dfl_ignored = act.handler == abi::SIG_DFL && (default_action(sig) == DefaultAction::Ignore || p.pid == 1);
            let unstoppable = sig == abi::SIGKILL && p.pid != 1;
            if forced.is_none() && !unstoppable && (act.handler == abi::SIG_IGN || dfl_ignored) {
                self.clear_signal(tid, sig);
                continue;
            }
            return Some(sig);
        }
    }

    /// `SIGKILL` if it is pending for thread `tid` and will be acted on
    /// (init has no handler for it and is never sent it).
    fn kill_pending(&self, tid: Pid) -> Option<i32> {
        let t = self.threads.get(&tid)?;
        let p = self.procs.get(&t.pid)?;
        ((t.pending | p.pending) & sigbit(abi::SIGKILL) != 0 && p.pid != 1).then_some(abi::SIGKILL)
    }

    fn clear_signal(&mut self, tid: Pid, sig: i32) -> SigInfo {
        let mut info = SigInfo::default();
        let Some(t) = self.threads.get_mut(&tid) else { return info };
        let pid = t.pid;
        if t.pending & sigbit(sig) != 0 {
            t.pending &= !sigbit(sig);
            info = t.info.remove(&sig).unwrap_or_default();
        } else if let Some(p) = self.procs.get_mut(&pid) {
            p.pending &= !sigbit(sig);
            info = p.info.remove(&sig).unwrap_or_default();
        }
        info
    }

    /// Set up handlers for (or die from) the pending signals of `tid`.
    /// Returns false if the thread no longer exists.
    fn deliver_signals(&mut self, tid: Pid) -> bool {
        while let Some(sig) = self.peek_signal(tid) {
            let info = self.clear_signal(tid, sig);
            let Ok(p) = self.proc_of_mut(tid) else { return false };
            let pid = p.pid;
            let act = p.actions[sig as usize - 1];
            let blocked = self.threads.get(&tid).is_some_and(|t| t.sigmask & sigbit(sig) & !UNBLOCKABLE != 0);
            if act.handler <= abi::SIG_IGN || (info.forced && blocked) || sig == abi::SIGKILL {
                self.exit_process(pid, status_signaled(sig));
                return false;
            }
            if act.flags & abi::SA_RESETHAND != 0
                && let Ok(p) = self.proc_of_mut(tid)
            {
                p.actions[sig as usize - 1] = SigAction::default();
            }
            if self.push_signal_frame(tid, sig, info, act).is_err() {
                // no usable stack for the handler: as Linux, die of SIGSEGV
                self.exit_process(pid, status_signaled(abi::SIGSEGV));
                return false;
            }
        }
        if let Some(t) = self.threads.get_mut(&tid) {
            if let Some(m) = t.saved_mask.take() {
                t.sigmask = m;
            }
            true
        } else {
            false
        }
    }

    fn push_signal_frame(&mut self, tid: Pid, sig: i32, info: SigInfo, act: SigAction) -> KResult<()> {
        let t = self.threads.get_mut(&tid).ok_or(Errno::ESRCH)?;
        let old_mask = t.saved_mask.take().unwrap_or(t.sigmask);
        let words = t.frame.to_words();
        let mut sp = t.frame.sp();
        let (alt_sp, alt_size, alt_flags) = t.altstack;
        let on_alt = sp > alt_sp && sp <= alt_sp + alt_size;
        if act.flags & abi::SA_ONSTACK != 0 && alt_flags & abi::SS_DISABLE == 0 && !on_alt {
            sp = alt_sp + alt_size;
        } else {
            sp -= H::Frame::RED_ZONE;
        }
        // siginfo_t: si_signo, si_errno, si_code, then the union
        let mut bytes = abi::Packer::default().u32(sig as u32).u32(0).u32(info.code as u32).u32(0).u64(info.value).u32(info.status as u32).pad_to(128);
        bytes = bytes.u64(old_mask).u64(words.len() as u64);
        for w in &words {
            bytes = bytes.u64(*w);
        }
        let bytes = bytes.done();
        sp = (sp - bytes.len() as u64) & !15;
        let (info_ptr, ctx_ptr) = (sp, sp + 128);
        self.uwrite(tid, sp, &bytes)?;
        let restorer = if act.flags & abi::SA_RESTORER != 0 { act.restorer } else { SIGTRAMP };
        if H::Frame::RET_ADDR_ON_STACK {
            sp -= 8;
            self.uwrite(tid, sp, &restorer.to_le_bytes())?;
        }
        let t = self.threads.get_mut(&tid).ok_or(Errno::ESRCH)?;
        t.frame.set_link(restorer);
        t.frame.set_sp(sp);
        t.frame.set_pc(act.handler);
        t.frame.set_args(sig as u64, info_ptr, ctx_ptr);
        t.sigmask = old_mask | act.mask;
        if act.flags & abi::SA_NODEFER == 0 {
            t.sigmask |= sigbit(sig);
        }
        t.sigmask &= !UNBLOCKABLE;
        Ok(())
    }

    /// `rt_sigreturn`: restore the registers and mask a handler was entered
    /// with.
    pub(crate) fn sigreturn(&mut self, tid: Pid) -> SysResult {
        let sp = self.threads.get(&tid).ok_or(Errno::ESRCH)?.frame.sp();
        let pid = self.proc_of(tid)?.pid;
        let restored = (|| -> KResult<()> {
            let head = self.uread(tid, sp + 128, 16)?;
            let mask = u64::from_le_bytes(head[..8].try_into().unwrap_or([0; 8]));
            let n = u64::from_le_bytes(head[8..].try_into().unwrap_or([0; 8]));
            if n > 512 {
                return Err(Errno::EFAULT);
            }
            let raw = self.uread(tid, sp + 144, n as usize * 8)?;
            let words: Vec<u64> = raw.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap_or([0; 8]))).collect();
            let t = self.threads.get_mut(&tid).ok_or(Errno::ESRCH)?;
            if !t.frame.restore_words(&words) {
                return Err(Errno::EFAULT);
            }
            t.sigmask = mask & !UNBLOCKABLE;
            Ok(())
        })();
        if restored.is_err() {
            self.exit_process(pid, status_signaled(abi::SIGSEGV));
        }
        Err(SysErr::Gone)
    }

    // ---- futexes ----

    /// Wake up to `n` waiters of the futex at `addr`; returns how many.
    pub(crate) fn futex_wake(&mut self, space: usize, addr: u64, n: u64) -> u64 {
        let mut woken = 0;
        while woken < n {
            let Some(q) = self.futexes.get_mut(&(space, addr)) else { break };
            let Some(tid) = q.pop_front() else {
                self.futexes.remove(&(space, addr));
                break;
            };
            if q.is_empty() {
                self.futexes.remove(&(space, addr));
            }
            if self.threads.get(&tid).is_some_and(|t| t.state == State::Blocked(Block::Futex(space, addr))) {
                self.complete(tid, 0);
                woken += 1;
            }
        }
        woken
    }

    // ---- process lifecycle ----

    fn remove_thread(&mut self, tid: Pid) {
        self.blk_orphan(tid);
        let Some(t) = self.threads.remove(&tid) else { return };
        self.runq.retain(|&x| x != tid);
        self.fifo_wait.remove(&tid);
        if let State::Blocked(Block::Futex(s, a)) = t.state {
            self.remove_futex_waiter(tid, (s, a));
        }
    }

    /// Terminate thread `tid`; the process exits with `code` when it was the
    /// last thread.
    pub(crate) fn exit_thread(&mut self, tid: Pid, code: i32) {
        let Some(t) = self.threads.get(&tid) else { return };
        let (pid, clear_tid) = (t.pid, t.clear_tid);
        let last = self.procs.get(&pid).is_none_or(|p| p.threads.len() <= 1);
        if clear_tid != 0 && !last {
            // CLONE_CHILD_CLEARTID: this is how a joiner learns the thread is gone
            if self.uwrite(tid, clear_tid, &0u32.to_le_bytes()).is_ok()
                && let Some(space) = self.space_id(tid)
            {
                self.futex_wake(space, clear_tid, 1);
            }
        }
        self.remove_thread(tid);
        self.generation += 1;
        if let Some(p) = self.procs.get_mut(&pid) {
            p.threads.retain(|&x| x != tid);
            if p.threads.is_empty() {
                self.finalize(pid, status_exited(code));
            }
        }
    }

    /// Terminate every thread of `pid`; it becomes a zombie with `status`.
    pub(crate) fn exit_process(&mut self, pid: Pid, status: i32) {
        let Some(p) = self.procs.get_mut(&pid) else { return };
        if p.state != ProcState::Alive {
            return;
        }
        for tid in core::mem::take(&mut p.threads) {
            self.remove_thread(tid);
        }
        self.finalize(pid, status);
    }

    fn finalize(&mut self, pid: Pid, status: i32) {
        let Some(p) = self.procs.get_mut(&pid) else { return };
        p.state = ProcState::Zombie(status);
        p.vfork_done = true;
        let (files, space, ppid, exit_signal) = (p.files, p.space, p.ppid, p.exit_signal);
        self.release_fdtable(files);
        if let Some(space) = self.spaces.release(space) {
            let mut mm = Mm { mem: &mut self.hal, frames: &mut self.frames };
            space.destroy(&mut mm);
        }
        self.generation += 1;
        // orphans go to init; zombies among them are reaped on the spot
        let children: Vec<Pid> = self.procs.values().filter(|c| c.ppid == pid).map(|c| c.pid).collect();
        for c in children {
            let Some(cp) = self.procs.get_mut(&c) else { continue };
            cp.ppid = 1;
            if pid != 1 && matches!(cp.state, ProcState::Zombie(_)) {
                self.send_signal(1, abi::SIGCHLD, SigInfo { code: 1, value: c as u64, status: 0, forced: false });
            }
        }
        if pid == 1 {
            let code = if status & 0x7f == 0 { (status >> 8) & 0xff } else { 128 + (status & 0x7f) };
            if status & 0x7f == 0 {
                self.log(&format!("init exited: code={code}"));
            } else {
                self.log(&format!("init killed: signal={}", status & 0x7f));
            }
            self.shutdown = Some(code);
            return;
        }
        let parent_wants = self.procs.get(&ppid).filter(|pp| pp.state == ProcState::Alive).map(|pp| {
            let a = pp.actions[abi::SIGCHLD as usize - 1];
            !(a.handler == abi::SIG_IGN || a.flags & abi::SA_NOCLDWAIT != 0)
        });
        match parent_wants {
            Some(true) => {
                if exit_signal != 0 {
                    self.send_signal(ppid, exit_signal, SigInfo { code: 1, value: pid as u64, status, forced: false });
                }
            }
            // nobody will wait for it
            _ => {
                self.procs.remove(&pid);
            }
        }
    }

    // ---- program loading ----

    /// What `/proc/self/fd/N` says about open file `ofd`: the current
    /// canonical path of a file or directory (marked once it is unlinked),
    /// the name it was opened by for everything else.
    pub(crate) fn ofd_path(&self, ofd: usize) -> Option<Vec<u8>> {
        let o = self.ofds.get(ofd)?;
        match o.kind {
            FileKind::File(i) | FileKind::Dir(i) | FileKind::Path(i) => Some(self.fs.path_of(i).unwrap_or_else(|| [&o.path[..], b" (deleted)"].concat())),
            _ => Some(o.path.clone()),
        }
    }

    pub(crate) fn ctx_resolve(&self, tid: Pid, dir: Ino, path: &[u8], follow: bool) -> KResult<Ino> {
        let p = self.proc_of(tid)?;
        let files = p.files;
        let fd_path = |fd: u32| {
            let ofd = self.fdtables.get(files)?.fds.get(&(fd as i32))?.0;
            self.ofd_path(ofd)
        };
        let ctx = Ctx { cwd: p.cwd, exe: &p.exe, fd_path: &fd_path };
        self.fs.resolve(&ctx, dir, path, follow)
    }

    /// Find the executable for `path`: the file's bytes, its absolute path,
    /// and (for a `#!` script) the interpreter arguments to put in front.
    fn load_executable(&self, tid: Pid, path: &[u8]) -> KResult<(Blob, Vec<u8>, Vec<Vec<u8>>)> {
        let mut path = path.to_vec();
        let mut prefix: Vec<Vec<u8>> = Vec::new();
        for _ in 0..4 {
            let cwd = self.proc_of(tid)?.cwd;
            let ino = self.ctx_resolve(tid, cwd, &path, true)?;
            let inode = self.fs.get(ino)?;
            let Kind::File(blob) = &inode.kind else {
                // also for a directory, as on Linux
                return Err(Errno::EACCES);
            };
            if inode.mode & 0o111 == 0 {
                return Err(Errno::EACCES);
            }
            let data = blob.as_slice();
            if let Some(line) = data.strip_prefix(b"#!") {
                let line = &line[..line.iter().position(|&b| b == b'\n').unwrap_or(line.len()).min(255)];
                let mut words = line.split(|&b| b == b' ' || b == b'\t').filter(|w| !w.is_empty());
                let interp = words.next().ok_or(Errno::ENOEXEC)?.to_vec();
                let mut pre = vec![interp.clone()];
                if let Some(arg) = words.next() {
                    pre.push(arg.to_vec());
                }
                pre.push(path.clone());
                pre.extend(prefix.drain(..).skip(1));
                prefix = pre;
                path = interp;
                continue;
            }
            let abs = if path.first() == Some(&b'/') {
                path.clone()
            } else {
                let mut a = self.fs.dir_path(cwd).unwrap_or_else(|_| b"/".to_vec());
                if a.last() != Some(&b'/') {
                    a.push(b'/');
                }
                a.extend_from_slice(&path);
                a
            };
            return Ok((blob.clone(), abs, prefix));
        }
        Err(Errno::ELOOP)
    }

    /// Replace the program of thread `tid`'s process (`execve`). On error
    /// the process is unchanged.
    pub fn exec(&mut self, tid: Pid, path: &[u8], mut argv: Vec<Vec<u8>>, env: Vec<Vec<u8>>) -> KResult<()> {
        let (blob, abs, prefix) = self.load_executable(tid, path)?;
        // What /proc/self/exe will name: the file, as on Linux. The name the
        // program was run by may be a symlink, or /proc/self/exe itself
        // (which, recorded, would make the link point at itself).
        let file = self.ctx_resolve(tid, fs::ROOT, &abs, true).ok().and_then(|i| self.fs.path_of(i)).unwrap_or_else(|| abs.clone());
        if !prefix.is_empty() {
            // script: interpreter [arg] script-path original-args...
            let rest: Vec<Vec<u8>> = argv.drain(..).skip(1).collect();
            argv = prefix;
            argv.extend(rest);
        }
        let image = elf::parse(blob.as_slice(), self.arch)?;
        let size: usize = argv.iter().chain(env.iter()).map(|s| s.len() + 9).sum();
        if size > 512 * 1024 {
            return Err(Errno::E2BIG);
        }
        let (hwcap, hwcap2) = self.hal.hwcap();
        let random: [u64; 2] = [self.random(), self.random()];
        let arch = self.arch;
        let kernel_root = self.kernel_root;

        let mut mm = Mm { mem: &mut self.hal, frames: &mut self.frames };
        let mut space = AddressSpace::new(arch, &mut mm, kernel_root)?;
        let built = (|| -> KResult<(u64, Vec<u8>)> {
            let mut top = 0;
            for seg in &image.segments {
                let start = page_down(seg.vaddr);
                let file_end = page_up(seg.vaddr + seg.filesz);
                let mem_end = page_up(seg.vaddr + seg.memsz);
                let prot = Prot(((seg.flags & 4) >> 2 | (seg.flags & 2) | (seg.flags & 1) << 2) as u8);
                if file_end > start {
                    let kind = VmaKind::File { blob: blob.clone(), offset: seg.offset - (seg.vaddr - start), limit: seg.offset + seg.filesz };
                    space.map(&mut mm, Some(start), file_end - start, prot, kind, "[exe]")?;
                }
                if mem_end > file_end {
                    space.map(&mut mm, Some(file_end), mem_end - file_end, prot, VmaKind::Anon, "[exe]")?;
                }
                top = top.max(mem_end);
            }
            space.brk_start = top;
            space.brk = top;
            space.map(&mut mm, Some(STACK_TOP - STACK_SIZE), STACK_SIZE, Prot::RW, VmaKind::Anon, "[stack]")?;
            let tramp: &'static [u8] = if arch == Arch::X86_64 { &TRAMP_X86 } else { &TRAMP_A64 };
            let kind = VmaKind::File { blob: Blob::Static(tramp), offset: 0, limit: tramp.len() as u64 };
            space.map(&mut mm, Some(SIGTRAMP), PAGE, Prot::RX, kind, "[sigtramp]")?;

            // strings at the top of the stack, then the argument block
            let mut sp = STACK_TOP;
            let mut push = |space: &mut AddressSpace, mm: &mut Mm, bytes: &[u8]| -> KResult<u64> {
                sp -= bytes.len() as u64 + 1;
                space.write(mm, sp, bytes)?;
                Ok(sp)
            };
            let execfn = push(&mut space, &mut mm, &abs)?;
            let argp: Vec<u64> = argv.iter().map(|a| push(&mut space, &mut mm, a)).collect::<KResult<_>>()?;
            let envp: Vec<u64> = env.iter().map(|e| push(&mut space, &mut mm, e)).collect::<KResult<_>>()?;
            let mut rnd = [0u8; 16];
            rnd[..8].copy_from_slice(&random[0].to_le_bytes());
            rnd[8..].copy_from_slice(&random[1].to_le_bytes());
            let rnd_ptr = push(&mut space, &mut mm, &rnd)?;
            let auxv = [
                (abi::AT_PHDR, image.phdr),
                (abi::AT_PHENT, image.phent),
                (abi::AT_PHNUM, image.phnum),
                (abi::AT_PAGESZ, PAGE),
                (abi::AT_ENTRY, image.entry),
                (abi::AT_UID, 0),
                (abi::AT_EUID, 0),
                (abi::AT_GID, 0),
                (abi::AT_EGID, 0),
                (abi::AT_HWCAP, hwcap),
                (abi::AT_HWCAP2, hwcap2),
                (abi::AT_CLKTCK, 100),
                (abi::AT_SECURE, 0),
                (abi::AT_RANDOM, rnd_ptr),
                (abi::AT_EXECFN, execfn),
                (abi::AT_NULL, 0),
            ];
            let mut words: Vec<u64> = vec![argp.len() as u64];
            words.extend(&argp);
            words.push(0);
            words.extend(&envp);
            words.push(0);
            for (k, v) in auxv {
                words.push(k);
                words.push(v);
            }
            let sp = (sp - words.len() as u64 * 8) & !15;
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            space.write(&mut mm, sp, &bytes)?;
            Ok((sp, bytes[bytes.len() - auxv.len() * 16..].to_vec()))
        })();
        let (sp, auxv) = match built {
            Ok(v) => v,
            Err(e) => {
                space.destroy(&mut mm);
                return Err(e);
            }
        };

        // point of no return
        let pid = self.proc_of(tid)?.pid;
        let others: Vec<Pid> = self.procs.get(&pid).map(|p| p.threads.iter().copied().filter(|&t| t != tid).collect()).unwrap_or_default();
        for t in others {
            self.remove_thread(t);
        }
        let new_space = self.spaces.insert(space);
        let p = self.procs.get_mut(&pid).ok_or(Errno::ESRCH)?;
        let old_space = core::mem::replace(&mut p.space, new_space);
        p.threads = vec![tid];
        p.exe = file;
        p.cmdline = argv;
        p.auxv = auxv;
        p.vfork_done = true;
        for a in p.actions.iter_mut() {
            // handlers do not survive; ignored signals stay ignored
            if a.handler != abi::SIG_IGN {
                *a = SigAction::default();
            }
        }
        let files = p.files;
        // the thread name comes from the name it was run by
        let name = abs.rsplit(|&b| b == b'/').next().unwrap_or(b"").iter().copied().take(15).collect();
        if let Some(old) = self.spaces.release(old_space) {
            let mut mm = Mm { mem: &mut self.hal, frames: &mut self.frames };
            old.destroy(&mut mm);
        }
        let cloexec: Vec<(i32, usize)> =
            self.fdtables.get(files).map(|t| t.fds.iter().filter(|(_, e)| e.1).map(|(&fd, e)| (fd, e.0)).collect()).unwrap_or_default();
        for (fd, ofd) in cloexec {
            if let Some(t) = self.fdtables.get_mut(files) {
                t.fds.remove(&fd);
            }
            self.release_ofd(ofd);
        }
        if let Some(t) = self.threads.get_mut(&tid) {
            t.frame = H::Frame::new_user(image.entry, sp);
            t.altstack = (0, 0, abi::SS_DISABLE);
            t.clear_tid = 0;
            t.name = name;
            t.saved_mask = None;
        }
        self.generation += 1;
        Ok(())
    }
}

impl<H: Hal> irq::Context<H> for Kernel<H> {
    fn machine(&mut self) -> &mut H {
        &mut self.hal
    }
}
