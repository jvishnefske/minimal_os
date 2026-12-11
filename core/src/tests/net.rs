//! Sockets through the syscall layer.

use super::*;

const AT: u64 = abi::AT_FDCWD as u64;

fn v4(port: u16) -> Vec<u8> {
    let mut v = vec![0u8; 16];
    v[..2].copy_from_slice(&(abi::AF_INET as u16).to_le_bytes());
    v[2..4].copy_from_slice(&port.to_be_bytes());
    v[4..8].copy_from_slice(&[127, 0, 0, 1]);
    v
}

fn unix(path: &str) -> Vec<u8> {
    let mut v = (abi::AF_UNIX as u16).to_le_bytes().to_vec();
    v.extend_from_slice(path.as_bytes());
    v.push(0);
    v
}

/// The name a socket call stores: `(bytes, length)`.
fn name<F: TestFrame>(sim: &mut Sim<F>, tid: Pid, sys: Sys, fd: i64) -> Result<Vec<u8>, i64> {
    let buf = sim.alloc(tid, 128);
    let len = sim.put(tid, &128u32.to_le_bytes());
    let r = sim.sys(tid, sys, &[fd as u64, buf, len]);
    if r < 0 {
        return Err(r);
    }
    let n = sim.u32_at(tid, len) as usize;
    Ok(sim.get(tid, buf, n))
}

/// A listening TCP socket on a fresh loopback port: `(fd, port)`.
fn listener<F: TestFrame>(sim: &mut Sim<F>, tid: Pid) -> (i64, u16) {
    let fd = sim.sys(tid, Sys::Socket, &[abi::AF_INET, abi::SOCK_STREAM | abi::SOCK_CLOEXEC, 0]);
    assert!(fd >= 0);
    let addr = sim.put(tid, &v4(0));
    assert_eq!(sim.sys(tid, Sys::Bind, &[fd as u64, addr, 16]), 0);
    assert_eq!(sim.sys(tid, Sys::Listen, &[fd as u64, 16]), 0);
    let bound = name(sim, tid, Sys::Getsockname, fd).unwrap();
    (fd, u16::from_be_bytes([bound[2], bound[3]]))
}

