//! `blktest MODE DEV...`: proves that a block device (`/dev/blkN`) works from
//! user mode and that each request is completed by the device's interrupt.
//! Run as init by `scripts/qemu-test.sh`.
//!
//! `io DEV[:IRQNAME]...`: for each device in turn: reads sector 0, writes
//! sectors 1 to 11 with a letter each (one 4096-byte `pwrite64`, then single
//! sectors through `lseek` and `write`), flushes with `fsync` and reads them
//! back with fresh requests into another buffer; the single sectors go
//! through the file position, which `read` and `write` must advance and
//! `pread64` must leave alone. Then checks what the interface refuses:
//! transfers that are not whole blocks, and transfers at the end of the
//! device. When IRQNAME is given, the count of that row of
//! `/proc/interrupts` must have risen by at least the number of requests
//! made: the device interrupted for each. That alone does not show that the
//! requests waited for their interrupts (a device raises its line whoever
//! collects the result); the `masked` mode shows that.
//!
//! `masked DEV:IRQNAME`: the negative control, booted with
//! `mos.irq_off=IRQNAME`. A child reads one sector. [`MASKED_WAIT_MS`] later
//! it must still be blocked in that read and the interrupt count must not
//! have moved, although at least [`MASKED_MIN_TICKS`] timer interrupts, and
//! so as many passes of the scheduler, went by, and although the parent
//! caused [`MASKED_EVENTS`] wake-up events meanwhile (a byte through a pipe
//! makes the kernel run every blocked system call again, the child's read
//! included): nothing polls the device, neither on a tick nor on a retry.
//! Had anything completed the request, the child would have printed a FAIL
//! line and exited.

#![no_std]
#![no_main]

use mos_user::{AT_FDCWD, Args, irq_count, nr, println, proc_interrupts, sys, write_all};

const O_RDWR: usize = 2;
const SEEK_SET: usize = 0;
/// `ioctl`: the size of a block device in bytes, into a `u64`.
const BLKGETSIZE64: usize = 0x8008_1272;
/// `ioctl`: the logical block size of a block device, into a `u32`.
const BLKSSZGET: usize = 0x1268;
const EINVAL: isize = 22;
const ENOSPC: isize = 28;
const SIGKILL: usize = 9;
const SIGCHLD: usize = 17;
const WNOHANG: usize = 1;
/// The unit of the test pattern, and the block size of the devices under QEMU.
const SECTOR: usize = 512;
/// The most one read or write call transfers.
const MAX_IO: usize = 4096;
/// What `scripts/qemu-test.sh` puts at the start of its disk image.
const MAGIC: &[u8] = b"minimal_os block test";
/// Blocks written one by one after the single large write.
const SINGLE_BLOCKS: usize = 3;
/// Room for a device path and its terminator.
const PATH_LEN: usize = 64;
/// Room for `/proc/interrupts`.
const PROC_LEN: usize = 2048;
/// How long `masked` leaves the child in its read, in milliseconds.
const MASKED_WAIT_MS: u64 = 2_000;
/// Wake-up events the parent causes during that time, evenly spaced.
const MASKED_EVENTS: u64 = 20;
/// Timer interrupts that must pass during that time (1000 Hz tick).
const MASKED_MIN_TICKS: u64 = 1_000;
/// How long the killed child of `masked` may take to die, in milliseconds.
const KILL_WAIT_MS: u64 = 2_000;

/// Print `blktest: FAIL <reason>`; the value is `false`, for the caller to
/// return or to store as its verdict.
macro_rules! fail {
    ($($arg:tt)*) => {{
        println!("blktest: FAIL {}", format_args!($($arg)*));
        false
    }};
}

fn now_ms() -> u64 {
    let mut ts = [0u64; 2];
    sys(nr::CLOCK_GETTIME, &[1, ts.as_mut_ptr() as usize]);
    ts[0] * 1000 + ts[1] / 1_000_000
}

fn sleep_ms(ms: u64) {
    let ts = [ms / 1000, ms % 1000 * 1_000_000];
    sys(nr::CLOCK_NANOSLEEP, &[1, 0, ts.as_ptr() as usize, 0]);
}

