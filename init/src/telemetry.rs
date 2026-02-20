// Telemetry collection module for minimal-os init
//
// Reads system information via Linux syscalls (sysinfo, clock_gettime, etc.)
// and formats it for human-readable output. Entirely no_std / no alloc.

use crate::syscall;

// ---------------------------------------------------------------------------
// SystemTelemetry
// ---------------------------------------------------------------------------

pub struct SystemTelemetry {
    pub uptime_secs: u64,
    pub mem_total_kb: u64,
    pub mem_free_kb: u64,
    pub mem_used_kb: u64,
    pub load_1: u64,
    pub load_5: u64,
    pub load_15: u64,
    pub num_procs: u16,
}

// ---------------------------------------------------------------------------
// Collection
// ---------------------------------------------------------------------------

/// Collect current system telemetry via the `sysinfo` syscall.
pub fn collect() -> SystemTelemetry {
    let mut info = unsafe { core::mem::zeroed::<syscall::SysInfo>() };
    unsafe {
        syscall::sysinfo(&mut info as *mut syscall::SysInfo);
    }

    let mem_unit = if info.mem_unit == 0 {
        1u64
    } else {
        info.mem_unit as u64
    };

    let mem_total_kb = info.totalram * mem_unit / 1024;
    let mem_free_kb = info.freeram * mem_unit / 1024;
    let mem_used_kb = mem_total_kb.saturating_sub(mem_free_kb);

    // Load averages are in fixed-point with a shift of 16 (SI_LOAD_SHIFT = 16,
    // so the denominator is 65536). We take the integer part only.
    let load_1 = info.loads[0] / 65536;
    let load_5 = info.loads[1] / 65536;
    let load_15 = info.loads[2] / 65536;

    SystemTelemetry {
        uptime_secs: info.uptime as u64,
        mem_total_kb,
        mem_free_kb,
        mem_used_kb,
        load_1,
        load_5,
        load_15,
        num_procs: info.procs,
    }
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

/// A tiny, no-alloc buffer writer. Keeps a cursor into a mutable byte slice
/// and provides methods for appending strings and numbers.
struct FmtBuf<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> FmtBuf<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        FmtBuf { buf, pos: 0 }
    }

    /// Append a byte slice. Truncates silently if the buffer is full.
    fn push_str(&mut self, s: &[u8]) {
        let remaining = self.buf.len().saturating_sub(self.pos);
        let len = s.len().min(remaining);
        self.buf[self.pos..self.pos + len].copy_from_slice(&s[..len]);
        self.pos += len;
    }

    /// Append a single byte.
    fn push_byte(&mut self, b: u8) {
        if self.pos < self.buf.len() {
            self.buf[self.pos] = b;
            self.pos += 1;
        }
    }

    /// Append the decimal representation of a `u64`.
    fn push_u64(&mut self, mut n: u64) {
        if n == 0 {
            self.push_byte(b'0');
            return;
        }
        // Max decimal digits for u64 is 20.
        let mut tmp = [0u8; 20];
        let mut idx = 0;
        while n > 0 {
            tmp[idx] = b'0' + (n % 10) as u8;
            n /= 10;
            idx += 1;
        }
        // Digits are in reverse order in `tmp`; push them out forwards.
        while idx > 0 {
            idx -= 1;
            self.push_byte(tmp[idx]);
        }
    }

    /// Append the decimal representation of a `u16`.
    fn push_u16(&mut self, n: u16) {
        self.push_u64(n as u64);
    }

    /// Return the number of bytes written so far.
    fn len(&self) -> usize {
        self.pos
    }
}

// ---------------------------------------------------------------------------
// Public formatter
// ---------------------------------------------------------------------------

/// Format `telemetry` as human-readable text into `buf`.
/// Returns the number of bytes written.
///
/// Output format:
/// ```text
/// === System Telemetry ===
/// Uptime:     123s
/// Memory:     512000 KB total, 256000 KB free, 256000 KB used
/// Load:       0/0/0
/// Processes:  3
/// ```
pub fn format(telemetry: &SystemTelemetry, buf: &mut [u8]) -> usize {
    let mut f = FmtBuf::new(buf);

    f.push_str(b"=== System Telemetry ===\n");

    // Uptime
    f.push_str(b"Uptime:     ");
    f.push_u64(telemetry.uptime_secs);
    f.push_str(b"s\n");

    // Memory
    f.push_str(b"Memory:     ");
    f.push_u64(telemetry.mem_total_kb);
    f.push_str(b" KB total, ");
    f.push_u64(telemetry.mem_free_kb);
    f.push_str(b" KB free, ");
    f.push_u64(telemetry.mem_used_kb);
    f.push_str(b" KB used\n");

    // Load
    f.push_str(b"Load:       ");
    f.push_u64(telemetry.load_1);
    f.push_byte(b'/');
    f.push_u64(telemetry.load_5);
    f.push_byte(b'/');
    f.push_u64(telemetry.load_15);
    f.push_byte(b'\n');

    // Processes
    f.push_str(b"Processes:  ");
    f.push_u16(telemetry.num_procs);
    f.push_byte(b'\n');

    f.len()
}

// ---------------------------------------------------------------------------
// CPU temperature
// ---------------------------------------------------------------------------

/// Attempt to read the CPU temperature from the kernel thermal zone.
///
/// The file `/sys/class/thermal/thermal_zone0/temp` contains the temperature
/// in millidegrees Celsius (e.g. `45000` means 45.0 C).
///
/// Returns `Some(millidegrees)` on success, `None` if the file cannot be
/// opened or parsed.
pub fn read_cpu_temp() -> Option<i32> {
    // Path must be null-terminated for the openat syscall.
    let path = b"/sys/class/thermal/thermal_zone0/temp\0";

    let fd = syscall::openat(
        syscall::AT_FDCWD,
        path.as_ptr(),
        syscall::O_RDONLY,
        0,
    );
    if fd < 0 {
        return None;
    }
    let fd = fd as i32;

    let mut buf = [0u8; 16];
    let n = syscall::read(fd, &mut buf);
    syscall::close(fd);

    if n <= 0 {
        return None;
    }

    // Parse the decimal integer from the buffer. The content is typically
    // something like "45000\n".
    let n = n as usize;
    let mut value: i32 = 0;
    let mut negative = false;
    let mut started = false;

    for &b in &buf[..n] {
        match b {
            b'-' if !started => {
                negative = true;
                started = true;
            }
            b'0'..=b'9' => {
                started = true;
                value = value.wrapping_mul(10).wrapping_add((b - b'0') as i32);
            }
            // Stop at whitespace / newline / any non-digit after digits started.
            _ if started => break,
            // Skip leading whitespace.
            _ => {}
        }
    }

    if !started {
        return None;
    }

    if negative {
        value = -value;
    }

    Some(value)
}
