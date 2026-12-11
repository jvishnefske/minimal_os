//! Socket calls: the glue between user memory, file descriptors, blocking
//! and the socket table in [`crate::sock`].

use alloc::format;
use alloc::vec::Vec;

use crate::abi::{self, AF_INET, AF_INET6, AF_UNIX, Packer};
use crate::errno::{Errno, KResult};
use crate::fs::Kind;
use crate::hal::Hal;
use crate::kernel::{Kernel, SysErr, SysResult};
use crate::sock::{Addr, DGRAM_MAX, Ty};
use crate::task::{FileKind, Pid, SigInfo};

const MSG_PEEK: u64 = 2;
const MSG_TRUNC: u64 = 0x20;
const MSG_DONTWAIT: u64 = 0x40;
const MSG_WAITALL: u64 = 0x100;
const MSG_NOSIGNAL: u64 = 0x4000;
/// More data follows: a hint for packet coalescing, which a byte queue
/// between two local sockets has no use for.
const MSG_MORE: u64 = 0x8000;
const MSG_WAITFORONE: u64 = 0x1_0000;
const MSG_CMSG_CLOEXEC: u64 = 0x4000_0000;

const SOL_SOCKET: u64 = 1;
const IPPROTO_IP: u64 = 0;
const IPPROTO_TCP: u64 = 6;
const IPPROTO_UDP: u64 = 17;
const IPPROTO_IPV6: u64 = 41;

const SO_TYPE: u64 = 3;
const SO_ERROR: u64 = 4;
const SO_RCVTIMEO: u64 = 20;
const SO_SNDTIMEO: u64 = 21;
const SO_ACCEPTCONN: u64 = 30;
const SO_PROTOCOL: u64 = 38;
const SO_DOMAIN: u64 = 39;
const IPV6_V6ONLY: u64 = 26;

/// Options that are stored and reported back but have nothing to change in
/// a network that is two queues in one machine's memory: there is no port
/// in a time-wait state to reuse (`SO_REUSEADDR`, `SO_REUSEPORT`), no
/// connection that can silently die (`SO_KEEPALIVE`), no broadcast address
/// (`SO_BROADCAST`), no kernel buffer to resize (`SO_SNDBUF`, `SO_RCVBUF`),
/// nothing left to send at close (`SO_LINGER`), no small-packet delay
/// (`TCP_NODELAY`), and no router to count hops (`IP_TTL`,
/// `IPV6_UNICAST_HOPS`).
const STORED_OPTIONS: [(u64, u64); 10] = [
    (SOL_SOCKET, 2),    // SO_REUSEADDR
    (SOL_SOCKET, 15),   // SO_REUSEPORT
    (SOL_SOCKET, 9),    // SO_KEEPALIVE
    (SOL_SOCKET, 6),    // SO_BROADCAST
    (SOL_SOCKET, 7),    // SO_SNDBUF
    (SOL_SOCKET, 8),    // SO_RCVBUF
    (SOL_SOCKET, 13),   // SO_LINGER
    (IPPROTO_TCP, 1),   // TCP_NODELAY
    (IPPROTO_IP, 2),    // IP_TTL
    (IPPROTO_IPV6, 16), // IPV6_UNICAST_HOPS
];

const SIOCGIFINDEX: u64 = 0x8933;

/// What a receive produced: the bytes, the sender (datagrams) and the full
/// length of a datagram that was cut short.
pub(crate) struct Received {
    pub data: Vec<u8>,
    pub from: Option<Vec<u8>>,
    pub full: usize,
}

/// The fields of a `struct msghdr` that matter here.
struct MsgHdr {
    /// `msg_name`: where the address is (or goes)
    name: u64,
    /// `msg_namelen`
    name_len: u32,
    /// `msg_iov`: the buffers
    iov: Vec<(u64, usize)>,
    /// `msg_controllen`
    control_len: u64,
}