/// A `DEV[:IRQNAME]` argument.
struct Target<'a> {
    /// the path of the block special file
    dev: &'a str,
    /// the same, NUL-terminated for `openat`
    path: [u8; PATH_LEN],
    /// the row of `/proc/interrupts` that counts the device's interrupts
    irq: Option<&'a str>,
}

impl<'a> Target<'a> {
    fn parse(arg: &'a [u8]) -> Option<Self> {
        let arg = core::str::from_utf8(arg).ok()?;
        let (dev, irq) = match arg.split_once(':') {
            Some((dev, irq)) => (dev, Some(irq)),
            None => (arg, None),
        };
        if dev.is_empty() || dev.len() >= PATH_LEN || irq == Some("") {
            return None;
        }
        let mut path = [0u8; PATH_LEN];
        path[..dev.len()].copy_from_slice(dev.as_bytes());
        Some(Target { dev, path, irq })
    }

    /// Open the device for reading and writing; the kernel's return value.
    fn open(&self) -> isize {
        sys(nr::OPENAT, &[AT_FDCWD, self.path.as_ptr() as usize, O_RDWR, 0])
    }
}

/// Print `/proc/interrupts` (the caller prints the heading) and return its
/// text.
fn interrupts(buf: &mut [u8; PROC_LEN]) -> Option<&[u8]> {
    match proc_interrupts(buf) {
        Ok(text) => {
            write_all(1, text);
            Some(text)
        }
        Err(errno) => {
            fail!("cannot open /proc/interrupts: errno {errno}");
            None
        }
    }
}

/// The count on the row `name` of `/proc/interrupts`; a missing row is a
/// failure.
fn count(text: &[u8], name: &str) -> Option<u64> {
    let found = irq_count(text, name.as_bytes());
    if found.is_none() {
        fail!("no row named {name} in /proc/interrupts");
    }
    found
}

/// The byte that fills block `k` (1 to 11) of the test pattern: `A` to `K`.
fn letter(k: usize) -> u8 {
    b'A' + (k - 1) as u8
}

/// Whether `buf`, made of blocks of `unit` bytes of which the first is block
/// `first` of the device, holds the test pattern.
fn verify(name: &str, buf: &[u8], unit: usize, first: usize) -> bool {
    for (i, block) in buf.chunks(unit).enumerate() {
        let want = letter(first + i);
        if let Some(at) = block.iter().position(|&b| b != want) {
            return fail!("{name}: block {} read back wrong: byte {at} is {:#04x}, expected {want:#04x}", first + i, block[at]);
        }
    }
    true
}

/// Compare the return value of a call that tests the error contract.
fn expect(name: &str, what: core::fmt::Arguments, got: isize, want: isize) -> bool {
    if got != want {
        return fail!("{name}: {what} returned {got}, expected {want}");
    }
    true
}

/// One of the four data transfer calls.
#[derive(Clone, Copy)]
struct Call {
    nr: usize,
    name: &'static str,
    /// takes the byte offset as its fourth argument; otherwise the call
    /// works at the file position
    positional: bool,
}

const READ: Call = Call { nr: nr::READ, name: "read", positional: false };
const WRITE: Call = Call { nr: nr::WRITE, name: "write", positional: false };
const PREAD64: Call = Call { nr: nr::PREAD64, name: "pread64", positional: true };
const PWRITE64: Call = Call { nr: nr::PWRITE64, name: "pwrite64", positional: true };

/// An open block device and the data requests made of it so far.
struct Dev<'a> {
    name: &'a str,
    fd: usize,
    /// read and write calls that transferred data: each one was a request
    /// the device had to complete before the call returned
    requests: u64,
}