fn tcp_over_loopback<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let (l, port) = listener(&mut sim, 1);
    assert_eq!(sim.sys(1, Sys::Fcntl, &[l as u64, abi::F_GETFD]), 1, "SOCK_CLOEXEC");
    // accept blocks until a client connects
    let server = sim.fork(1);
    let peer = sim.alloc(server, 32);
    let peer_len = sim.put(server, &32u32.to_le_bytes());
    assert_eq!(sim.try_sys(server, Sys::Accept4, &[l as u64, peer, peer_len, abi::SOCK_NONBLOCK]), None);
    let c = sim.sys(1, Sys::Socket, &[abi::AF_INET, abi::SOCK_STREAM, 6]);
    let dest = sim.put(1, &v4(port));
    assert_eq!(sim.sys(1, Sys::Connect, &[c as u64, dest, 16]), 0);
    assert_eq!(sim.sys(1, Sys::Connect, &[c as u64, dest, 16]), err(Errno::EISCONN));
    let conn = sim.woke(server);
    assert!(conn > l);
    assert_ne!(sim.sys(server, Sys::Fcntl, &[conn as u64, abi::F_GETFL]) as u32 & abi::O_NONBLOCK, 0);
    // each side knows the other's address
    let client_name = name(&mut sim, 1, Sys::Getsockname, c).unwrap();
    assert_eq!(sim.get(server, peer, 16), client_name);
    assert_eq!(name(&mut sim, 1, Sys::Getpeername, c).unwrap(), v4(port));
    assert_eq!(name(&mut sim, server, Sys::Getsockname, conn).unwrap(), v4(port));
    assert_eq!(name(&mut sim, 1, Sys::Getpeername, l), Err(err(Errno::ENOTCONN)));
    // bytes flow both ways, through read/write and send/recv
    assert_eq!(sim.write(1, c, b"HELLO TCP\n"), 10);
    assert_eq!(sim.read(server, conn, 64).unwrap(), b"HELLO TCP\n");
    assert_eq!(sim.read(server, conn, 64), Err(err(Errno::EAGAIN)), "non-blocking and empty");
    let msg = sim.put(server, b"reply");
    assert_eq!(sim.sys(server, Sys::Sendto, &[conn as u64, msg, 5, 0, 0, 0]), 5);
    let buf = sim.alloc(1, 16);
    assert_eq!(sim.sys(1, Sys::Recvfrom, &[c as u64, buf, 16, 2, 0, 0]), 5, "MSG_PEEK");
    assert_eq!(sim.sys(1, Sys::Recvfrom, &[c as u64, buf, 2, 0, 0, 0]), 2);
    assert_eq!(sim.get(1, buf, 2), b"re");
    let n = sim.alloc(1, 4);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[c as u64, abi::FIONREAD, n]), 0);
    assert_eq!(sim.u32_at(1, n), 3);
    // a blocking read waits for data, with poll and epoll agreeing
    assert_eq!(sim.read(1, c, 16).unwrap(), b"ply");
    let pfd = sim.put(1, &[(c as u32).to_le_bytes().to_vec(), (abi::POLLIN | abi::POLLOUT).to_le_bytes().to_vec(), vec![0, 0]].concat());
    let zero = sim.put(1, &[0u8; 16]);
    assert_eq!(sim.sys(1, Sys::Ppoll, &[pfd, 1, zero, 0, 8]), 1);
    assert_eq!(u16::from_le_bytes(sim.get(1, pfd + 6, 2).try_into().unwrap()), abi::POLLOUT);
    assert_eq!(sim.try_sys(1, Sys::Read, &[c as u64, buf, 16]), None);
    assert_eq!(sim.write(server, conn, b"more"), 4);
    assert_eq!(sim.woke(1), 4);
    // fstat says socket; lseek and pread do not apply
    let st = sim.alloc(1, 256);
    assert_eq!(sim.sys(1, Sys::Fstat, &[c as u64, st]), 0);
    assert_eq!(sim.u32_at(1, st + if F::ARCH == Arch::X86_64 { 24 } else { 16 }) & abi::S_IFMT, abi::S_IFSOCK);
    assert_eq!(sim.sys(1, Sys::Pread64, &[c as u64, buf, 1, 0]), err(Errno::ESPIPE));
    // shutdown(SHUT_WR) is the end of the stream for the peer; close finishes it
    assert_eq!(sim.sys(1, Sys::Shutdown, &[c as u64, abi::SHUT_WR]), 0);
    assert_eq!(sim.sys(server, Sys::Fcntl, &[conn as u64, abi::F_SETFL, 0]), 0);
    assert_eq!(sim.read(server, conn, 8).unwrap(), b"");
    assert_eq!(sim.write(1, c, b"x"), err(Errno::EPIPE));
    sim.pump();
    // the SIGPIPE went to init, which ignores unhandled signals
    assert_eq!(sim.state(1), Some(State::Running));
    sim.sys(server, Sys::Close, &[conn as u64]);
    assert_eq!(sim.read(1, c, 8).unwrap(), b"");
    // MSG_NOSIGNAL: EPIPE without the signal
    let x = sim.put(1, b"x");
    assert_eq!(sim.sys(1, Sys::Sendto, &[c as u64, x, 1, 0x4000, 0, 0]), err(Errno::EPIPE));
    // refused, unreachable, wrong family
    let c2 = sim.sys(1, Sys::Socket, &[abi::AF_INET, abi::SOCK_STREAM, 0]) as u64;
    let nobody = sim.put(1, &v4(1));
    assert_eq!(sim.sys(1, Sys::Connect, &[c2, nobody, 16]), err(Errno::ECONNREFUSED));
    let mut far = v4(80);
    far[4..8].copy_from_slice(&[93, 184, 216, 34]);
    let far = sim.put(1, &far);
    assert_eq!(sim.sys(1, Sys::Connect, &[c2, far, 16]), err(Errno::ENETUNREACH));
    let un = sim.put(1, &unix("/tmp/x"));
    assert_eq!(sim.sys(1, Sys::Connect, &[c2, un, 9]), err(Errno::EAFNOSUPPORT));
    assert_eq!(sim.sys(1, Sys::Connect, &[c2, 0x10, 16]), err(Errno::EFAULT));
    assert_eq!(sim.sys(1, Sys::Connect, &[1, nobody, 16]), err(Errno::ENOTSOCK));
    assert_eq!(sim.sys(1, Sys::Connect, &[99, nobody, 16]), err(Errno::EBADF));
    assert_eq!(sim.sys(1, Sys::Bind, &[c2, nobody, 300]), err(Errno::EINVAL));
    // a non-blocking accept with nothing to accept
    assert_eq!(sim.sys(1, Sys::Fcntl, &[l as u64, abi::F_SETFL, abi::O_NONBLOCK as u64]), 0);
    assert_eq!(sim.sys(1, Sys::Accept, &[l as u64, 0, 0]), err(Errno::EAGAIN));
    assert_eq!(sim.sys(1, Sys::Accept4, &[l as u64, 0, 0, 1]), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::Accept, &[c2, 0, 0]), err(Errno::EINVAL));
    // everything closed: no socket is left behind
    for fd in [l, c, c2 as i64] {
        sim.sys(1, Sys::Close, &[fd as u64]);
    }
    sim.try_sys(server, Sys::ExitGroup, &[0]);
    sim.pump();
    assert!(sim.k.socks.is_empty());
}