impl<H: Hal> Kernel<H> {
    /// The open file and socket behind descriptor `fd`.
    fn sock_of(&self, tid: Pid, fd: i32) -> KResult<(usize, usize)> {
        let ofd = self.ofd_of(tid, fd)?;
        match self.ofds.get(ofd).map(|f| &f.kind) {
            Some(FileKind::Socket(s)) => Ok((ofd, *s)),
            _ => Err(Errno::ENOTSOCK),
        }
    }

    fn read_sockaddr(&mut self, tid: Pid, ptr: u64, len: u64) -> KResult<Vec<u8>> {
        if len > 128 {
            return Err(Errno::EINVAL);
        }
        self.uread(tid, ptr, len as usize)
    }

    /// Store a socket address the way `accept`, `getsockname` and
    /// `recvfrom` do: as much as fits, and the real length.
    fn write_sockaddr(&mut self, tid: Pid, ptr: u64, len_ptr: u64, name: &[u8]) -> KResult<()> {
        if ptr == 0 || len_ptr == 0 {
            return Ok(());
        }
        let room = self.uread_u32(tid, len_ptr)? as usize;
        self.uwrite(tid, ptr, &name[..name.len().min(room)])?;
        self.uwrite(tid, len_ptr, &(name.len() as u32).to_le_bytes())
    }

    /// The socket `addr` names for a sender of type `ty`. `Ok(None)`:
    /// nothing is bound there.
    fn sock_target(&mut self, tid: Pid, ty: Ty, addr: &Addr) -> KResult<Option<usize>> {
        match addr {
            Addr::Inet { local: false, .. } => Err(Errno::ENETUNREACH),
            Addr::Inet { .. } | Addr::Abstract(_) => Ok(self.socks.lookup(ty, addr)),
            Addr::Path(path) => {
                let ino = self.resolve_at(tid, abi::AT_FDCWD, path, true)?;
                match self.fs.get(ino)?.kind {
                    // the file may outlive its socket
                    Kind::Socket(id) => Ok(self.socks.get(id).ok().filter(|s| s.ty == ty).map(|_| id)),
                    _ => Err(Errno::ECONNREFUSED),
                }
            }
            Addr::Unnamed => Err(Errno::EINVAL),
        }
    }

    pub(crate) fn sys_socket(&mut self, tid: Pid, domain: u64, ty: u64, proto: u64) -> SysResult {
        if !matches!(domain, AF_UNIX | AF_INET | AF_INET6) {
            return Err(self.unsupported("socket address family", 0x7000 + domain, Errno::EAFNOSUPPORT));
        }
        let kind = match ty & 0xf {
            abi::SOCK_STREAM => Ty::Stream,
            abi::SOCK_DGRAM => Ty::Dgram,
            other => return Err(self.unsupported("socket type", 0x7100 + other, Errno::ESOCKTNOSUPPORT)),
        };
        if ty & !(0xf | abi::SOCK_NONBLOCK | abi::SOCK_CLOEXEC) != 0 {
            return Err(Errno::EINVAL.into());
        }
        let proto_ok = match (domain, kind) {
            (AF_UNIX, _) => proto == 0,
            (_, Ty::Stream) => proto == 0 || proto == IPPROTO_TCP,
            (_, Ty::Dgram) => proto == 0 || proto == IPPROTO_UDP,
        };
        if !proto_ok {
            return Err(Errno::EPROTONOSUPPORT.into());
        }
        let id = self.socks.create(domain, kind);
        self.install_socket(tid, id, ty)
    }

    /// Give socket `id` a descriptor; `flags` may hold `SOCK_NONBLOCK` and
    /// `SOCK_CLOEXEC`.
    fn install_socket(&mut self, tid: Pid, id: usize, flags: u64) -> SysResult {
        let status = abi::O_RDWR | if flags & abi::SOCK_NONBLOCK != 0 { abi::O_NONBLOCK } else { 0 };
        let ofd = self.new_ofd(FileKind::Socket(id), status, b"socket:".to_vec());
        match self.install_fd(tid, ofd, flags & abi::SOCK_CLOEXEC != 0, 0) {
            Ok(fd) => Ok(fd as u64),
            Err(e) => {
                self.release_ofd(ofd);
                Err(e.into())
            }
        }
    }

