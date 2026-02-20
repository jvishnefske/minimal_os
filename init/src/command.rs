// Command handler module for minimal-os init
//
// Processes text commands received from the console or network and writes a
// response into a caller-provided output buffer. Entirely no_std / no alloc.

use crate::syscall;
use crate::telemetry;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Copy `data` into `output`, returning the number of bytes actually copied
/// (capped at the output buffer length).
fn copy_to_buf(output: &mut [u8], data: &[u8]) -> usize {
    let len = data.len().min(output.len());
    output[..len].copy_from_slice(&data[..len]);
    len
}

/// Trim leading and trailing ASCII whitespace and newlines from a byte slice.
fn trim(input: &[u8]) -> &[u8] {
    let mut start = 0;
    while start < input.len() && is_whitespace(input[start]) {
        start += 1;
    }
    let mut end = input.len();
    while end > start && is_whitespace(input[end - 1]) {
        end -= 1;
    }
    &input[start..end]
}

#[inline]
fn is_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

/// Compare two byte slices for equality.
fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

// ---------------------------------------------------------------------------
// Command dispatcher
// ---------------------------------------------------------------------------

/// Process a command string and write the response into the output buffer.
/// Returns the number of bytes written to the output buffer.
///
/// Supported commands:
///   help      - list available commands
///   status    - show system telemetry
///   uptime    - show system uptime
///   reboot    - reboot the system
///   poweroff  - power off the system
///   version   - show version string
///   echo <..> - echo back arguments
pub fn handle_command(input: &[u8], output: &mut [u8]) -> usize {
    let trimmed = trim(input);
    if trimmed.is_empty() {
        return 0;
    }

    // Split into command word and the rest (arguments).
    let (cmd, args) = split_first_word(trimmed);

    if bytes_eq(cmd, b"help") {
        cmd_help(output)
    } else if bytes_eq(cmd, b"status") {
        cmd_status(output)
    } else if bytes_eq(cmd, b"uptime") {
        cmd_uptime(output)
    } else if bytes_eq(cmd, b"reboot") {
        cmd_reboot(output)
    } else if bytes_eq(cmd, b"poweroff") {
        cmd_poweroff(output)
    } else if bytes_eq(cmd, b"version") {
        cmd_version(output)
    } else if bytes_eq(cmd, b"echo") {
        cmd_echo(args, output)
    } else {
        cmd_unknown(cmd, output)
    }
}

/// Split `input` into (first_word, rest). Leading whitespace in `rest` is
/// stripped. If there is no second word, `rest` is an empty slice.
fn split_first_word(input: &[u8]) -> (&[u8], &[u8]) {
    let mut i = 0;
    // Find end of first word.
    while i < input.len() && !is_whitespace(input[i]) {
        i += 1;
    }
    let word = &input[..i];

    // Skip whitespace between first word and arguments.
    while i < input.len() && is_whitespace(input[i]) {
        i += 1;
    }
    let rest = &input[i..];
    (word, rest)
}

// ---------------------------------------------------------------------------
// Individual command handlers
// ---------------------------------------------------------------------------

fn cmd_help(output: &mut [u8]) -> usize {
    copy_to_buf(
        output,
        b"Available commands:\n\
          \x20 help      - show this help message\n\
          \x20 status    - show system telemetry\n\
          \x20 uptime    - show system uptime\n\
          \x20 reboot    - reboot the system\n\
          \x20 poweroff  - power off the system\n\
          \x20 version   - show version information\n\
          \x20 echo <..> - echo back arguments\n",
    )
}

fn cmd_status(output: &mut [u8]) -> usize {
    let telem = telemetry::collect();
    telemetry::format(&telem, output)
}