fn socket_creation_rules<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    assert_eq!(sim.sys(1, Sys::Socket, &[16, 3, 0]), err(Errno::EAFNOSUPPORT), "AF_NETLINK");
    assert_eq!(sim.sys(1, Sys::Socket, &[abi::AF_INET, 3, 0]), err(Errno::ESOCKTNOSUPPORT), "SOCK_RAW");
    assert_eq!(sim.sys(1, Sys::Socket, &[abi::AF_INET, abi::SOCK_STREAM, 17]), err(Errno::EPROTONOSUPPORT));
    assert_eq!(sim.sys(1, Sys::Socket, &[abi::AF_UNIX, abi::SOCK_DGRAM, 17]), err(Errno::EPROTONOSUPPORT));
    assert_eq!(sim.sys(1, Sys::Socket, &[abi::AF_INET, abi::SOCK_STREAM | 0x10, 0]), err(Errno::EINVAL));
    let log = sim.console();
    assert!(log.contains("unsupported: socket address family") && log.contains("unsupported: socket type"), "{log}");
    let sv = sim.alloc(1, 8);
    assert_eq!(sim.sys(1, Sys::Socketpair, &[abi::AF_INET, abi::SOCK_STREAM, 0, sv]), err(Errno::EOPNOTSUPP));
    assert_eq!(sim.sys(1, Sys::Socketpair, &[abi::AF_UNIX, 5, 0, sv]), err(Errno::ESOCKTNOSUPPORT));
    assert_eq!(sim.sys(1, Sys::Socketpair, &[abi::AF_UNIX, abi::SOCK_STREAM, 1, sv]), err(Errno::EPROTONOSUPPORT));
    assert_eq!(sim.sys(1, Sys::Socketpair, &[abi::AF_UNIX, abi::SOCK_STREAM, 0, 0x10]), err(Errno::EFAULT));
    assert!(sim.k.socks.is_empty());
    // a socket pair: connected, both ways
    assert_eq!(sim.sys(1, Sys::Socketpair, &[abi::AF_UNIX, abi::SOCK_STREAM | abi::SOCK_NONBLOCK, 0, sv]), 0);
    let (a, b) = (sim.u32_at(1, sv) as i64, sim.u32_at(1, sv + 4) as i64);
    assert_eq!(sim.write(1, a, b"uds"), 3);
    assert_eq!(sim.read(1, b, 8).unwrap(), b"uds");
    assert_eq!(sim.read(1, b, 8), Err(err(Errno::EAGAIN)));
    assert_eq!(name(&mut sim, 1, Sys::Getpeername, a).unwrap(), [1, 0]);
    // vectored I/O and splice use the same path
    let (p, q) = (sim.put(1, b"ab"), sim.put(1, b"cd"));
    let iov = sim.put(1, &[p.to_le_bytes(), 2u64.to_le_bytes(), q.to_le_bytes(), 2u64.to_le_bytes()].concat());
    assert_eq!(sim.sys(1, Sys::Writev, &[a as u64, iov, 2]), 4);
    let file = sim.open(1, "/tmp/out", abi::O_CREAT | abi::O_RDWR, 0o600) as u64;
    let motd = sim.open(1, "/etc/motd", 0, 0) as u64;
    assert_eq!(sim.sys(1, Sys::Sendfile, &[a as u64, motd, 0, 100]), 13);
    assert_eq!(sim.read(1, b, 64).unwrap(), b"abcdhello, world\n");
    let _ = file;
    // the interface index of the loopback
    let ifr = sim.put(1, &[b"lo".to_vec(), vec![0; 38]].concat());
    assert_eq!(sim.sys(1, Sys::Ioctl, &[a as u64, 0x8933, ifr]), 0);
    assert_eq!(sim.u32_at(1, ifr + 16), 1);
    let ifr = sim.put(1, &[b"eth0".to_vec(), vec![0; 36]].concat());
    assert_eq!(sim.sys(1, Sys::Ioctl, &[a as u64, 0x8933, ifr]), err(Errno::ENODEV));
    assert_eq!(sim.sys(1, Sys::Ioctl, &[a as u64, 0x8999, ifr]), err(Errno::ENOTTY));
}