    pub(crate) fn sys_socketpair(&mut self, tid: Pid, domain: u64, ty: u64, proto: u64, out: u64) -> SysResult {
        if domain != AF_UNIX {
            return Err(Errno::EOPNOTSUPP.into());
        }
        let kind = match ty & 0xf {
            abi::SOCK_STREAM => Ty::Stream,
            abi::SOCK_DGRAM => Ty::Dgram,
            other => return Err(self.unsupported("socket type", 0x7100 + other, Errno::ESOCKTNOSUPPORT)),
        };
        if proto != 0 {
            return Err(Errno::EPROTONOSUPPORT.into());
        }
        // fail on a bad pointer before anything is created
        self.uwrite(tid, out, &[0; 8])?;
        let (a, b) = self.socks.pair(kind);
        let fa = self.install_socket(tid, a, ty)?;
        let fb = match self.install_socket(tid, b, ty) {
            Ok(fd) => fd,
            Err(e) => {
                self.sys_close(tid, fa as i32)?;
                return Err(e);
            }
        };
        self.uwrite(tid, out, &Packer::default().u32(fa as u32).u32(fb as u32).done())?;
        Ok(0)
    }

    pub(crate) fn sys_bind(&mut self, tid: Pid, fd: i32, addr: u64, len: u64) -> SysResult {
        let (_, id) = self.sock_of(tid, fd)?;
        let raw = self.read_sockaddr(tid, addr, len)?;
        let parsed = Addr::parse(&raw)?;
        match &parsed {
            Addr::Path(path) => {
                if self.socks.get(id)?.domain != AF_UNIX {
                    return Err(Errno::EAFNOSUPPORT.into());
                }
                if !self.socks.is_unbound(id) {
                    return Err(Errno::EINVAL.into());
                }
                let (parent, name, _) = self.parent_at(tid, abi::AT_FDCWD, path)?;
                let umask = self.proc_of(tid)?.umask;
                self.fs.mknod(parent, &name, 0o777 & !umask, Kind::Socket(id)).map_err(|e| if e == Errno::EEXIST { Errno::EADDRINUSE } else { e })?;
                self.socks.set_path_name(id, &raw)?;
            }
            // binding an unnamed address asks for an automatic abstract
            // name, which nothing here needs
            Addr::Unnamed => return Err(self.unsupported("autobind of an AF_UNIX socket", 0x7200, Errno::EINVAL)),
            _ => self.socks.bind(id, &parsed, &raw)?,
        }
        Ok(0)
    }

    pub(crate) fn sys_listen(&mut self, tid: Pid, fd: i32, backlog: u64) -> SysResult {
        let (_, id) = self.sock_of(tid, fd)?;
        self.socks.listen(id, (backlog as i32).clamp(0, 4096) as usize)?;
        Ok(0)
    }

    pub(crate) fn sys_accept(&mut self, tid: Pid, fd: i32, addr: u64, len_ptr: u64, flags: u64) -> SysResult {
        let (ofd, id) = self.sock_of(tid, fd)?;
        if flags & !(abi::SOCK_NONBLOCK | abi::SOCK_CLOEXEC) != 0 {
            return Err(Errno::EINVAL.into());
        }
        let deadline = self.deadline(tid, self.socks.get(id)?.rcv_timeo);
        let Some(conn) = self.socks.accept(id)? else {
            let nonblock = self.ofds.get(ofd).is_some_and(|f| f.nonblock());
            return if nonblock || self.expired(deadline) { Err(Errno::EAGAIN.into()) } else { self.block(deadline) };
        };
        let name = self.socks.peer_name(conn)?;
        let new_fd = match self.install_socket(tid, conn, flags) {
            Ok(fd) => fd,
            Err(e) => {
                self.socks.close(conn);
                return Err(e);
            }
        };
        // room in the queue: a connector may be waiting for it
        self.generation += 1;
        if let Err(e) = self.write_sockaddr(tid, addr, len_ptr, &name) {
            self.sys_close(tid, new_fd as i32)?;
            return Err(e.into());
        }
        Ok(new_fd)
    }