fn cmd_uptime(output: &mut [u8]) -> usize {
    let telem = telemetry::collect();

    let secs = telem.uptime_secs;
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    let s = secs % 60;

    // Format: "Uptime: Xd Xh Xm Xs\n"
    // We reuse a small stack buffer and a tiny writer.
    let mut tmp = [0u8; 64];
    let mut pos = 0usize;

    let prefix = b"Uptime: ";
    let plen = prefix.len().min(tmp.len());
    tmp[..plen].copy_from_slice(&prefix[..plen]);
    pos += plen;

    if days > 0 {
        pos += write_u64(&mut tmp[pos..], days);
        if pos < tmp.len() {
            tmp[pos] = b'd';
            pos += 1;
        }
        if pos < tmp.len() {
            tmp[pos] = b' ';
            pos += 1;
        }
    }

    pos += write_u64(&mut tmp[pos..], hours);
    if pos < tmp.len() {
        tmp[pos] = b'h';
        pos += 1;
    }
    if pos < tmp.len() {
        tmp[pos] = b' ';
        pos += 1;
    }

    pos += write_u64(&mut tmp[pos..], mins);
    if pos < tmp.len() {
        tmp[pos] = b'm';
        pos += 1;
    }
    if pos < tmp.len() {
        tmp[pos] = b' ';
        pos += 1;
    }

    pos += write_u64(&mut tmp[pos..], s);
    if pos < tmp.len() {
        tmp[pos] = b's';
        pos += 1;
    }
    if pos < tmp.len() {
        tmp[pos] = b'\n';
        pos += 1;
    }

    copy_to_buf(output, &tmp[..pos])
}

fn cmd_reboot(output: &mut [u8]) -> usize {
    let msg = b"Rebooting system...\n";
    let n = copy_to_buf(output, msg);
    syscall::reboot(
        syscall::LINUX_REBOOT_MAGIC1,
        syscall::LINUX_REBOOT_MAGIC2,
        syscall::LINUX_REBOOT_CMD_RESTART,
    );
    n
}

fn cmd_poweroff(output: &mut [u8]) -> usize {
    let msg = b"Powering off system...\n";
    let n = copy_to_buf(output, msg);
    syscall::reboot(
        syscall::LINUX_REBOOT_MAGIC1,
        syscall::LINUX_REBOOT_MAGIC2,
        syscall::LINUX_REBOOT_CMD_POWER_OFF,
    );
    n
}

fn cmd_version(output: &mut [u8]) -> usize {
    copy_to_buf(output, b"minimal-os 0.1.0 (aarch64)\n")
}

fn cmd_echo(args: &[u8], output: &mut [u8]) -> usize {
    if args.is_empty() {
        return copy_to_buf(output, b"\n");
    }
    let mut pos = 0usize;
    // Copy arguments.
    let n = args.len().min(output.len());
    output[..n].copy_from_slice(&args[..n]);
    pos += n;
    // Append newline if space remains.
    if pos < output.len() {
        output[pos] = b'\n';
        pos += 1;
    }
    pos
}

fn cmd_unknown(cmd: &[u8], output: &mut [u8]) -> usize {
    let prefix = b"Unknown command: ";
    let suffix = b"\nType 'help' for available commands.\n";

    let mut pos = 0usize;

    // prefix
    let n = prefix.len().min(output.len().saturating_sub(pos));
    output[pos..pos + n].copy_from_slice(&prefix[..n]);
    pos += n;

    // command name
    let n = cmd.len().min(output.len().saturating_sub(pos));
    output[pos..pos + n].copy_from_slice(&cmd[..n]);
    pos += n;

    // suffix
    let n = suffix.len().min(output.len().saturating_sub(pos));
    output[pos..pos + n].copy_from_slice(&suffix[..n]);
    pos += n;

    pos
}

// ---------------------------------------------------------------------------
// Number formatting helper
// ---------------------------------------------------------------------------

/// Write the decimal representation of `n` into `buf`.
/// Returns the number of bytes written. If `buf` is empty, returns 0.
fn write_u64(buf: &mut [u8], mut n: u64) -> usize {
    if buf.is_empty() {
        return 0;
    }
    if n == 0 {
        buf[0] = b'0';
        return 1;
    }

    let mut tmp = [0u8; 20]; // max digits for u64
    let mut idx = 0;
    while n > 0 {
        tmp[idx] = b'0' + (n % 10) as u8;
        n /= 10;
        idx += 1;
    }

    let len = idx.min(buf.len());
    for i in 0..len {
        buf[i] = tmp[idx - 1 - i];
    }
    len
}