fn udp_datagrams<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let a = sim.sys(1, Sys::Socket, &[abi::AF_INET, abi::SOCK_DGRAM, 0]) as u64;
    let b = sim.sys(1, Sys::Socket, &[abi::AF_INET, abi::SOCK_DGRAM, 17]) as u64;
    let any = sim.put(1, &v4(0));
    assert_eq!(sim.sys(1, Sys::Bind, &[b, any, 16]), 0);
    let b_name = name(&mut sim, 1, Sys::Getsockname, b as i64).unwrap();
    let to_b = sim.put(1, &b_name);
    let ping = sim.put(1, b"ping");
    // no destination yet
    assert_eq!(sim.sys(1, Sys::Sendto, &[a, ping, 4, 0, 0, 0]), err(Errno::EDESTADDRREQ));
    assert_eq!(sim.sys(1, Sys::Sendto, &[a, ping, 4, 0, to_b, 16]), 4);
    // recvfrom says who sent it: a, bound to a port by sending
    let (buf, from, from_len) = (sim.alloc(1, 64), sim.alloc(1, 32), sim.put(1, &32u32.to_le_bytes()));
    assert_eq!(sim.sys(1, Sys::Recvfrom, &[b, buf, 64, 0, from, from_len]), 4);
    assert_eq!(sim.get(1, buf, 4), b"ping");
    let a_name = name(&mut sim, 1, Sys::Getsockname, a as i64).unwrap();
    assert_eq!((sim.u32_at(1, from_len), sim.get(1, from, 16)), (16, a_name));
    // a datagram longer than the buffer is cut; MSG_TRUNC reports its size
    assert_eq!(sim.sys(1, Sys::Sendto, &[a, ping, 4, 0, to_b, 16]), 4);
    assert_eq!(sim.sys(1, Sys::Recvfrom, &[b, buf, 2, 0x20, 0, 0]), 4);
    // a blocking receive, with SO_RCVTIMEO
    let tv = sim.put(1, &[0u64.to_le_bytes(), 5000u64.to_le_bytes()].concat());
    assert_eq!(sim.sys(1, Sys::Setsockopt, &[b, 1, 20, tv, 16]), 0);
    assert_eq!(sim.try_sys(1, Sys::Recvfrom, &[b, buf, 64, 0, 0, 0]), None);
    sim.advance(4_000_000);
    assert!(sim.blocked(1));
    sim.advance(2_000_000);
    assert_eq!(sim.woke(1), err(Errno::EAGAIN));
    let (out, out_len) = (sim.alloc(1, 16), sim.put(1, &16u32.to_le_bytes()));
    assert_eq!(sim.sys(1, Sys::Getsockopt, &[b, 1, 20, out, out_len]), 0);
    assert_eq!((sim.u64_at(1, out), sim.u64_at(1, out + 8)), (0, 5000));
    // a connected UDP socket: send without an address; nobody there is a refusal on the next call
    assert_eq!(sim.sys(1, Sys::Connect, &[a, to_b, 16]), 0);
    assert_eq!(sim.write(1, a as i64, b"via connect"), 11);
    assert_eq!(sim.read(1, b as i64, 64).unwrap(), b"via connect");
    let nobody = sim.put(1, &v4(9));
    assert_eq!(sim.sys(1, Sys::Connect, &[a, nobody, 16]), 0);
    assert_eq!(sim.write(1, a as i64, b"lost"), 4);
    assert_eq!(sim.sys(1, Sys::Recvfrom, &[a, buf, 64, 0x40, 0, 0]), err(Errno::ECONNREFUSED));
    assert_eq!(sim.sys(1, Sys::Recvfrom, &[a, buf, 64, 0x40, 0, 0]), err(Errno::EAGAIN), "MSG_DONTWAIT");
    // AF_UNSPEC dissolves the association
    let unspec = sim.put(1, &[0u8; 16]);
    assert_eq!(sim.sys(1, Sys::Connect, &[a, unspec, 16]), 0);
    assert_eq!(sim.write(1, a as i64, b"x"), err(Errno::EDESTADDRREQ));
    // an unconnected send to a closed port just vanishes
    assert_eq!(sim.sys(1, Sys::Sendto, &[a, ping, 4, 0, nobody, 16]), 4);
    let mut far = v4(53);
    far[4..8].copy_from_slice(&[8, 8, 8, 8]);
    let far = sim.put(1, &far);
    assert_eq!(sim.sys(1, Sys::Sendto, &[a, ping, 4, 0, far, 16]), err(Errno::ENETUNREACH));
    assert_eq!(sim.sys(1, Sys::Connect, &[a, far, 16]), err(Errno::ENETUNREACH));
    assert_eq!(sim.sys(1, Sys::Sendto, &[a, ping, 4, 1, to_b, 16]), err(Errno::EOPNOTSUPP), "MSG_OOB");
    assert_eq!(sim.sys(1, Sys::Recvfrom, &[a, buf, 4, 1, 0, 0]), err(Errno::EOPNOTSUPP));
    assert_eq!(sim.sys(1, Sys::Listen, &[a, 1]), err(Errno::EOPNOTSUPP));
    // sendmmsg and recvmmsg: several datagrams per call
    let hdr = |sim: &mut Sim<F>, data: &[u8], dest: u64| {
        let p = sim.put(1, data);
        let iov = sim.put(1, &[p.to_le_bytes(), (data.len() as u64).to_le_bytes()].concat());
        let mut m = vec![0u8; 64];
        m[..8].copy_from_slice(&dest.to_le_bytes());
        m[8..12].copy_from_slice(&(if dest != 0 { 16u32 } else { 0 }).to_le_bytes());
        m[16..24].copy_from_slice(&iov.to_le_bytes());
        m[24..32].copy_from_slice(&1u64.to_le_bytes());
        m
    };
    let msgs = [hdr(&mut sim, b"one", to_b), hdr(&mut sim, b"three", to_b)].concat();
    let vec = sim.put(1, &msgs);
    assert_eq!(sim.sys(1, Sys::Sendmmsg, &[a, vec, 2, 0]), 2);
    assert_eq!((sim.u32_at(1, vec + 56), sim.u32_at(1, vec + 120)), (3, 5));
    let empty = [0u8; 16];
    let rx = [hdr(&mut sim, &empty, from), hdr(&mut sim, &empty, 0), hdr(&mut sim, &empty, 0)].concat();
    let rvec = sim.put(1, &rx);
    assert_eq!(sim.sys(1, Sys::Recvmmsg, &[b, rvec, 3, 0, 0]), 2, "returns what is there");
    assert_eq!((sim.u32_at(1, rvec + 56), sim.u32_at(1, rvec + 120)), (3, 5));
    assert_eq!(sim.u32_at(1, rvec + 8), 16, "msg_namelen");
    // sendmsg with ancillary data is refused, not half done
    let mut with_control = hdr(&mut sim, b"x", to_b);
    with_control[40..48].copy_from_slice(&24u64.to_le_bytes());
    let m = sim.put(1, &with_control);
    assert_eq!(sim.sys(1, Sys::Sendmsg, &[a, m, 0]), err(Errno::EINVAL));
    // recvmsg: MSG_TRUNC in msg_flags when the buffer was too small
    assert_eq!(sim.sys(1, Sys::Sendto, &[a, ping, 4, 0, to_b, 16]), 4);
    let small = hdr(&mut sim, b"..", from);
    let m = sim.put(1, &small);
    assert_eq!(sim.sys(1, Sys::Recvmsg, &[b, m, 0]), 2);
    assert_eq!(sim.u32_at(1, m + 48), 0x20);
}