    pub(crate) fn sys_connect(&mut self, tid: Pid, fd: i32, addr: u64, len: u64) -> SysResult {
        let (ofd, id) = self.sock_of(tid, fd)?;
        let raw = self.read_sockaddr(tid, addr, len)?;
        let (ty, domain) = {
            let s = self.socks.get(id)?;
            (s.ty, s.domain)
        };
        // AF_UNSPEC dissolves a datagram socket's association
        if ty == Ty::Dgram && raw.len() >= 2 && raw[..2] == [0, 0] {
            self.socks.connect_dgram(id, None)?;
            return Ok(0);
        }
        let parsed = Addr::parse(&raw)?;
        let family_ok = match &parsed {
            Addr::Inet { v6, .. } => domain == if *v6 { AF_INET6 } else { AF_INET },
            _ => domain == AF_UNIX,
        };
        if !family_ok {
            return Err(Errno::EAFNOSUPPORT.into());
        }
        if ty == Ty::Dgram {
            // the destination is only checked for reachability, as with UDP
            if matches!(parsed, Addr::Inet { local: false, .. }) {
                return Err(Errno::ENETUNREACH.into());
            }
            if matches!(parsed, Addr::Path(_)) {
                self.sock_target(tid, ty, &parsed)?.ok_or(Errno::ECONNREFUSED)?;
            }
            self.socks.connect_dgram(id, Some((parsed, raw)))?;
            return Ok(0);
        }
        let listener = self.sock_target(tid, ty, &parsed)?.ok_or(Errno::ECONNREFUSED)?;
        if !self.socks.connect_stream(id, listener, &raw)? {
            // the listener's queue is full
            let nonblock = self.ofds.get(ofd).is_some_and(|f| f.nonblock());
            return if nonblock { Err(Errno::EAGAIN.into()) } else { self.block(None) };
        }
        self.generation += 1;
        Ok(0)
    }

    /// Send `data` on socket `id` (open file `ofd`), to `dest` if given.
    pub(crate) fn sock_send(&mut self, tid: Pid, ofd: usize, id: usize, data: &[u8], dest: Option<&[u8]>, flags: u64) -> Result<usize, SysErr> {
        if flags & !(MSG_DONTWAIT | MSG_NOSIGNAL | MSG_MORE) != 0 {
            return Err(self.unsupported("send flags", 0x7300 + (flags & 0xff), Errno::EOPNOTSUPP));
        }
        let nonblock = flags & MSG_DONTWAIT != 0 || self.ofds.get(ofd).is_some_and(|f| f.nonblock());
        let (ty, domain, timeo) = {
            let s = self.socks.get(id)?;
            (s.ty, s.domain, s.snd_timeo)
        };
        let deadline = self.deadline(tid, timeo);
        let wait = |k: &Self| if nonblock || k.expired(deadline) { Err(Errno::EAGAIN.into()) } else { k.block(deadline) };
        if ty == Ty::Stream {
            return match self.socks.send_stream(id, data) {
                Ok(Some(n)) => {
                    self.generation += 1;
                    Ok(n)
                }
                Ok(None) => wait(self),
                Err(e) => {
                    if e == Errno::EPIPE && flags & MSG_NOSIGNAL == 0 {
                        self.send_thread_signal(tid, abi::SIGPIPE, SigInfo::default());
                    }
                    Err(e.into())
                }
            };
        }
        if data.len() > DGRAM_MAX {
            return Err(Errno::EMSGSIZE.into());
        }
        // an earlier datagram that nobody received is reported now
        if let Some(e) = self.socks.get_mut(id)?.err.take() {
            return Err(e.into());
        }
        let explicit = match dest {
            Some(raw) if !raw.is_empty() => Some(Addr::parse(raw)?),
            _ => None,
        };
        let connected = explicit.is_none();
        let target = match explicit.or_else(|| self.socks.dgram_dest(id)) {
            Some(addr) => self.sock_target(tid, ty, &addr)?,
            // no address: the other end of a socketpair, if this is one
            None => match self.socks.dgram_peer(id) {
                Ok(peer) => Some(peer),
                Err(Errno::ENOTCONN) if domain != AF_UNIX => return Err(Errno::EDESTADDRREQ.into()),
                Err(e) => return Err(e.into()),
            },
        };
        let Some(target) = target else {
            if domain == AF_UNIX {
                return Err(Errno::ECONNREFUSED.into());
            }
            // UDP to a port nobody is bound to: the datagram is gone, and a
            // connected sender learns of the refusal on its next call
            if connected {
                self.socks.get_mut(id)?.err = Some(Errno::ECONNREFUSED);
                self.generation += 1;
            }
            return Ok(data.len());
        };
        match self.socks.deliver(id, target, data)? {
            true => {
                self.generation += 1;
                Ok(data.len())
            }
            // a full queue drops UDP datagrams and holds back AF_UNIX senders
            false if domain == AF_UNIX => wait(self),
            false => Ok(data.len()),
        }
    }

