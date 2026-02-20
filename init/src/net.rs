// Networking module for the init binary (PID 1) on Raspberry Pi (aarch64 Linux).
//
// Provides TCP server functionality and network interface configuration using
// raw Linux syscalls. No std, no alloc — all buffers are stack-allocated.

use crate::syscall;

// ---------------------------------------------------------------------------
// Socket address structures
// ---------------------------------------------------------------------------

/// IPv4 socket address, matching the kernel's `struct sockaddr_in`.
#[repr(C)]
pub struct SockAddrIn {
    pub sin_family: u16,  // AF_INET = 2
    pub sin_port: u16,    // network byte order (big-endian)
    pub sin_addr: u32,    // network byte order
    pub sin_zero: [u8; 8],
}

/// ioctl request structure for network interface configuration.
/// The `ifr_data` field is a union — we size it large enough to hold a
/// `sockaddr_in` (16 bytes) plus padding to cover the kernel's `struct ifreq`.
#[repr(C)]
pub struct IfReq {
    pub ifr_name: [u8; 16],
    pub ifr_data: [u8; 24],
}

// ---------------------------------------------------------------------------
// Byte-order helpers
// ---------------------------------------------------------------------------

/// Convert a 16-bit value from host byte order to network byte order
/// (big-endian).
#[inline]
pub fn htons(val: u16) -> u16 {
    val.to_be()
}

/// Convert a 32-bit value from host byte order to network byte order
/// (big-endian).
#[inline]
pub fn htonl(val: u32) -> u32 {
    val.to_be()
}

/// Construct an IPv4 address in network byte order from four octets.
/// `ip4(192, 168, 1, 100)` returns the 32-bit representation of 192.168.1.100
/// in big-endian.
#[inline]
pub fn ip4(a: u8, b: u8, c: u8, d: u8) -> u32 {
    // Network byte order is big-endian: a is the most significant octet.
    u32::from_be_bytes([a, b, c, d])
}

// ---------------------------------------------------------------------------
// ioctl constants for network interface configuration
// ---------------------------------------------------------------------------

const SIOCSIFADDR: u64 = 0x8916;
const SIOCSIFNETMASK: u64 = 0x891C;
const SIOCSIFFLAGS: u64 = 0x8914;
const SIOCGIFFLAGS: u64 = 0x8913;
const IFF_UP: i16 = 0x1;
const IFF_RUNNING: i16 = 0x40;

// ---------------------------------------------------------------------------
// TcpListener
// ---------------------------------------------------------------------------

/// A listening TCP socket bound to a specific port on all interfaces
/// (INADDR_ANY).
pub struct TcpListener {
    fd: i32,
}

impl TcpListener {
    /// Create a TCP listener socket bound to `port` on all interfaces.
    ///
    /// Performs: socket() -> setsockopt(SO_REUSEADDR) -> bind() -> listen().
    /// Returns `Err(errno)` (negative) on failure at any step.
    pub fn bind(port: u16) -> Result<Self, i32> {
        // Create socket
        let fd = syscall::socket(syscall::AF_INET, syscall::SOCK_STREAM, 0);
        if fd < 0 {
            return Err(fd as i32);
        }
        let fd = fd as i32;

        // Set SO_REUSEADDR so we can re-bind quickly after restart
        let optval: i32 = 1;
        let ret = syscall::setsockopt(
            fd,
            syscall::SOL_SOCKET,
            syscall::SO_REUSEADDR,
            &optval as *const i32 as *const u8,
            core::mem::size_of::<i32>() as u32,
        );
        if ret < 0 {
            syscall::close(fd);
            return Err(ret as i32);
        }

        // Bind to INADDR_ANY:port
        let addr = SockAddrIn {
            sin_family: syscall::AF_INET as u16,
            sin_port: htons(port),
            sin_addr: htonl(0), // INADDR_ANY
            sin_zero: [0u8; 8],
        };
        let ret = syscall::bind(
            fd,
            &addr as *const SockAddrIn as *const u8,
            core::mem::size_of::<SockAddrIn>() as u32,
        );
        if ret < 0 {
            syscall::close(fd);
            return Err(ret as i32);
        }

        // Listen with a reasonable backlog
        let ret = syscall::listen(fd, 8);
        if ret < 0 {
            syscall::close(fd);
            return Err(ret as i32);
        }

        Ok(TcpListener { fd })
    }

