//! `irqtest MODE`: proves that console input reaches a blocked reader through
//! the UART receive interrupt. Run as init by `scripts/qemu-irq-test.sh`,
//! which feeds the serial line from the host only after each marker line.
//!
//! `wake`: blocks on the console three ways (`read`, `ppoll`, `epoll_pwait`).
//! Each wait must last at least [`MIN_BLOCK_MS`] (the host waits a second
//! before it sends, so a shorter wait means the bytes were already there) and
//! the `uart` count in `/proc/interrupts` must rise.
//!
//! `silent`: the negative control, booted with `mos.console_irq=off`. The
//! host sends a line all the same; it must not arrive, although the timer
//! keeps ticking: nothing polls the console.

#![no_std]
#![no_main]

use mos_user::{AT_FDCWD, Args, nr, println, sys, write_all};

const POLLIN: u16 = 1;
const EPOLLIN: u32 = 1;
const EPOLL_CTL_ADD: usize = 1;
/// A wait shorter than this did not block on the host's bytes.
const MIN_BLOCK_MS: u64 = 500;
/// How long the `wake` phases wait for the host, in milliseconds.
const WAKE_TIMEOUT_MS: u64 = 20_000;
/// How long `silent` waits for input that must not come, in milliseconds.
const SILENT_TIMEOUT_MS: u64 = 3_000;
/// Timer interrupts that must pass during the silent wait (1000 Hz tick).
const SILENT_MIN_TICKS: u64 = 1_000;

/// `struct pollfd`.
#[repr(C)]
struct PollFd {
    fd: i32,
    events: u16,
    revents: u16,
}

/// The interrupt counts this test looks at.
#[derive(Clone, Copy)]
struct Counts {
    timer: u64,
    uart: u64,
}

fn now_ms() -> u64 {
    let mut ts = [0u64; 2];
    sys(nr::CLOCK_GETTIME, &[1, ts.as_mut_ptr() as usize]);
    ts[0] * 1000 + ts[1] / 1_000_000
}

fn fail(reason: &str) -> bool {
    println!("irqtest: FAIL {reason}");
    false
}

/// The count and the name of a `/proc/interrupts` line (`LABEL: COUNT  NAME`).
fn parse_line(line: &[u8]) -> Option<(u64, &[u8])> {
    let colon = line.iter().position(|&b| b == b':')?;
    let rest = line[colon + 1..].trim_ascii_start();
    let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let count = rest[..digits].iter().fold(0u64, |n, &b| n * 10 + (b - b'0') as u64);
    Some((count, rest[digits..].trim_ascii()))
}

/// Print `/proc/interrupts` under the heading `irqtest: LABEL` and return
/// the timer and uart counts.
fn interrupts(label: &str) -> Option<Counts> {
    println!("irqtest: {label}");
    let fd = sys(nr::OPENAT, &[AT_FDCWD, c"/proc/interrupts".as_ptr() as usize, 0, 0]);
    if fd < 0 {
        println!("irqtest: cannot open /proc/interrupts: errno {}", -fd);
        return None;
    }
    let mut buf = [0u8; 2048];
    let mut len = 0;
    while len < buf.len() {
        let n = sys(nr::READ, &[fd as usize, buf[len..].as_mut_ptr() as usize, buf.len() - len]);
        if n <= 0 {
            break;
        }
        len += n as usize;
    }
    sys(nr::CLOSE, &[fd as usize]);
    write_all(1, &buf[..len]);
    let (mut timer, mut uart) = (None, None);
    for (count, name) in buf[..len].split(|&b| b == b'\n').filter_map(parse_line) {
        match name {
            b"timer" => timer = Some(count),
            b"uart" => uart = Some(count),
            _ => {}
        }
    }
    Some(Counts { timer: timer?, uart: uart? })
}

/// One line from the console, without its newline.
fn read_line(buf: &mut [u8]) -> &[u8] {
    let n = sys(nr::READ, &[0, buf.as_mut_ptr() as usize, buf.len()]).max(0) as usize;
    buf[..n].strip_suffix(b"\n").unwrap_or(&buf[..n])
}

/// `ppoll` on the console for input; the kernel's return value.
fn poll_console(timeout_ms: u64) -> isize {
    let mut pfd = PollFd { fd: 0, events: POLLIN, revents: 0 };
    let ts = [(timeout_ms / 1000) as i64, (timeout_ms % 1000 * 1_000_000) as i64];
    sys(nr::PPOLL, &[&raw mut pfd as usize, 1, ts.as_ptr() as usize, 0, 8])
}