    /// Receive up to `max` bytes from socket `id` (open file `ofd`).
    pub(crate) fn sock_recv(&mut self, tid: Pid, ofd: usize, id: usize, max: usize, flags: u64) -> Result<Received, SysErr> {
        if flags & !(MSG_PEEK | MSG_TRUNC | MSG_DONTWAIT | MSG_WAITALL | MSG_NOSIGNAL | MSG_WAITFORONE | MSG_CMSG_CLOEXEC) != 0 {
            return Err(self.unsupported("receive flags", 0x7400 + (flags & 0xff), Errno::EOPNOTSUPP));
        }
        let nonblock = flags & MSG_DONTWAIT != 0 || self.ofds.get(ofd).is_some_and(|f| f.nonblock());
        let (ty, timeo) = {
            let s = self.socks.get(id)?;
            (s.ty, s.rcv_timeo)
        };
        let deadline = self.deadline(tid, timeo);
        let peek = flags & MSG_PEEK != 0;
        let got = if ty == Ty::Stream {
            self.socks.recv_stream(id, max, peek, flags & MSG_WAITALL != 0 && !nonblock)?.map(|data| Received { full: data.len(), data, from: None })
        } else {
            self.socks.recv_dgram(id, max, peek)?.map(|d| Received { data: d.data, from: Some(d.from), full: d.full })
        };
        match got {
            Some(r) => {
                if !peek {
                    // room for a writer that was waiting
                    self.generation += 1;
                }
                Ok(r)
            }
            None if nonblock || self.expired(deadline) => Err(Errno::EAGAIN.into()),
            None => self.block(deadline),
        }
    }

    pub(crate) fn sys_sendto(&mut self, tid: Pid, fd: i32, buf: u64, len: u64, flags: u64, (addr, addr_len): (u64, u64)) -> SysResult {
        let (ofd, id) = self.sock_of(tid, fd)?;
        let data = self.uread(tid, buf, (len as usize).min(super::IO_MAX))?;
        let dest = if addr == 0 { None } else { Some(self.read_sockaddr(tid, addr, addr_len)?) };
        Ok(self.sock_send(tid, ofd, id, &data, dest.as_deref(), flags)? as u64)
    }