fn unix_sockets_by_path<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let l = sim.sys(1, Sys::Socket, &[abi::AF_UNIX, abi::SOCK_STREAM, 0]) as u64;
    let path = unix("/tmp/sock");
    let addr = sim.put(1, &path);
    assert_eq!(sim.sys(1, Sys::Bind, &[l, addr, path.len() as u64]), 0);
    assert_eq!(sim.sys(1, Sys::Bind, &[l, addr, path.len() as u64]), err(Errno::EINVAL), "already bound");
    let other = sim.sys(1, Sys::Socket, &[abi::AF_UNIX, abi::SOCK_STREAM, 0]) as u64;
    assert_eq!(sim.sys(1, Sys::Bind, &[other, addr, path.len() as u64]), err(Errno::EADDRINUSE));
    // the socket is a file of type socket
    let st = sim.alloc(1, 256);
    let p = sim.s(1, "/tmp/sock");
    assert_eq!(sim.sys(1, Sys::Newfstatat, &[AT, p, st, 0]), 0);
    assert_eq!(sim.u32_at(1, st + if F::ARCH == Arch::X86_64 { 24 } else { 16 }) & abi::S_IFMT, abi::S_IFSOCK);
    assert_eq!(sim.open(1, "/tmp/sock", 0, 0), err(Errno::ENXIO));
    // not listening yet: refused
    assert_eq!(sim.sys(1, Sys::Connect, &[other, addr, path.len() as u64]), err(Errno::ECONNREFUSED));
    assert_eq!(sim.sys(1, Sys::Listen, &[l, 4]), 0);
    assert_eq!(sim.sys(1, Sys::Connect, &[other, addr, path.len() as u64]), 0);
    let conn = sim.sys(1, Sys::Accept, &[l, 0, 0]);
    assert_eq!(sim.write(1, other as i64, b"over a path"), 11);
    assert_eq!(sim.read(1, conn, 64).unwrap(), b"over a path");
    assert_eq!(name(&mut sim, 1, Sys::Getsockname, l as i64).unwrap(), path);
    assert_eq!(name(&mut sim, 1, Sys::Getpeername, other as i64).unwrap(), path);
    // missing path, a path that is not a socket, a socket file whose socket is gone
    let missing = sim.put(1, &unix("/tmp/none"));
    let c = sim.sys(1, Sys::Socket, &[abi::AF_UNIX, abi::SOCK_STREAM, 0]) as u64;
    assert_eq!(sim.sys(1, Sys::Connect, &[c, missing, 11]), err(Errno::ENOENT));
    let file = sim.put(1, &unix("/etc/motd"));
    assert_eq!(sim.sys(1, Sys::Connect, &[c, file, 11]), err(Errno::ECONNREFUSED));
    sim.sys(1, Sys::Close, &[l]);
    assert_eq!(sim.sys(1, Sys::Connect, &[c, addr, path.len() as u64]), err(Errno::ECONNREFUSED));
    // datagrams by path, and an abstract name
    let (d1, d2) = (sim.sys(1, Sys::Socket, &[abi::AF_UNIX, abi::SOCK_DGRAM, 0]) as u64, sim.sys(1, Sys::Socket, &[abi::AF_UNIX, abi::SOCK_DGRAM, 0]) as u64);
    let dpath = unix("/tmp/dgram");
    let daddr = sim.put(1, &dpath);
    assert_eq!(sim.sys(1, Sys::Bind, &[d1, daddr, dpath.len() as u64]), 0);
    let hello = sim.put(1, b"hello");
    assert_eq!(sim.sys(1, Sys::Sendto, &[d2, hello, 5, 0, daddr, dpath.len() as u64]), 5);
    assert_eq!(sim.read(1, d1 as i64, 64).unwrap(), b"hello");
    assert_eq!(sim.sys(1, Sys::Sendto, &[d2, hello, 5, 0, addr, path.len() as u64]), err(Errno::ECONNREFUSED), "a stream socket's file");
    assert_eq!(sim.sys(1, Sys::Sendto, &[d2, hello, 5, 0, 0, 0]), err(Errno::ENOTCONN));
    assert_eq!(sim.sys(1, Sys::Connect, &[d2, daddr, dpath.len() as u64]), 0);
    assert_eq!(sim.write(1, d2 as i64, b"again"), 5);
    let abs = [1u8, 0, 0, b'n', b'a', b'm', b'e'];
    let aaddr = sim.put(1, &abs);
    let s = sim.sys(1, Sys::Socket, &[abi::AF_UNIX, abi::SOCK_STREAM, 0]) as u64;
    assert_eq!(sim.sys(1, Sys::Bind, &[s, aaddr, 7]), 0);
    assert_eq!(sim.sys(1, Sys::Listen, &[s, 1]), 0);
    assert_eq!(sim.sys(1, Sys::Connect, &[c, aaddr, 7]), 0);
    let unnamed = sim.put(1, &[1u8, 0]);
    assert_eq!(sim.sys(1, Sys::Bind, &[d2, unnamed, 2]), err(Errno::EINVAL));
    let v4addr = sim.put(1, &v4(1));
    assert_eq!(sim.sys(1, Sys::Bind, &[d2, v4addr, 16]), err(Errno::EAFNOSUPPORT));
    let inet = sim.sys(1, Sys::Socket, &[abi::AF_INET, abi::SOCK_DGRAM, 0]) as u64;
    assert_eq!(sim.sys(1, Sys::Bind, &[inet, daddr, dpath.len() as u64]), err(Errno::EAFNOSUPPORT));
}