    /// Accept an incoming connection. Blocks until a client connects.
    /// Returns the connected `TcpStream`.
    pub fn accept(&self) -> Result<TcpStream, i32> {
        let mut client_addr = SockAddrIn {
            sin_family: 0,
            sin_port: 0,
            sin_addr: 0,
            sin_zero: [0u8; 8],
        };
        let mut addrlen = core::mem::size_of::<SockAddrIn>() as u32;

        let client_fd = syscall::accept(
            self.fd,
            &mut client_addr as *mut SockAddrIn as *mut u8,
            &mut addrlen,
        );
        if client_fd < 0 {
            return Err(client_fd as i32);
        }

        Ok(TcpStream { fd: client_fd as i32 })
    }

    /// Return the underlying file descriptor.
    pub fn fd(&self) -> i32 {
        self.fd
    }
}

impl Drop for TcpListener {
    fn drop(&mut self) {
        syscall::close(self.fd);
    }
}

// ---------------------------------------------------------------------------
// TcpStream
// ---------------------------------------------------------------------------

/// A connected TCP stream (either accepted from a listener or created from a
/// raw file descriptor).
pub struct TcpStream {
    fd: i32,
}

impl TcpStream {
    /// Wrap an existing file descriptor as a `TcpStream`. The caller
    /// transfers ownership — the fd will be closed when the stream is dropped.
    pub fn from_fd(fd: i32) -> Self {
        TcpStream { fd }
    }

    /// Read up to `buf.len()` bytes from the stream into `buf`.
    /// Returns the number of bytes read, or `Err(errno)` on failure.
    /// A return of `Ok(0)` indicates the peer has closed the connection.
    pub fn read(&self, buf: &mut [u8]) -> Result<usize, i32> {
        let ret = syscall::read(self.fd, buf);
        if ret < 0 {
            Err(ret as i32)
        } else {
            Ok(ret as usize)
        }
    }

    /// Write up to `buf.len()` bytes from `buf` to the stream.
    /// Returns the number of bytes actually written, or `Err(errno)` on
    /// failure. Note: a short write is not an error — use `write_all` to
    /// guarantee all bytes are sent.
    pub fn write(&self, buf: &[u8]) -> Result<usize, i32> {
        let ret = syscall::write(self.fd, buf);
        if ret < 0 {
            Err(ret as i32)
        } else {
            Ok(ret as usize)
        }
    }

    /// Write the entire buffer, retrying on short writes, until all bytes have
    /// been sent or an error occurs.
    pub fn write_all(&self, buf: &[u8]) -> Result<(), i32> {
        let mut offset = 0usize;
        while offset < buf.len() {
            let ret = syscall::write(self.fd, &buf[offset..]);
            if ret < 0 {
                return Err(ret as i32);
            }
            offset += ret as usize;
        }
        Ok(())
    }

    /// Return the underlying file descriptor.
    pub fn fd(&self) -> i32 {
        self.fd
    }

    /// Set the stream to non-blocking or blocking mode.
    pub fn set_nonblocking(&self, nonblocking: bool) -> Result<(), i32> {
        let flags = syscall::fcntl(self.fd, syscall::F_GETFL, 0);
        if flags < 0 {
            return Err(flags as i32);
        }

        let new_flags = if nonblocking {
            flags as usize | syscall::O_NONBLOCK as usize
        } else {
            flags as usize & !(syscall::O_NONBLOCK as usize)
        };

        let ret = syscall::fcntl(self.fd, syscall::F_SETFL, new_flags);
        if ret < 0 {
            Err(ret as i32)
        } else {
            Ok(())
        }
    }
}

impl Drop for TcpStream {
    fn drop(&mut self) {
        syscall::close(self.fd);
    }
}

// ---------------------------------------------------------------------------
// Network interface configuration via ioctl
// ---------------------------------------------------------------------------