    pub(crate) fn sys_recvfrom(&mut self, tid: Pid, fd: i32, buf: u64, len: u64, flags: u64, (addr, len_ptr): (u64, u64)) -> SysResult {
        let (ofd, id) = self.sock_of(tid, fd)?;
        let len = (len as usize).min(super::IO_MAX);
        // fail on a bad buffer before any data is consumed
        if len > 0 {
            let probe = self.uread(tid, buf, 1)?;
            self.uwrite(tid, buf, &probe)?;
        }
        let r = self.sock_recv(tid, ofd, id, len, flags)?;
        self.uwrite(tid, buf, &r.data)?;
        if let Some(from) = &r.from {
            self.write_sockaddr(tid, addr, len_ptr, from)?;
        }
        Ok(if flags & MSG_TRUNC != 0 { r.full } else { r.data.len() } as u64)
    }

    /// Read the `struct msghdr` at `msg`.
    fn msghdr(&mut self, tid: Pid, msg: u64) -> KResult<MsgHdr> {
        let raw = self.uread(tid, msg, 56)?;
        let q = |o: usize| u64::from_le_bytes(raw[o..o + 8].try_into().unwrap_or([0; 8]));
        let iov = self.iovecs(tid, q(16), q(24))?;
        Ok(MsgHdr { name: q(0), name_len: q(8) as u32, iov, control_len: q(40) })
    }

    /// `sendmsg` on the message header at `msg`; returns the bytes sent.
    fn send_one(&mut self, tid: Pid, ofd: usize, id: usize, msg: u64, flags: u64) -> Result<usize, SysErr> {
        let MsgHdr { name, name_len, iov, control_len } = self.msghdr(tid, msg)?;
        if control_len != 0 {
            // ancillary data (passing descriptors or credentials)
            return Err(self.unsupported("sendmsg with control messages", 0x7500, Errno::EINVAL));
        }
        let mut data = Vec::new();
        for (ptr, len) in iov {
            data.extend(self.uread(tid, ptr, len.min(super::IO_MAX - data.len()))?);
        }
        let dest = if name == 0 { None } else { Some(self.read_sockaddr(tid, name, name_len as u64)?) };
        self.sock_send(tid, ofd, id, &data, dest.as_deref(), flags)
    }

    /// `recvmsg` into the message header at `msg`; returns the byte count.
    fn recv_one(&mut self, tid: Pid, ofd: usize, id: usize, msg: u64, flags: u64) -> Result<usize, SysErr> {
        let MsgHdr { name, iov, .. } = self.msghdr(tid, msg)?;
        let room: usize = iov.iter().map(|v| v.1).sum::<usize>().min(super::IO_MAX);
        for (ptr, len) in &iov {
            if *len > 0 {
                let probe = self.uread(tid, *ptr, 1)?;
                self.uwrite(tid, *ptr, &probe)?;
            }
        }
        let r = self.sock_recv(tid, ofd, id, room, flags)?;
        let mut rest = &r.data[..];
        for (ptr, len) in iov {
            let n = len.min(rest.len());
            self.uwrite(tid, ptr, &rest[..n])?;
            rest = &rest[n..];
        }
        // msg_namelen, msg_controllen (no ancillary data is ever delivered), msg_flags
        let from = r.from.unwrap_or_default();
        if name != 0 {
            let cap = self.uread_u32(tid, msg + 8)? as usize;
            self.uwrite(tid, name, &from[..from.len().min(cap)])?;
        }
        self.uwrite(tid, msg + 8, &(if name != 0 { from.len() as u32 } else { 0 }).to_le_bytes())?;
        self.uwrite(tid, msg + 40, &0u64.to_le_bytes())?;
        let out_flags = if r.full > r.data.len() { MSG_TRUNC as u32 } else { 0 };
        self.uwrite(tid, msg + 48, &out_flags.to_le_bytes())?;
        Ok(if flags & MSG_TRUNC != 0 { r.full } else { r.data.len() })
    }

    pub(crate) fn sys_sendmsg(&mut self, tid: Pid, fd: i32, msg: u64, flags: u64) -> SysResult {
        let (ofd, id) = self.sock_of(tid, fd)?;
        Ok(self.send_one(tid, ofd, id, msg, flags)? as u64)
    }