fn socket_options<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let (l, _) = listener(&mut sim, 1);
    let s = sim.sys(1, Sys::Socket, &[abi::AF_INET6, abi::SOCK_STREAM, 0]) as u64;
    let (val, len) = (sim.alloc(1, 16), sim.alloc(1, 4));
    let get = |sim: &mut Sim<F>, fd: u64, level: u64, opt: u64| {
        sim.k.uwrite(1, len, &16u32.to_le_bytes()).unwrap();
        let r = sim.sys(1, Sys::Getsockopt, &[fd, level, opt, val, len]);
        if r < 0 { r } else { sim.u32_at(1, val) as i64 }
    };
    assert_eq!(get(&mut sim, s, 1, 3), abi::SOCK_STREAM as i64, "SO_TYPE");
    assert_eq!(get(&mut sim, s, 1, 39), abi::AF_INET6 as i64, "SO_DOMAIN");
    assert_eq!(get(&mut sim, s, 1, 38), 6, "SO_PROTOCOL");
    assert_eq!((get(&mut sim, s, 1, 30), get(&mut sim, l as u64, 1, 30)), (0, 1), "SO_ACCEPTCONN");
    assert_eq!(get(&mut sim, s, 1, 4), 0, "SO_ERROR");
    assert!(get(&mut sim, s, 1, 8) > 0, "SO_RCVBUF");
    // stored options read back what was set
    let one = sim.put(1, &1u32.to_le_bytes());
    for (level, opt) in [(1, 2), (1, 9), (6, 1), (41, 26)] {
        assert_eq!(get(&mut sim, s, level, opt), 0);
        assert_eq!(sim.sys(1, Sys::Setsockopt, &[s, level, opt, one, 4]), 0);
        assert_eq!(get(&mut sim, s, level, opt), 1, "{level}/{opt}");
    }
    // timeouts: validated
    let bad = sim.put(1, &[0u64.to_le_bytes(), 2_000_000u64.to_le_bytes()].concat());
    assert_eq!(sim.sys(1, Sys::Setsockopt, &[s, 1, 21, bad, 16]), err(Errno::ERANGE));
    assert_eq!(sim.sys(1, Sys::Setsockopt, &[s, 1, 21, bad, 4]), err(Errno::EINVAL));
    let ok = sim.put(1, &[1u64.to_le_bytes(), 0u64.to_le_bytes()].concat());
    assert_eq!(sim.sys(1, Sys::Setsockopt, &[s, 1, 21, ok, 16]), 0);
    // an accept with a receive timeout gives up
    assert_eq!(sim.sys(1, Sys::Setsockopt, &[l as u64, 1, 20, ok, 16]), 0);
    assert_eq!(sim.try_sys(1, Sys::Accept, &[l as u64, 0, 0]), None);
    sim.advance(1_000_000_000);
    assert_eq!(sim.woke(1), err(Errno::EAGAIN));
    // unknown options are refused and logged
    assert_eq!(sim.sys(1, Sys::Setsockopt, &[s, 0, 35, one, 4]), err(Errno::ENOPROTOOPT), "IP_ADD_MEMBERSHIP");
    assert_eq!(get(&mut sim, s, 6, 99), err(Errno::ENOPROTOOPT));
    assert_eq!(sim.sys(1, Sys::Setsockopt, &[s, 1, 2, one, 1000]), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::Setsockopt, &[1, 1, 2, one, 4]), err(Errno::ENOTSOCK));
    assert_eq!(sim.sys(1, Sys::Getsockname, &[s, 0, 0]), err(Errno::EFAULT));
    let log = sim.console();
    assert!(log.contains("unsupported: setsockopt level 0 option 35") && log.contains("unsupported: getsockopt level 6 option 99"), "{log}");
}