/// Write a `SockAddrIn` into the data portion of an `IfReq`.
///
/// The kernel's `struct ifreq` union overlays various address types at
/// offset 16. We write the raw bytes of a `SockAddrIn` there.
fn write_sockaddr_to_ifreq(ifreq: &mut IfReq, addr: &SockAddrIn) {
    let src = addr as *const SockAddrIn as *const u8;
    let dst = ifreq.ifr_data.as_mut_ptr();
    let len = core::mem::size_of::<SockAddrIn>();
    // Safety: both pointers are valid and the destination is large enough.
    unsafe {
        core::ptr::copy_nonoverlapping(src, dst, len);
    }
}

/// Configure a network interface by name with a static IP address and netmask,
/// then bring it up.
///
/// Uses the `SIOCSIFADDR`, `SIOCSIFNETMASK`, `SIOCGIFFLAGS`, and
/// `SIOCSIFFLAGS` ioctls on an `AF_INET` socket.
///
/// # Arguments
/// - `name`: interface name as a 16-byte null-padded array (e.g. `b"eth0\0\0..."`)
/// - `ip`: IPv4 address octets, e.g. `[192, 168, 1, 100]`
/// - `netmask`: subnet mask octets, e.g. `[255, 255, 255, 0]`
pub fn configure_interface(name: &[u8; 16], ip: [u8; 4], netmask: [u8; 4]) -> Result<(), i32> {
    // We need a socket fd to perform ioctls on. Any AF_INET socket will do.
    let sock_fd = syscall::socket(syscall::AF_INET, syscall::SOCK_DGRAM, 0);
    if sock_fd < 0 {
        return Err(sock_fd as i32);
    }
    let sock_fd = sock_fd as i32;

    // Helper closure: build a fresh IfReq with the interface name.
    let make_ifreq = |iface_name: &[u8; 16]| -> IfReq {
        let mut req = IfReq {
            ifr_name: [0u8; 16],
            ifr_data: [0u8; 24],
        };
        req.ifr_name = *iface_name;
        req
    };

    // --- Set IP address ---
    let mut req = make_ifreq(name);
    let addr = SockAddrIn {
        sin_family: syscall::AF_INET as u16,
        sin_port: 0,
        sin_addr: ip4(ip[0], ip[1], ip[2], ip[3]),
        sin_zero: [0u8; 8],
    };
    write_sockaddr_to_ifreq(&mut req, &addr);

    let ret = syscall::ioctl(
        sock_fd,
        SIOCSIFADDR,
        &req as *const IfReq as usize,
    );
    if ret < 0 {
        syscall::close(sock_fd);
        return Err(ret as i32);
    }

    // --- Set netmask ---
    let mut req = make_ifreq(name);
    let mask = SockAddrIn {
        sin_family: syscall::AF_INET as u16,
        sin_port: 0,
        sin_addr: ip4(netmask[0], netmask[1], netmask[2], netmask[3]),
        sin_zero: [0u8; 8],
    };
    write_sockaddr_to_ifreq(&mut req, &mask);

    let ret = syscall::ioctl(
        sock_fd,
        SIOCSIFNETMASK,
        &req as *const IfReq as usize,
    );
    if ret < 0 {
        syscall::close(sock_fd);
        return Err(ret as i32);
    }

    // --- Bring interface UP ---
    // First read current flags.
    let mut req = make_ifreq(name);
    let ret = syscall::ioctl(
        sock_fd,
        SIOCGIFFLAGS,
        &mut req as *mut IfReq as usize,
    );
    if ret < 0 {
        syscall::close(sock_fd);
        return Err(ret as i32);
    }

    // The flags are stored as a 16-bit value at the start of ifr_data.
    // Read current flags, set IFF_UP | IFF_RUNNING, write them back.
    let current_flags =
        i16::from_ne_bytes([req.ifr_data[0], req.ifr_data[1]]);
    let new_flags = current_flags | IFF_UP | IFF_RUNNING;
    let flag_bytes = new_flags.to_ne_bytes();
    req.ifr_data[0] = flag_bytes[0];
    req.ifr_data[1] = flag_bytes[1];

    let ret = syscall::ioctl(
        sock_fd,
        SIOCSIFFLAGS,
        &req as *const IfReq as usize,
    );
    if ret < 0 {
        syscall::close(sock_fd);
        return Err(ret as i32);
    }

    syscall::close(sock_fd);
    Ok(())
}