    pub(crate) fn sys_recvmsg(&mut self, tid: Pid, fd: i32, msg: u64, flags: u64) -> SysResult {
        let (ofd, id) = self.sock_of(tid, fd)?;
        Ok(self.recv_one(tid, ofd, id, msg, flags)? as u64)
    }

    /// `sendmmsg`/`recvmmsg`: `vec` is an array of `struct mmsghdr` (a
    /// message header and its byte count, 64 bytes). The first message may
    /// wait; the call then returns as soon as the next one would have to
    /// (Linux's `recvmmsg` without `MSG_WAITFORONE` would keep waiting for
    /// all of them: a blocked call here restarts from the first message, so
    /// it cannot wait in the middle).
    pub(crate) fn sys_mmsg(&mut self, tid: Pid, fd: i32, vec: u64, count: u64, flags: u64, send: bool) -> SysResult {
        let (ofd, id) = self.sock_of(tid, fd)?;
        let mut done = 0u64;
        for i in 0..count.min(1024) {
            let msg = vec + i * 64;
            let step_flags = if done == 0 { flags } else { flags | MSG_DONTWAIT };
            let r = if send { self.send_one(tid, ofd, id, msg, step_flags) } else { self.recv_one(tid, ofd, id, msg, step_flags) };
            match r {
                Ok(n) => {
                    self.uwrite(tid, msg + 56, &(n as u32).to_le_bytes())?;
                    done += 1;
                }
                Err(e) if done == 0 => return Err(e),
                Err(_) => break,
            }
        }
        Ok(done)
    }

    pub(crate) fn sys_shutdown(&mut self, tid: Pid, fd: i32, how: u64) -> SysResult {
        let (_, id) = self.sock_of(tid, fd)?;
        self.socks.shutdown(id, how)?;
        self.generation += 1;
        Ok(0)
    }

    pub(crate) fn sys_getsockname(&mut self, tid: Pid, fd: i32, addr: u64, len_ptr: u64, peer: bool) -> SysResult {
        let (_, id) = self.sock_of(tid, fd)?;
        let name = if peer { self.socks.peer_name(id)? } else { self.socks.local_name(id)? };
        if addr == 0 || len_ptr == 0 {
            return Err(Errno::EFAULT.into());
        }
        self.write_sockaddr(tid, addr, len_ptr, &name)?;
        Ok(0)
    }

    /// A `struct timeval` option value as nanoseconds (`None`: no timeout).
    fn timeval_ns(value: &[u8]) -> KResult<Option<u64>> {
        let v = value.get(..16).ok_or(Errno::EINVAL)?;
        let sec = i64::from_le_bytes(v[..8].try_into().map_err(|_| Errno::EINVAL)?);
        let usec = i64::from_le_bytes(v[8..].try_into().map_err(|_| Errno::EINVAL)?);
        if sec < 0 || !(0..1_000_000).contains(&usec) {
            return Err(Errno::ERANGE);
        }
        let ns = (sec as u64).saturating_mul(1_000_000_000).saturating_add(usec as u64 * 1000);
        Ok((ns != 0).then_some(ns))
    }

    pub(crate) fn sys_setsockopt(&mut self, tid: Pid, fd: i32, level: u64, name: u64, value: u64, len: u64) -> SysResult {
        let (_, id) = self.sock_of(tid, fd)?;
        if len > 256 {
            return Err(Errno::EINVAL.into());
        }
        let bytes = self.uread(tid, value, len as usize)?;
        let s = self.socks.get_mut(id)?;
        match (level, name) {
            (SOL_SOCKET, SO_RCVTIMEO) => s.rcv_timeo = Self::timeval_ns(&bytes)?,
            (SOL_SOCKET, SO_SNDTIMEO) => s.snd_timeo = Self::timeval_ns(&bytes)?,
            (IPPROTO_IPV6, IPV6_V6ONLY) if s.domain == AF_INET6 => s.v6only = bytes.first().is_some_and(|&b| b != 0),
            // see STORED_OPTIONS for why storing these is all there is to do
            key if STORED_OPTIONS.contains(&key) => {
                s.opts.insert(key, bytes);
            }
            _ => {
                let what = format!("setsockopt level {level} option {name}");
                return Err(self.unsupported(&what, 0x7600 + (level << 8 | name) % 0x900, Errno::ENOPROTOOPT));
            }
        }
        Ok(0)
    }