fn a_full_stream_buffer_holds_the_writer_back<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let sv = sim.alloc(1, 8);
    assert_eq!(sim.sys(1, Sys::Socketpair, &[abi::AF_UNIX, abi::SOCK_STREAM, 0, sv]), 0);
    let (a, b) = (sim.u32_at(1, sv) as u64, sim.u32_at(1, sv + 4) as u64);
    let reader = sim.thread(1, 0);
    let chunk = sim.alloc(1, 0x4000);
    let mut total = 0;
    while let Some(n) = sim.try_sys(1, Sys::Write, &[a, chunk, 0x4000]) {
        total += n;
    }
    assert_eq!(total as usize, crate::sock::STREAM_CAP);
    assert_eq!(sim.sys(reader, Sys::Read, &[b, chunk, 0x4000]), 0x4000);
    assert_eq!(sim.woke(1), 0x4000);
    // a send timeout ends the wait with EAGAIN
    let tv = sim.put(1, &[0u64.to_le_bytes(), 1000u64.to_le_bytes()].concat());
    assert_eq!(sim.sys(1, Sys::Setsockopt, &[a, 1, 21, tv, 16]), 0);
    assert_eq!(sim.try_sys(1, Sys::Write, &[a, chunk, 0x4000]), None);
    sim.advance(2_000_000);
    assert_eq!(sim.woke(1), err(Errno::EAGAIN));
    // MSG_WAITALL waits for the whole request
    let buf = sim.alloc(1, 16);
    let (c, d) = {
        assert_eq!(sim.sys(1, Sys::Socketpair, &[abi::AF_UNIX, abi::SOCK_STREAM, 0, sv]), 0);
        (sim.u32_at(1, sv) as u64, sim.u32_at(1, sv + 4) as u64)
    };
    assert_eq!(sim.write(reader, c as i64, b"12"), 2);
    assert_eq!(sim.try_sys(1, Sys::Recvfrom, &[d, buf, 4, 0x100, 0, 0]), None);
    assert_eq!(sim.write(reader, c as i64, b"34"), 2);
    assert_eq!(sim.woke(1), 4);
    assert_eq!(sim.get(1, buf, 4), b"1234");
}

both_arches!(tcp_over_loopback, socket_creation_rules, udp_datagrams, unix_sockets_by_path, socket_options, a_full_stream_buffer_holds_the_writer_back);