/// `epoll_pwait` on the console for input; the kernel's return value.
fn epoll_console(timeout_ms: u64) -> isize {
    let ep = sys(nr::EPOLL_CREATE1, &[0]);
    if ep < 0 {
        return ep;
    }
    // struct epoll_event { u32 events; u64 data; }: packed (12 bytes) on
    // x86_64, naturally aligned (16 bytes) elsewhere; the data stays zero
    let mut event = [0u8; 16];
    event[..4].copy_from_slice(&EPOLLIN.to_le_bytes());
    let r = sys(nr::EPOLL_CTL, &[ep as usize, EPOLL_CTL_ADD, 0, event.as_ptr() as usize]);
    if r < 0 {
        return r;
    }
    let mut out = [0u8; 16];
    let n = sys(nr::EPOLL_PWAIT, &[ep as usize, out.as_mut_ptr() as usize, 1, timeout_ms as usize, 0, 8]);
    sys(nr::CLOSE, &[ep as usize]);
    n
}

/// Report what phase `what` read after blocking `ms` milliseconds.
fn report(what: &str, line: &[u8], ms: u64) -> bool {
    println!("irqtest: {what} got \"{}\" after {ms} ms", core::str::from_utf8(line).unwrap_or("?"));
    if line.is_empty() {
        return fail("an empty line");
    }
    if ms < MIN_BLOCK_MS {
        return fail("the input was there before the wait: it did not block");
    }
    true
}

fn wake() -> bool {
    let Some(before) = interrupts("before") else { return fail("no timer and uart lines in /proc/interrupts") };
    let mut buf = [0u8; 128];
    let mut ok = true;

    println!("irqtest: ready read");
    let start = now_ms();
    let line = read_line(&mut buf);
    ok &= report("read", line, now_ms() - start);

    println!("irqtest: ready poll");
    let start = now_ms();
    let ready = poll_console(WAKE_TIMEOUT_MS);
    let ms = now_ms() - start;
    if ready == 1 {
        ok &= report("poll", read_line(&mut buf), ms);
    } else {
        println!("irqtest: ppoll returned {ready} after {ms} ms");
        ok = fail("poll saw no input");
    }

    println!("irqtest: ready epoll");
    let start = now_ms();
    let ready = epoll_console(WAKE_TIMEOUT_MS);
    let ms = now_ms() - start;
    if ready == 1 {
        ok &= report("epoll", read_line(&mut buf), ms);
    } else {
        println!("irqtest: epoll_pwait returned {ready} after {ms} ms");
        ok = fail("epoll saw no input");
    }

    let Some(after) = interrupts("after") else { return fail("no timer and uart lines in /proc/interrupts") };
    println!("irqtest: uart irqs {} -> {}, timer irqs {} -> {}", before.uart, after.uart, before.timer, after.timer);
    if after.uart <= before.uart {
        ok = fail("the uart interrupt count did not rise");
    }
    if after.timer <= before.timer {
        ok = fail("the timer interrupt count did not rise");
    }
    ok
}

fn silent() -> bool {
    let Some(before) = interrupts("before") else { return fail("no timer and uart lines in /proc/interrupts") };
    println!("irqtest: ready silent");
    let start = now_ms();
    let ready = poll_console(SILENT_TIMEOUT_MS);
    let ms = now_ms() - start;
    let Some(after) = interrupts("after") else { return fail("no timer and uart lines in /proc/interrupts") };
    if ready != 0 {
        println!("irqtest: ppoll returned {ready} after {ms} ms");
        return fail("console input arrived with the receive interrupt off");
    }
    println!("irqtest: silent: no input in {ms} ms, timer irqs {} -> {}, uart irqs {} -> {}", before.timer, after.timer, before.uart, after.uart);
    let mut ok = true;
    if ms < SILENT_TIMEOUT_MS {
        ok = fail("the wait ended before its timeout");
    }
    if after.uart != before.uart {
        ok = fail("the uart interrupt count moved");
    }
    if after.timer < before.timer + SILENT_MIN_TICKS {
        ok = fail("fewer than 1000 timer interrupts during the wait");
    }
    ok
}

#[unsafe(no_mangle)]
fn mos_main(args: &Args) -> i32 {
    let ok = match args.arg(1) {
        Some(b"wake") => wake(),
        Some(b"silent") => silent(),
        _ => {
            println!("usage: irqtest wake|silent");
            return 2;
        }
    };
    if ok { 0 } else { 1 }
}