    pub(crate) fn sys_getsockopt(&mut self, tid: Pid, fd: i32, level: u64, name: u64, value: u64, len_ptr: u64) -> SysResult {
        let (_, id) = self.sock_of(tid, fd)?;
        let room = self.uread_u32(tid, len_ptr)? as usize;
        let listening = self.socks.is_listening(id);
        let s = self.socks.get_mut(id)?;
        let int = |v: u32| v.to_le_bytes().to_vec();
        let timeval = |t: Option<u64>| {
            let ns = t.unwrap_or(0);
            Packer::default().u64(ns / 1_000_000_000).u64(ns % 1_000_000_000 / 1000).done()
        };
        let out = match (level, name) {
            (SOL_SOCKET, SO_ERROR) => int(s.err.take().map_or(0, |e| e.0 as u32)),
            (SOL_SOCKET, SO_TYPE) => int(if s.ty == Ty::Stream { abi::SOCK_STREAM } else { abi::SOCK_DGRAM } as u32),
            (SOL_SOCKET, SO_DOMAIN) => int(s.domain as u32),
            (SOL_SOCKET, SO_PROTOCOL) => int(match (s.domain, s.ty) {
                (AF_UNIX, _) => 0,
                (_, Ty::Stream) => IPPROTO_TCP as u32,
                (_, Ty::Dgram) => IPPROTO_UDP as u32,
            }),
            (SOL_SOCKET, SO_ACCEPTCONN) => int(listening as u32),
            (SOL_SOCKET, SO_RCVTIMEO) => timeval(s.rcv_timeo),
            (SOL_SOCKET, SO_SNDTIMEO) => timeval(s.snd_timeo),
            (IPPROTO_IPV6, IPV6_V6ONLY) if s.domain == AF_INET6 => int(s.v6only as u32),
            // buffer sizes read back as the fixed capacity unless one was set
            (SOL_SOCKET, 7 | 8) if !s.opts.contains_key(&(level, name)) => int(crate::sock::STREAM_CAP as u32),
            key if STORED_OPTIONS.contains(&key) => s.opts.get(&key).cloned().unwrap_or_else(|| int(0)),
            _ => {
                let what = format!("getsockopt level {level} option {name}");
                return Err(self.unsupported(&what, 0x7f00 + (level << 8 | name) % 0x100, Errno::ENOPROTOOPT));
            }
        };
        let n = out.len().min(room);
        self.uwrite(tid, value, &out[..n])?;
        self.uwrite(tid, len_ptr, &(n as u32).to_le_bytes())?;
        Ok(0)
    }

    /// `ioctl` on a socket.
    pub(crate) fn sock_ioctl(&mut self, tid: Pid, id: usize, req: u64, arg: u64) -> SysResult {
        match req {
            abi::FIONREAD => {
                let n = self.socks.readable_bytes(id) as u32;
                self.uwrite(tid, arg, &n.to_le_bytes())?;
                Ok(0)
            }
            // struct ifreq: the name (16 bytes), then the index. The one
            // interface is the loopback, index 1.
            SIOCGIFINDEX => {
                let name = self.uread(tid, arg, 16)?;
                if name.split(|&b| b == 0).next() != Some(b"lo") {
                    return Err(Errno::ENODEV.into());
                }
                self.uwrite(tid, arg + 16, &1u32.to_le_bytes())?;
                Ok(0)
            }
            _ => Err(self.unsupported("socket ioctl", 0x2000 + req, Errno::ENOTTY)),
        }
    }
}