// ---------------------------------------------------------------------------
// High-level init_network
// ---------------------------------------------------------------------------

/// Bring up the eth0 interface with a default static IP configuration.
///
/// Configures eth0 with:
/// - IP:      192.168.1.100
/// - Netmask: 255.255.255.0
pub fn init_network() -> Result<(), i32> {
    // Build a null-padded 16-byte interface name for "eth0".
    let mut name = [0u8; 16];
    name[0] = b'e';
    name[1] = b't';
    name[2] = b'h';
    name[3] = b'0';

    configure_interface(&name, [192, 168, 1, 100], [255, 255, 255, 0])
}

// ---------------------------------------------------------------------------
// TCP servers
// ---------------------------------------------------------------------------

/// Run a TCP command server on the given port.
///
/// Accepts connections in a loop. For each connection:
/// 1. Reads a command (up to 1024 bytes) from the client.
/// 2. Passes the command bytes to `crate::command::handle_command`.
/// 3. Sends the response back to the client.
/// 4. Closes the connection.
///
/// On error the server logs via `kprintln!` and continues accepting.
pub fn run_command_server(port: u16) {
    let listener = match TcpListener::bind(port) {
        Ok(l) => l,
        Err(e) => {
            crate::kprintln!("net: command server: failed to bind port {}: err {}", port, e);
            return;
        }
    };

    crate::kprintln!("net: command server listening on port {}", port);

    loop {
        let stream = match listener.accept() {
            Ok(s) => s,
            Err(e) => {
                crate::kprintln!("net: command server: accept failed: err {}", e);
                continue;
            }
        };

        // Read the incoming command into a stack buffer.
        let mut buf = [0u8; 1024];
        let n = match stream.read(&mut buf) {
            Ok(0) => {
                // Client disconnected immediately.
                continue;
            }
            Ok(n) => n,
            Err(e) => {
                crate::kprintln!("net: command server: read failed: err {}", e);
                continue;
            }
        };

        // Process the command.
        let mut response = [0u8; 2048];
        let resp_len = crate::command::handle_command(&buf[..n], &mut response);

        // Send the response.
        if let Err(e) = stream.write_all(&response[..resp_len]) {
            crate::kprintln!("net: command server: write failed: err {}", e);
        }

        // `stream` is dropped here, closing the connection.
    }
}

/// Run a TCP telemetry server on the given port.
///
/// Accepts connections in a loop. For each connection:
/// 1. Collects current telemetry via `crate::telemetry::collect()`.
/// 2. Formats the telemetry data into a stack buffer using `crate::telemetry::format()`.
/// 3. Sends it to the client.
/// 4. Closes the connection.
///
/// On error the server logs via `kprintln!` and continues accepting.
pub fn run_telemetry_server(port: u16) {
    let listener = match TcpListener::bind(port) {
        Ok(l) => l,
        Err(e) => {
            crate::kprintln!("net: telemetry server: failed to bind port {}: err {}", port, e);
            return;
        }
    };

    crate::kprintln!("net: telemetry server listening on port {}", port);

    loop {
        let stream = match listener.accept() {
            Ok(s) => s,
            Err(e) => {
                crate::kprintln!("net: telemetry server: accept failed: err {}", e);
                continue;
            }
        };

        // Collect and format telemetry into a stack buffer.
        let telem = crate::telemetry::collect();
        let mut buf = [0u8; 4096];
        let len = crate::telemetry::format(&telem, &mut buf);

        // Send the telemetry data.
        if let Err(e) = stream.write_all(&buf[..len]) {
            crate::kprintln!("net: telemetry server: write failed: err {}", e);
        }

        // `stream` is dropped here, closing the connection.
    }
}