impl Dev<'_> {
    /// Transfer the `len` bytes at `ptr` to or from byte offset `off` of the
    /// device, where the file position already is if `call` is not
    /// positional. One call moves at most [`MAX_IO`] bytes and may move
    /// fewer, so this loops until all of it is done.
    fn transfer(&mut self, call: Call, ptr: usize, len: usize, off: usize) -> bool {
        let mut done = 0;
        while done < len {
            let n =
                if call.positional { sys(call.nr, &[self.fd, ptr + done, len - done, off + done]) } else { sys(call.nr, &[self.fd, ptr + done, len - done]) };
            if n <= 0 || n as usize > len - done {
                return fail!("{}: {} of {} bytes at offset {} returned {n}", self.name, call.name, len - done, off + done);
            }
            self.requests += 1;
            done += n as usize;
        }
        true
    }

    /// Fill `buf` from offset `off` with `call` ([`READ`] or [`PREAD64`]).
    fn get(&mut self, call: Call, buf: &mut [u8], off: usize) -> bool {
        self.transfer(call, buf.as_mut_ptr() as usize, buf.len(), off)
    }

    /// Store `buf` at offset `off` with `call` ([`WRITE`] or [`PWRITE64`]).
    fn put(&mut self, call: Call, buf: &[u8], off: usize) -> bool {
        self.transfer(call, buf.as_ptr() as usize, buf.len(), off)
    }

    /// Move the file position to byte offset `off`.
    fn seek(&self, off: usize) -> bool {
        let r = sys(nr::LSEEK, &[self.fd, off, SEEK_SET]);
        if r != off as isize {
            return fail!("{}: lseek to offset {off} returned {r}", self.name);
        }
        true
    }

    /// Step 2 of `io`: the device's size and block size in bytes, from
    /// BLKGETSIZE64 and BLKSSZGET, or None (reported) when either call fails
    /// or the block size is not a power of two from SECTOR to MAX_IO.
    fn geometry(&self) -> Option<(usize, usize)> {
        let name = self.name;
        let (mut size, mut bs) = (0u64, 0u32);
        let r = sys(nr::IOCTL, &[self.fd, BLKGETSIZE64, &raw mut size as usize]);
        if r != 0 {
            fail!("{name}: ioctl BLKGETSIZE64 returned {r}");
            return None;
        }
        let r = sys(nr::IOCTL, &[self.fd, BLKSSZGET, &raw mut bs as usize]);
        if r != 0 {
            fail!("{name}: ioctl BLKSSZGET returned {r}");
            return None;
        }
        println!("blktest: {name}: {size} bytes, block size {bs}");
        let (size, bs) = (size as usize, bs as usize);
        if !bs.is_power_of_two() || !(SECTOR..=MAX_IO).contains(&bs) {
            fail!("{name}: the block size is not a power of two from {SECTOR} to {MAX_IO}");
            return None;
        }
        Some((size, bs))
    }

    /// Steps 2 to 6 of `io`: geometry, sector 0, the pattern out and back,
    /// and the calls that must be refused.
    fn exercise(&mut self) -> bool {
        let name = self.name;
        let Some((size, bs)) = self.geometry() else { return false };
        // With 512-byte blocks: sectors 1 to 8 in one write of 4096 bytes,
        // then sectors 9, 10 and 11 one by one. With larger blocks only the
        // single ones: blocks 1, 2 and 3.
        let together = if bs == SECTOR { MAX_IO / SECTOR } else { 0 };
        let last = together + SINGLE_BLOCKS;
        if size < 12 * SECTOR || size < (last + 1) * bs || !size.is_multiple_of(bs) {
            return fail!("{name}: the size is not a whole number of blocks, or too small for blocks 0 to {last}");
        }

        let mut out = [0u8; MAX_IO];
        let mut back = [0u8; MAX_IO];
        if !self.get(PREAD64, &mut back[..bs], 0) {
            return false;
        }
        if back.starts_with(MAGIC) {
            println!("blktest: {name}: sector 0 holds the test magic");
        } else {
            println!("blktest: {name}: sector 0 read (no test magic)");
        }

        for (i, block) in out[..together * bs].chunks_mut(bs).enumerate() {
            block.fill(letter(1 + i));
        }
        // the single blocks go out at the file position: one seek, and each
        // write must advance it by what it wrote
        let first = together + 1;
        if !self.put(PWRITE64, &out[..together * bs], bs) || !self.seek(first * bs) {
            return false;
        }
        for k in first..=last {
            out[..bs].fill(letter(k));
            if !self.put(WRITE, &out[..bs], k * bs) {
                return false;
            }
        }
        let r = sys(nr::FSYNC, &[self.fd]);
        if r != 0 {
            return fail!("{name}: fsync returned {r}");
        }

        // Back again, into the other buffer. The single blocks come from the
        // file position: one seek, and each read must advance it by what it
        // read. The large pread64 is made after the first of them, not before:
        // it ends where the single blocks begin, so only there does it show
        // that it leaves the file position alone.
        if !self.seek(first * bs) {
            return false;
        }
        for k in first..=last {
            back[..bs].fill(0);
            if !self.get(READ, &mut back[..bs], k * bs) || !verify(name, &back[..bs], bs, k) {
                return false;
            }
            if k == first {
                back.fill(0);
                if !self.get(PREAD64, &mut back[..together * bs], bs) || !verify(name, &back[..together * bs], bs, 1) {
                    return false;
                }
            }
        }

        // what must be refused; none of these is a request to the device
        let (fd, rd, wr) = (self.fd, back.as_mut_ptr() as usize, out.as_ptr() as usize);
        let mut ok = expect(name, format_args!("pread64 of 100 bytes at offset 0"), sys(nr::PREAD64, &[fd, rd, 100, 0]), -EINVAL);
        ok &= expect(name, format_args!("pread64 of {bs} bytes at offset 3"), sys(nr::PREAD64, &[fd, rd, bs, 3]), -EINVAL);
        ok &= expect(name, format_args!("pread64 of {bs} bytes at the end of the device"), sys(nr::PREAD64, &[fd, rd, bs, size]), 0);
        ok &= expect(name, format_args!("pwrite64 of {bs} bytes at the end of the device"), sys(nr::PWRITE64, &[fd, wr, bs, size]), -ENOSPC);
        if ok {
            if bs == SECTOR {
                println!("blktest: {name}: wrote, flushed and read back {last} sectors");
            } else {
                println!("blktest: {name}: wrote, flushed and read back {last} blocks of {bs} bytes");
            }
        }
        ok
    }
}

