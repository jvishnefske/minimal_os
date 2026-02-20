// Console I/O module for the no_std init binary (PID 1).
//
// Provides formatted output, line reading, and an interactive prompt loop,
// all without alloc. Uses raw Linux syscalls via `crate::syscall`.

use crate::syscall;

// dup3 syscall number for aarch64 Linux (there is no dup2 on aarch64).
const SYS_DUP3: usize = 24;

/// Duplicate `oldfd` to `newfd` (like dup2). On aarch64 Linux the only
/// available primitive is `dup3(oldfd, newfd, flags)`. We pass flags = 0
/// to get dup2 semantics.
fn dup2(oldfd: i32, newfd: i32) -> isize {
    if oldfd == newfd {
        // dup3 returns EINVAL when old == new; dup2 would succeed.
        // Just return newfd directly -- the fd is already correct.
        return newfd as isize;
    }
    unsafe { syscall::syscall3(SYS_DUP3, oldfd as usize, newfd as usize, 0) }
}

// ---------------------------------------------------------------------------
// Initialisation
// ---------------------------------------------------------------------------

/// Open `/dev/console` and ensure file descriptors 0, 1, 2 point to it.
///
/// As PID 1 launched by the kernel, stdin/stdout/stderr may already be
/// connected to `/dev/console`. We attempt to open it explicitly and, if
/// successful, duplicate the fd onto 0, 1, 2. If the open fails (e.g. the
/// device node does not yet exist) we fall back to whatever the kernel
/// already set up.
pub fn init() {
    let fd = syscall::openat(
        syscall::AT_FDCWD,
        b"/dev/console\0".as_ptr(),
        syscall::O_RDWR,
        0,
    );

    if fd >= 0 {
        let fd = fd as i32;

        // Make sure stdin (0), stdout (1) and stderr (2) refer to the
        // console. If `fd` is already one of 0..=2, only duplicate the
        // remaining two.
        if fd != 0 {
            dup2(fd, 0);
        }
        if fd != 1 {
            dup2(fd, 1);
        }
        if fd != 2 {
            dup2(fd, 2);
        }

        // If the original fd was > 2 we can close it; 0/1/2 now own the
        // underlying open-file description.
        if fd > 2 {
            syscall::close(fd);
        }
    }
    // else: open failed -- rely on whatever the kernel gave us.
}

// ---------------------------------------------------------------------------
// Basic output helpers
// ---------------------------------------------------------------------------

/// Write `s` to stdout (fd 1).
pub fn print(s: &str) {
    let buf = s.as_bytes();
    let mut written: usize = 0;
    while written < buf.len() {
        let ret = syscall::write(1, &buf[written..]);
        if ret <= 0 {
            break;
        }
        written += ret as usize;
    }
}

/// Write `s` followed by a newline to stdout.
pub fn println(s: &str) {
    print(s);
    print("\n");
}

// ---------------------------------------------------------------------------
// Numeric output (no alloc)
// ---------------------------------------------------------------------------

/// Print an unsigned 64-bit integer in decimal without allocation.
pub fn print_num(mut val: u64) {
    if val == 0 {
        print("0");
        return;
    }

    // Maximum decimal digits in a u64 is 20.
    let mut tmp: [u8; 20] = [0u8; 20];
    let mut pos: usize = 20;

    while val > 0 {
        pos -= 1;
        tmp[pos] = b'0' + (val % 10) as u8;
        val /= 10;
    }

    // Safety: digits are always valid UTF-8 (ASCII subset).
    let s = unsafe { core::str::from_utf8_unchecked(&tmp[pos..]) };
    print(s);
}

/// Print a 64-bit value in hexadecimal with a "0x" prefix.
pub fn print_hex(val: u64) {
    print("0x");

    if val == 0 {
        print("0");
        return;
    }

    // 16 hex digits maximum for a u64.
    let mut tmp: [u8; 16] = [0u8; 16];
    let mut pos: usize = 16;
    let mut v = val;

    while v > 0 {
        pos -= 1;
        let nibble = (v & 0xf) as u8;
        tmp[pos] = if nibble < 10 {
            b'0' + nibble
        } else {
            b'a' + (nibble - 10)
        };
        v >>= 4;
    }

    let s = unsafe { core::str::from_utf8_unchecked(&tmp[pos..]) };
    print(s);
}

// ---------------------------------------------------------------------------
// Line reading
// ---------------------------------------------------------------------------