/// `io` for one device.
fn io(target: &Target) -> bool {
    let name = target.dev;
    let mut text = [0u8; PROC_LEN];
    println!("blktest: before {name}");
    let Some(table) = interrupts(&mut text) else { return false };
    let mut before = 0;
    if let Some(irq) = target.irq {
        let Some(n) = count(table, irq) else { return false };
        before = n;
    }

    let fd = target.open();
    if fd < 0 {
        return fail!("{name}: cannot open: errno {}", -fd);
    }
    let mut dev = Dev { name, fd: fd as usize, requests: 0 };
    let mut ok = dev.exercise();
    sys(nr::CLOSE, &[dev.fd]);
    let requests = dev.requests;

    println!("blktest: after {name}");
    let Some(table) = interrupts(&mut text) else { return false };
    let Some(irq) = target.irq else {
        println!("blktest: {name}: no interrupt line named ({requests} requests)");
        return ok;
    };
    let Some(after) = count(table, irq) else { return false };
    println!("blktest: {name}: irq {irq} {before} -> {after} for {requests} requests");
    if after < before + requests {
        ok = fail!("{name}: {requests} requests completed on {} {irq} interrupts: fewer interrupts than requests", after.saturating_sub(before));
    }
    ok
}

/// The `IRQNAME` and `timer` counts of `/proc/interrupts`, printed under the
/// heading `blktest: LABEL`.
fn masked_counts(label: &str, irq: &str) -> Option<(u64, u64)> {
    let mut text = [0u8; PROC_LEN];
    println!("blktest: {label}");
    let table = interrupts(&mut text)?;
    Some((count(table, irq)?, count(table, "timer")?))
}