/// Read a line from stdin (fd 0) into `buf`, returning the number of bytes
/// stored (excluding any trailing newline which is consumed but not stored).
///
/// Reading proceeds byte-by-byte so that we stop at the first newline. The
/// returned slice `buf[..n]` contains the line content without the newline.
pub fn read_line(buf: &mut [u8]) -> usize {
    let mut pos: usize = 0;

    loop {
        if pos >= buf.len() {
            break;
        }

        let mut byte: [u8; 1] = [0u8; 1];
        let ret = syscall::read(0, &mut byte);

        if ret <= 0 {
            // EOF or error -- return what we have so far.
            break;
        }

        let ch = byte[0];

        // Handle backspace / DEL -- erase one character if possible.
        if ch == 0x08 || ch == 0x7f {
            if pos > 0 {
                pos -= 1;
                // Echo backspace-space-backspace to erase on terminal.
                print("\x08 \x08");
            }
            continue;
        }

        if ch == b'\n' || ch == b'\r' {
            print("\n");
            break;
        }

        buf[pos] = ch;
        pos += 1;

        // Echo the character back to the terminal.
        let echo: [u8; 1] = [ch; 1];
        syscall::write(1, &echo);
    }

    pos
}

// ---------------------------------------------------------------------------
// FmtBuffer -- stack-based core::fmt::Write target
// ---------------------------------------------------------------------------

/// A fixed-size stack buffer that implements [`core::fmt::Write`] so that
/// the `write!` / `writeln!` macros can be used without an allocator.
pub struct FmtBuffer {
    buf: [u8; 512],
    pos: usize,
}

impl FmtBuffer {
    /// Create a new, empty buffer.
    pub fn new() -> Self {
        FmtBuffer {
            buf: [0u8; 512],
            pos: 0,
        }
    }

    /// Flush the buffered content to stdout (fd 1).
    pub fn flush(&self) {
        if self.pos > 0 {
            syscall::write(1, &self.buf[..self.pos]);
        }
    }

    /// Return the buffered content as a `&str`.
    ///
    /// This is safe because `write_str` only ever copies valid UTF-8 bytes
    /// into the buffer.
    pub fn as_str(&self) -> &str {
        unsafe { core::str::from_utf8_unchecked(&self.buf[..self.pos]) }
    }
}

impl core::fmt::Write for FmtBuffer {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        let remaining = self.buf.len() - self.pos;
        let to_copy = if bytes.len() < remaining {
            bytes.len()
        } else {
            remaining
        };

        // Copy bytes into our buffer.
        let mut i = 0;
        while i < to_copy {
            self.buf[self.pos + i] = bytes[i];
            i += 1;
        }
        self.pos += to_copy;

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// kprint! / kprintln! macros
// ---------------------------------------------------------------------------

/// Formatted print to the console (like `print!`), using our syscall backend.
#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => {{
        use core::fmt::Write;
        let mut buf = $crate::console::FmtBuffer::new();
        let _ = write!(buf, $($arg)*);
        buf.flush();
    }};
}

/// Formatted print to the console with a trailing newline (like `println!`).
#[macro_export]
macro_rules! kprintln {
    () => { $crate::console::print("\n") };
    ($($arg:tt)*) => {{
        use core::fmt::Write;
        let mut buf = $crate::console::FmtBuffer::new();
        let _ = writeln!(buf, $($arg)*);
        buf.flush();
    }};
}

// ---------------------------------------------------------------------------
// Interactive console prompt
// ---------------------------------------------------------------------------

/// Run the interactive console loop.
///
/// Prints a prompt, reads a line of input, dispatches it to the command
/// handler (`crate::command::handle_command`), prints the response, and
/// loops forever. This function never returns under normal operation.
pub fn run_console_prompt() {
    let mut line_buf: [u8; 256] = [0u8; 256];
    let mut resp_buf: [u8; 1024] = [0u8; 1024];

    loop {
        print("minimal-os> ");

        let n = read_line(&mut line_buf);

        if n == 0 {
            // Empty line -- just re-prompt.
            continue;
        }

        // Trim leading/trailing whitespace (manual, no alloc).
        let trimmed = trim_bytes(&line_buf[..n]);

        if trimmed.is_empty() {
            continue;
        }

        let resp_len = crate::command::handle_command(trimmed, &mut resp_buf);

        if resp_len > 0 {
            // Write the response to stdout. The response is expected to be
            // valid UTF-8 / ASCII from the command handler.
            let mut written: usize = 0;
            while written < resp_len {
                let ret = syscall::write(1, &resp_buf[written..resp_len]);
                if ret <= 0 {
                    break;
                }
                written += ret as usize;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tiny helpers
// ---------------------------------------------------------------------------

/// Trim leading and trailing ASCII whitespace from a byte slice without
/// allocation.
fn trim_bytes(s: &[u8]) -> &[u8] {
    let len = s.len();

    let mut start = 0;
    while start < len && is_ascii_whitespace(s[start]) {
        start += 1;
    }

    let mut end = len;
    while end > start && is_ascii_whitespace(s[end - 1]) {
        end -= 1;
    }

    &s[start..end]
}

#[inline]
fn is_ascii_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}