/// `masked`: with the device's interrupt line masked, a read never ends.
fn masked(target: &Target, irq: &str) -> bool {
    let Some((irq_before, timer_before)) = masked_counts("before", irq) else { return false };
    let mut pipe = [0i32; 2];
    if sys(nr::PIPE2, &[pipe.as_mut_ptr() as usize, 0]) != 0 {
        return fail!("pipe2 failed");
    }
    println!("blktest: ready masked");
    let start = now_ms();
    let pid = sys(nr::CLONE, &[SIGCHLD, 0, 0, 0, 0]);
    if pid < 0 {
        return fail!("fork: errno {}", -pid);
    }
    if pid == 0 {
        let fd = target.open();
        if fd < 0 {
            fail!("{}: cannot open: errno {}", target.dev, -fd);
            mos_user::exit(1);
        }
        let mut sector = [0u8; SECTOR];
        let n = sys(nr::PREAD64, &[fd as usize, sector.as_mut_ptr() as usize, SECTOR, 0]);
        fail!("the read completed with the interrupt line masked (returned {n})");
        mos_user::exit(1);
    }

    // While the child waits, things happen: each byte through the pipe is
    // an event after which the kernel runs every blocked system call
    // again. A kernel that looked at the device on such a retry would
    // complete the child's read here.
    let mut ok = true;
    for _ in 0..MASKED_EVENTS {
        sleep_ms(MASKED_WAIT_MS / MASKED_EVENTS);
        let mut byte = [0x55u8];
        let wrote = sys(nr::WRITE, &[pipe[1] as usize, byte.as_ptr() as usize, 1]);
        let read = sys(nr::READ, &[pipe[0] as usize, byte.as_mut_ptr() as usize, 1]);
        if (wrote, read) != (1, 1) {
            ok = fail!("a byte through the pipe: write returned {wrote}, read {read}");
        }
    }
    let ms = now_ms() - start;
    let mut status = 0u32;
    let reaped = sys(nr::WAIT4, &[pid as usize, &raw mut status as usize, WNOHANG, 0]);
    if reaped != 0 {
        ok = fail!("the child did not stay blocked in its read: wait4 returned {reaped}, status {status:#x}");
    }
    if ms < MASKED_WAIT_MS {
        ok = fail!("the wait ended after {ms} ms, before its {MASKED_WAIT_MS} ms were over");
    }
    let after = masked_counts("after", irq);
    if let Some((irq_after, timer_after)) = after {
        if irq_after != irq_before {
            ok = fail!("the {irq} interrupt count moved with the line masked: {irq_before} -> {irq_after}");
        }
        if timer_after < timer_before + MASKED_MIN_TICKS {
            ok = fail!("fewer than {MASKED_MIN_TICKS} timer interrupts during the wait: {timer_before} -> {timer_after}");
        }
    }
    // The child is still there unless wait4 has just reaped it: a blocked
    // request gives way to SIGKILL. The wait for that is bounded, so that a
    // child that cannot be killed is a failure and not a hang.
    if reaped != pid {
        let killed = sys(nr::KILL, &[pid as usize, SIGKILL]);
        let until = now_ms() + KILL_WAIT_MS;
        let mut gone = sys(nr::WAIT4, &[pid as usize, &raw mut status as usize, WNOHANG, 0]);
        while gone == 0 && now_ms() < until {
            sleep_ms(10);
            gone = sys(nr::WAIT4, &[pid as usize, &raw mut status as usize, WNOHANG, 0]);
        }
        if killed != 0 || gone != pid || (status & 0x7f) as usize != SIGKILL {
            ok = fail!("the blocked child was not killed by signal 9 within {KILL_WAIT_MS} ms: kill returned {killed}, wait4 {gone}, status {status:#x}");
        }
    }
    let Some((irq_after, timer_after)) = after else { return false };
    if ok {
        println!(
            "blktest: masked: the read was still blocked after {ms} ms and {MASKED_EVENTS} wake-ups, {irq} irqs {irq_before} -> {irq_after}, timer irqs {timer_before} -> {timer_after}"
        );
    }
    ok
}

fn usage() -> i32 {
    println!("usage: blktest io DEV[:IRQNAME]... | blktest masked DEV:IRQNAME");
    2
}

#[unsafe(no_mangle)]
fn mos_main(args: &Args) -> i32 {
    let target = |i| args.arg(i).and_then(Target::parse);
    let ok = match args.arg(1) {
        Some(b"io") if args.argc > 2 => {
            // a malformed argument is a usage error before any device is touched
            if (2..args.argc).any(|i| target(i).is_none()) {
                return usage();
            }
            let mut ok = true;
            for t in (2..args.argc).filter_map(target) {
                ok &= io(&t);
            }
            println!("blktest: io {}", if ok { "ok" } else { "FAILED" });
            ok
        }
        Some(b"masked") if args.argc == 3 => match target(2) {
            Some(t) => match t.irq {
                Some(irq) => masked(&t, irq),
                None => return usage(),
            },
            None => return usage(),
        },
        _ => return usage(),
    };
    if ok { 0 } else { 1 }
}
