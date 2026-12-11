//! Sockets on a machine with one network interface: loopback.
//!
//! `AF_INET`/`AF_INET6` stream and datagram sockets work between programs on
//! this machine (127.0.0.0/8, `::1`, and the wildcard addresses); anything
//! else is unreachable. `AF_UNIX` stream and datagram sockets work by path,
//! abstract name or `socketpair`. There is no packet layer underneath: a
//! stream is a pair of byte queues, a datagram is moved to the receiver's
//! queue.
//!
//! This module is the socket table and its state machine; user memory, file
//! descriptors, blocking and timeouts are the syscall layer's business
//! (`syscall/net.rs`).

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;

use crate::abi::{AF_INET, AF_INET6, AF_UNIX, POLLERR, POLLHUP, POLLIN, POLLOUT, POLLRDHUP};
use crate::errno::{Errno, KResult};

/// Bytes a stream socket buffers before its writer waits.
pub const STREAM_CAP: usize = 256 * 1024;
/// Bytes of datagrams a socket queues before further ones are dropped
/// (`AF_INET`) or their sender waits (`AF_UNIX`).
pub const DGRAM_CAP: usize = 256 * 1024;
/// The largest datagram.
pub const DGRAM_MAX: usize = 65507;
/// First port handed out to sockets that did not choose one.
const EPHEMERAL: u16 = 49152;

/// Socket type.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Ty {
    /// `SOCK_STREAM`
    Stream,
    /// `SOCK_DGRAM`
    Dgram,
}

/// A parsed `sockaddr`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Addr {
    /// `AF_INET` or `AF_INET6`.
    Inet {
        /// an `AF_INET6` address
        v6: bool,
        /// the port, host byte order
        port: u16,
        /// the address is this machine's loopback (or the wildcard)
        local: bool,
        /// the address is the wildcard (`0.0.0.0`, `::`)
        any: bool,
        /// an IPv4 address, possibly written as `::ffff:a.b.c.d`
        v4: bool,
    },
    /// `AF_UNIX` with a filesystem path.
    Path(Vec<u8>),
    /// `AF_UNIX` with an abstract name (the bytes after the leading NUL).
    Abstract(Vec<u8>),
    /// `AF_UNIX` with no name (an unbound socket's address).
    Unnamed,
}

impl Addr {
    /// Parse the `sockaddr` bytes a program passed.
    pub fn parse(raw: &[u8]) -> KResult<Addr> {
        let family = u16::from_le_bytes(raw.get(..2).ok_or(Errno::EINVAL)?.try_into().map_err(|_| Errno::EINVAL)?) as u64;
        match family {
            AF_INET => {
                let b = raw.get(..8).ok_or(Errno::EINVAL)?;
                let ip = &b[4..8];
                let any = ip == [0; 4];
                Ok(Addr::Inet { v6: false, port: u16::from_be_bytes([b[2], b[3]]), local: any || ip[0] == 127, any, v4: true })
            }
            AF_INET6 => {
                let b = raw.get(..24).ok_or(Errno::EINVAL)?;
                let ip = &b[8..24];
                let mapped = ip[..10] == [0; 10] && ip[10..12] == [0xff, 0xff];
                let any = ip == [0; 16] || (mapped && ip[12..] == [0; 4]);
                let loopback = (ip[..15] == [0; 15] && ip[15] == 1) || (mapped && ip[12] == 127);
                Ok(Addr::Inet { v6: true, port: u16::from_be_bytes([b[2], b[3]]), local: any || loopback, any, v4: mapped })
            }
            AF_UNIX => {
                let name = &raw[2..];
                match name.first() {
                    None => Ok(Addr::Unnamed),
                    Some(0) => Ok(Addr::Abstract(name[1..].to_vec())),
                    Some(_) => {
                        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
                        Ok(Addr::Path(name[..end].to_vec()))
                    }
                }
            }
            _ => Err(Errno::EAFNOSUPPORT),
        }
    }
}

/// The `sockaddr` of an unbound socket of `domain`.
pub fn unbound_name(domain: u64) -> Vec<u8> {
    let len = match domain {
        AF_INET => 16,
        AF_INET6 => 28,
        _ => 2,
    };
    let mut v = alloc::vec![0u8; len];
    v[..2].copy_from_slice(&(domain as u16).to_le_bytes());
    v
}

/// A loopback `sockaddr` of `domain` with `port`.
fn loopback_name(domain: u64, port: u16) -> Vec<u8> {
    let mut v = unbound_name(domain);
    v[2..4].copy_from_slice(&port.to_be_bytes());
    if domain == AF_INET {
        v[4..8].copy_from_slice(&[127, 0, 0, 1]);
    } else {
        v[23] = 1;
    }
    v
}

/// A received datagram.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Datagram {
    /// the sender's address, as `sockaddr` bytes
    pub from: Vec<u8>,
    /// the payload, cut to the size asked for
    pub data: Vec<u8>,
    /// the payload's full length
    pub full: usize,
}

/// What a socket is doing.
#[derive(Debug, PartialEq, Eq)]
enum State {
    /// neither listening nor connected
    Fresh,
    /// a listening stream socket: connections waiting to be accepted
    Listening { backlog: usize, queue: VecDeque<usize> },
    /// connected to socket `peer` (`None` once the peer is gone)
    Connected { peer: Option<usize> },
}

/// One socket.
#[derive(Debug)]
pub struct Socket {
    /// address family
    pub domain: u64,
    /// stream or datagram
    pub ty: Ty,
    state: State,
    /// the bound address, as `sockaddr` bytes
    local: Option<Vec<u8>>,
    /// the port table key, for `AF_INET`/`AF_INET6`
    port_key: Option<(Ty, bool, u16)>,
    /// bound to the wildcard address
    any: bool,
    /// the abstract name, for `AF_UNIX`
    abstract_name: Option<Vec<u8>>,
    /// the connected peer's address, as `sockaddr` bytes
    remote: Option<Vec<u8>>,
    /// a datagram socket's default destination
    dest: Option<Addr>,
    /// received stream bytes
    rx: VecDeque<u8>,
    /// received datagrams: sender address, payload
    dgrams: VecDeque<(Vec<u8>, Vec<u8>)>,
    dgram_bytes: usize,
    /// no more data will arrive (the peer closed or shut down its sending side)
    eof: bool,
    /// this side will send no more (`shutdown(SHUT_WR)`)
    wr_shut: bool,
    /// this side will read no more (`shutdown(SHUT_RD)`)
    rd_shut: bool,
    /// a pending error, reported once (`SO_ERROR`)
    pub err: Option<Errno>,
    /// `SO_RCVTIMEO`, nanoseconds
    pub rcv_timeo: Option<u64>,
    /// `SO_SNDTIMEO`, nanoseconds
    pub snd_timeo: Option<u64>,
    /// `IPV6_V6ONLY`
    pub v6only: bool,
    /// option values that are stored and reported but change nothing here:
    /// `(level, name)` to the bytes set
    pub opts: BTreeMap<(u64, u64), Vec<u8>>,
}

/// The socket table.
#[derive(Default)]
pub struct Sockets {
    socks: BTreeMap<usize, Socket>,
    next: usize,
    ports: BTreeMap<(Ty, bool, u16), usize>,
    abstract_names: BTreeMap<Vec<u8>, usize>,
    next_port: u16,
}

impl Sockets {
    /// A new, unbound socket. Ids are never reused, so a stale reference
    /// (a socket file left behind in the filesystem) can never name a
    /// different socket.
    pub fn create(&mut self, domain: u64, ty: Ty) -> usize {
        self.next += 1;
        self.socks.insert(
            self.next,
            Socket {
                domain,
                ty,
                state: State::Fresh,
                local: None,
                port_key: None,
                any: false,
                abstract_name: None,
                remote: None,
                dest: None,
                rx: VecDeque::new(),
                dgrams: VecDeque::new(),
                dgram_bytes: 0,
                eof: false,
                wr_shut: false,
                rd_shut: false,
                err: None,
                rcv_timeo: None,
                snd_timeo: None,
                v6only: false,
                opts: BTreeMap::new(),
            },
        );
        self.next
    }

    /// Socket `id`.
    pub fn get(&self, id: usize) -> KResult<&Socket> {
        self.socks.get(&id).ok_or(Errno::EBADF)
    }

    /// Socket `id`, mutably.
    pub fn get_mut(&mut self, id: usize) -> KResult<&mut Socket> {
        self.socks.get_mut(&id).ok_or(Errno::EBADF)
    }

    /// Two `AF_UNIX` sockets connected to each other.
    pub fn pair(&mut self, ty: Ty) -> (usize, usize) {
        let (a, b) = (self.create(AF_UNIX, ty), self.create(AF_UNIX, ty));
        for (x, y) in [(a, b), (b, a)] {
            if let Some(s) = self.socks.get_mut(&x) {
                s.state = State::Connected { peer: Some(y) };
                s.remote = Some(unbound_name(AF_UNIX));
            }
        }
        (a, b)
    }

    fn ephemeral(&mut self, ty: Ty, v6: bool) -> KResult<u16> {
        for _ in 0..=(u16::MAX - EPHEMERAL) {
            let port = EPHEMERAL + self.next_port;
            self.next_port = (self.next_port + 1) % (u16::MAX - EPHEMERAL);
            if !self.ports.contains_key(&(ty, v6, port)) {
                return Ok(port);
            }
        }
        Err(Errno::EADDRINUSE)
    }

    /// Bind socket `id` to an `AF_INET`/`AF_INET6` or abstract address
    /// (`raw` is the `sockaddr` as passed). Port 0 picks a free port.
    pub fn bind(&mut self, id: usize, addr: &Addr, raw: &[u8]) -> KResult<()> {
        let s = self.get(id)?;
        if s.local.is_some() {
            return Err(Errno::EINVAL);
        }
        let ty = s.ty;
        match addr {
            Addr::Inet { v6, port, local, any, .. } => {
                if (*v6, s.domain) != (false, AF_INET) && (*v6, s.domain) != (true, AF_INET6) {
                    return Err(Errno::EAFNOSUPPORT);
                }
                if !local {
                    return Err(Errno::EADDRNOTAVAIL);
                }
                let port = if *port == 0 { self.ephemeral(ty, *v6)? } else { *port };
                if self.ports.contains_key(&(ty, *v6, port)) {
                    return Err(Errno::EADDRINUSE);
                }
                self.ports.insert((ty, *v6, port), id);
                let mut name = raw[..if *v6 { 28.min(raw.len()) } else { 16.min(raw.len()) }].to_vec();
                name.resize(if *v6 { 28 } else { 16 }, 0);
                name[2..4].copy_from_slice(&port.to_be_bytes());
                let s = self.get_mut(id)?;
                s.local = Some(name);
                s.port_key = Some((ty, *v6, port));
                s.any = *any;
                Ok(())
            }
            Addr::Abstract(name) => {
                if s.domain != AF_UNIX {
                    return Err(Errno::EAFNOSUPPORT);
                }
                if self.abstract_names.contains_key(name) {
                    return Err(Errno::EADDRINUSE);
                }
                self.abstract_names.insert(name.clone(), id);
                let s = self.get_mut(id)?;
                s.local = Some(raw.to_vec());
                s.abstract_name = Some(name.clone());
                Ok(())
            }
            // a path is bound by the caller, which owns the filesystem
            Addr::Path(_) | Addr::Unnamed => Err(Errno::EINVAL),
        }
    }

    /// Record that socket `id` is bound to the filesystem path in `raw`
    /// (the caller created the socket file).
    pub fn set_path_name(&mut self, id: usize, raw: &[u8]) -> KResult<()> {
        let s = self.get_mut(id)?;
        if s.local.is_some() {
            return Err(Errno::EINVAL);
        }
        s.local = Some(raw.to_vec());
        Ok(())
    }

    /// True if socket `id` has no address yet.
    pub fn is_unbound(&self, id: usize) -> bool {
        self.socks.get(&id).is_some_and(|s| s.local.is_none())
    }

    /// The socket of type `ty` that `addr` names, if one is bound there.
    /// Path addresses are looked up by the caller in the filesystem.
    pub fn lookup(&self, ty: Ty, addr: &Addr) -> Option<usize> {
        match addr {
            Addr::Inet { v6, port, v4, .. } => {
                if *v4 {
                    // an IPv4 destination: an IPv4 socket, or an IPv6 one
                    // bound to the wildcard without IPV6_V6ONLY
                    self.ports.get(&(ty, false, *port)).copied().or_else(|| {
                        let id = *self.ports.get(&(ty, true, *port))?;
                        let s = self.socks.get(&id)?;
                        (s.any && !s.v6only).then_some(id)
                    })
                } else {
                    let _ = v6;
                    self.ports.get(&(ty, true, *port)).copied()
                }
            }
            Addr::Abstract(name) => self.abstract_names.get(name).copied().filter(|id| self.socks.get(id).is_some_and(|s| s.ty == ty)),
            Addr::Path(_) | Addr::Unnamed => None,
        }
    }

    /// Start listening.
    pub fn listen(&mut self, id: usize, backlog: usize) -> KResult<()> {
        let s = self.get_mut(id)?;
        if s.ty != Ty::Stream {
            return Err(Errno::EOPNOTSUPP);
        }
        match &mut s.state {
            State::Listening { backlog: b, .. } => *b = backlog,
            State::Fresh if s.local.is_some() => s.state = State::Listening { backlog, queue: VecDeque::new() },
            State::Fresh => return Err(Errno::EDESTADDRREQ),
            State::Connected { .. } => return Err(Errno::EINVAL),
        }
        Ok(())
    }

    /// True if `id` is a listening socket.
    pub fn is_listening(&self, id: usize) -> bool {
        matches!(self.socks.get(&id).map(|s| &s.state), Some(State::Listening { .. }))
    }

    /// Give an `AF_INET`/`AF_INET6` socket a loopback address with a fresh
    /// port if it has none (what sending or connecting does implicitly).
    fn autobind(&mut self, id: usize) -> KResult<()> {
        let s = self.get(id)?;
        if s.local.is_some() || s.domain == AF_UNIX {
            return Ok(());
        }
        let (ty, domain) = (s.ty, s.domain);
        let v6 = domain == AF_INET6;
        let port = self.ephemeral(ty, v6)?;
        self.ports.insert((ty, v6, port), id);
        let s = self.get_mut(id)?;
        s.local = Some(loopback_name(domain, port));
        s.port_key = Some((ty, v6, port));
        Ok(())
    }

    /// Connect stream socket `id` to listening socket `listener`; `dest` is
    /// the `sockaddr` the caller asked for. `Ok(false)` means the listener's
    /// queue is full: wait and try again.
    pub fn connect_stream(&mut self, id: usize, listener: usize, dest: &[u8]) -> KResult<bool> {
        match self.get(id)?.state {
            State::Connected { .. } => return Err(Errno::EISCONN),
            State::Listening { .. } => return Err(Errno::EINVAL),
            State::Fresh => {}
        }
        let (domain, full) = match self.socks.get(&listener) {
            Some(Socket { state: State::Listening { backlog, queue }, domain, .. }) => (*domain, queue.len() > *backlog),
            _ => return Err(Errno::ECONNREFUSED),
        };
        if full {
            return Ok(false);
        }
        self.autobind(id)?;
        let client_name = self.get(id)?.local.clone().unwrap_or_else(|| unbound_name(AF_UNIX));
        let server = self.create(domain, Ty::Stream);
        let listener_name = self.get(listener)?.local.clone();
        let s = self.get_mut(server)?;
        s.state = State::Connected { peer: Some(id) };
        // the accepted socket's address is the one the client reached
        s.local = if domain == AF_UNIX { listener_name } else { Some(dest.to_vec()) };
        s.remote = Some(client_name);
        let c = self.get_mut(id)?;
        c.state = State::Connected { peer: Some(server) };
        c.remote = Some(dest.to_vec());
        if let Some(Socket { state: State::Listening { queue, .. }, .. }) = self.socks.get_mut(&listener) {
            queue.push_back(server);
        }
        Ok(true)
    }

    /// Set (or with `None` clear) a datagram socket's default destination.
    pub fn connect_dgram(&mut self, id: usize, dest: Option<(Addr, Vec<u8>)>) -> KResult<()> {
        if dest.is_some() {
            self.autobind(id)?;
        }
        let s = self.get_mut(id)?;
        if matches!(s.state, State::Connected { .. }) {
            // a socketpair end cannot be re-pointed
            return Err(Errno::EISCONN);
        }
        match dest {
            Some((addr, raw)) => {
                s.dest = Some(addr);
                s.remote = Some(raw);
            }
            None => {
                s.dest = None;
                s.remote = None;
            }
        }
        Ok(())
    }

    /// The default destination of datagram socket `id`.
    pub fn dgram_dest(&self, id: usize) -> Option<Addr> {
        self.socks.get(&id).and_then(|s| s.dest.clone())
    }

    /// Take a connection off a listening socket's queue. `Ok(None)`: none
    /// is waiting.
    pub fn accept(&mut self, id: usize) -> KResult<Option<usize>> {
        match &mut self.get_mut(id)?.state {
            State::Listening { queue, .. } => Ok(queue.pop_front()),
            _ => Err(Errno::EINVAL),
        }
    }

    /// The peer of a connected socket; `ENOTCONN` if it never was
    /// connected, `Ok(None)` if the peer is gone.
    fn peer(&self, id: usize) -> KResult<Option<usize>> {
        match self.get(id)?.state {
            State::Connected { peer } => Ok(peer),
            _ => Err(Errno::ENOTCONN),
        }
    }

    /// Send stream bytes. `Ok(None)`: the peer's buffer is full, wait.
    /// `EPIPE`: the connection is gone or this side was shut down.
    pub fn send_stream(&mut self, id: usize, data: &[u8]) -> KResult<Option<usize>> {
        if self.get(id)?.wr_shut {
            return Err(Errno::EPIPE);
        }
        let Some(peer) = self.peer(id)? else { return Err(Errno::EPIPE) };
        let p = self.get_mut(peer)?;
        if p.rd_shut {
            // the reader is gone: the bytes are discarded, as TCP would
            // after the peer's receive side closed
            return Ok(Some(data.len()));
        }
        let room = STREAM_CAP.saturating_sub(p.rx.len());
        if room == 0 && !data.is_empty() {
            return Ok(None);
        }
        let n = room.min(data.len());
        p.rx.extend(&data[..n]);
        Ok(Some(n))
    }

    /// Receive stream bytes. `Ok(None)`: nothing yet, wait. An empty vector
    /// is end of stream. With `all`, wait until `max` bytes are there
    /// (`MSG_WAITALL`).
    pub fn recv_stream(&mut self, id: usize, max: usize, peek: bool, all: bool) -> KResult<Option<Vec<u8>>> {
        let peer_gone = self.peer(id)?.is_none();
        let s = self.get_mut(id)?;
        if let Some(e) = s.err.take() {
            return Err(e);
        }
        let ended = s.eof || s.rd_shut || peer_gone;
        if (s.rx.is_empty() || (all && s.rx.len() < max)) && !ended && max > 0 {
            return Ok(None);
        }
        let n = max.min(s.rx.len());
        Ok(Some(if peek { s.rx.iter().take(n).copied().collect() } else { s.rx.drain(..n).collect() }))
    }

    /// Queue a datagram from socket `from` on socket `to`. `Ok(false)`: the
    /// receiver's queue is full.
    pub fn deliver(&mut self, from: usize, to: usize, data: &[u8]) -> KResult<bool> {
        if data.len() > DGRAM_MAX {
            return Err(Errno::EMSGSIZE);
        }
        self.autobind(from)?;
        let name = {
            let s = self.get(from)?;
            s.local.clone().unwrap_or_else(|| unbound_name(s.domain))
        };
        let t = self.get_mut(to)?;
        if t.ty != Ty::Dgram {
            return Err(Errno::EPROTOTYPE);
        }
        if t.rd_shut {
            return Ok(true);
        }
        if t.dgram_bytes + data.len() > DGRAM_CAP {
            return Ok(false);
        }
        t.dgram_bytes += data.len();
        t.dgrams.push_back((name, data.to_vec()));
        Ok(true)
    }

    /// The socket a datagram from `id` without an explicit address goes to:
    /// the other end of a socketpair. `ENOTCONN` without one, `ECONNREFUSED`
    /// once it is closed.
    pub fn dgram_peer(&self, id: usize) -> KResult<usize> {
        self.peer(id)?.ok_or(Errno::ECONNREFUSED)
    }

    /// Take the next datagram, its payload cut to `max` bytes. `Ok(None)`:
    /// none is waiting.
    pub fn recv_dgram(&mut self, id: usize, max: usize, peek: bool) -> KResult<Option<Datagram>> {
        let peer_gone = matches!(self.get(id)?.state, State::Connected { peer: None });
        let s = self.get_mut(id)?;
        if let Some(e) = s.err.take() {
            return Err(e);
        }
        let Some((from, data)) = (if peek { s.dgrams.front().cloned() } else { s.dgrams.pop_front() }) else {
            // nothing more will come from a closed socketpair end
            return if s.rd_shut || peer_gone { Ok(Some(Datagram { from: unbound_name(s.domain), data: Vec::new(), full: 0 })) } else { Ok(None) };
        };
        if !peek {
            s.dgram_bytes -= data.len();
        }
        let full = data.len();
        Ok(Some(Datagram { from, data: data[..full.min(max)].to_vec(), full }))
    }

    /// Bytes that can be read without waiting (`FIONREAD`): all buffered
    /// stream bytes, or the size of the next datagram.
    pub fn readable_bytes(&self, id: usize) -> usize {
        self.socks.get(&id).map_or(0, |s| if s.ty == Ty::Stream { s.rx.len() } else { s.dgrams.front().map_or(0, |d| d.1.len()) })
    }

    /// `shutdown`: `how` is 0 (reading), 1 (writing) or 2 (both).
    pub fn shutdown(&mut self, id: usize, how: u64) -> KResult<()> {
        if how > 2 {
            return Err(Errno::EINVAL);
        }
        let peer = match self.get(id)?.state {
            State::Connected { peer } => peer,
            _ if self.get(id)?.ty == Ty::Dgram => None,
            _ => return Err(Errno::ENOTCONN),
        };
        let s = self.get_mut(id)?;
        if how != 1 {
            s.rd_shut = true;
            s.rx.clear();
            s.dgrams.clear();
            s.dgram_bytes = 0;
        }
        if how != 0 {
            s.wr_shut = true;
            if let Some(p) = peer.and_then(|p| self.socks.get_mut(&p)) {
                p.eof = true;
            }
        }
        Ok(())
    }

    /// The bound address of socket `id`, as `sockaddr` bytes.
    pub fn local_name(&self, id: usize) -> KResult<Vec<u8>> {
        let s = self.get(id)?;
        Ok(s.local.clone().unwrap_or_else(|| unbound_name(s.domain)))
    }

    /// The address socket `id` is connected to.
    pub fn peer_name(&self, id: usize) -> KResult<Vec<u8>> {
        self.get(id)?.remote.clone().ok_or(Errno::ENOTCONN)
    }

    /// Readiness of socket `id`, as `poll` event bits.
    pub fn poll(&self, id: usize) -> u16 {
        let Some(s) = self.socks.get(&id) else { return POLLERR };
        let mut ev = if s.err.is_some() { POLLERR } else { 0 };
        match &s.state {
            State::Listening { queue, .. } => {
                if !queue.is_empty() {
                    ev |= POLLIN;
                }
            }
            State::Connected { peer } if s.ty == Ty::Stream => {
                let other = peer.and_then(|p| self.socks.get(&p));
                let ended = s.eof || s.rd_shut || other.is_none();
                if !s.rx.is_empty() || ended {
                    ev |= POLLIN;
                }
                if ended {
                    ev |= POLLRDHUP;
                }
                match other {
                    Some(o) if !s.wr_shut => {
                        if o.rx.len() < STREAM_CAP {
                            ev |= POLLOUT;
                        }
                    }
                    Some(_) => ev |= POLLOUT,
                    None => ev |= POLLOUT | POLLHUP,
                }
            }
            State::Fresh if s.ty == Ty::Stream => ev |= POLLOUT | POLLHUP,
            _ => {
                let gone = matches!(s.state, State::Connected { peer: None });
                if !s.dgrams.is_empty() || s.rd_shut || gone {
                    ev |= POLLIN;
                }
                ev |= POLLOUT;
            }
        }
        ev
    }

    /// Close socket `id`: its names are released, its peer sees the end of
    /// the stream, and connections nobody accepted are reset.
    pub fn close(&mut self, id: usize) {
        let Some(s) = self.socks.remove(&id) else { return };
        if let Some(k) = s.port_key {
            self.ports.remove(&k);
        }
        if let Some(n) = &s.abstract_name {
            self.abstract_names.remove(n);
        }
        match s.state {
            State::Listening { queue, .. } => {
                for q in queue {
                    self.close(q);
                }
            }
            State::Connected { peer: Some(p) } => {
                if let Some(o) = self.socks.get_mut(&p) {
                    o.state = State::Connected { peer: None };
                    o.eof = true;
                    // data the closing side never read was lost: the peer
                    // learns of it as a reset, as with TCP
                    if s.ty == Ty::Stream && !s.rx.is_empty() {
                        o.err = Some(Errno::ECONNRESET);
                    }
                }
            }
            _ => {}
        }
    }

    /// Number of live sockets.
    pub fn len(&self) -> usize {
        self.socks.len()
    }

    /// True if there are no sockets.
    pub fn is_empty(&self) -> bool {
        self.socks.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(ip: [u8; 4], port: u16) -> Vec<u8> {
        let mut v = unbound_name(AF_INET);
        v[2..4].copy_from_slice(&port.to_be_bytes());
        v[4..8].copy_from_slice(&ip);
        v
    }

    fn v6(last: u8, port: u16) -> Vec<u8> {
        let mut v = unbound_name(AF_INET6);
        v[2..4].copy_from_slice(&port.to_be_bytes());
        v[23] = last;
        v
    }

    fn dg(from: &[u8], data: &[u8], full: usize) -> KResult<Option<Datagram>> {
        Ok(Some(Datagram { from: from.to_vec(), data: data.to_vec(), full }))
    }

    fn bind(t: &mut Sockets, id: usize, raw: &[u8]) -> KResult<()> {
        t.bind(id, &Addr::parse(raw)?, raw)
    }

    #[test]
    fn addresses_parse() {
        let local = |raw: &[u8]| matches!(Addr::parse(raw), Ok(Addr::Inet { local: true, .. }));
        assert!(local(&v4([127, 0, 0, 1], 80)) && local(&v4([127, 9, 9, 9], 80)) && local(&v4([0, 0, 0, 0], 80)));
        assert!(!local(&v4([10, 0, 2, 2], 80)));
        assert!(local(&v6(1, 80)) && local(&v6(0, 80)) && !local(&v6(2, 80)));
        let mut mapped = v6(0, 7);
        mapped[18..24].copy_from_slice(&[0xff, 0xff, 127, 0, 0, 1]);
        assert_eq!(Addr::parse(&mapped), Ok(Addr::Inet { v6: true, port: 7, local: true, any: false, v4: true }));
        assert_eq!(Addr::parse(b"\x01\0/run/sock\0junk"), Ok(Addr::Path(b"/run/sock".to_vec())));
        assert_eq!(Addr::parse(b"\x01\0\0name"), Ok(Addr::Abstract(b"name".to_vec())));
        assert_eq!(Addr::parse(b"\x01\0"), Ok(Addr::Unnamed));
        assert_eq!(Addr::parse(b"\x02\0\0"), Err(Errno::EINVAL));
        assert_eq!(Addr::parse(b"\x0a\0\0\0"), Err(Errno::EINVAL));
        assert_eq!(Addr::parse(b"\x11\0\0\0"), Err(Errno::EAFNOSUPPORT));
        assert_eq!(Addr::parse(b""), Err(Errno::EINVAL));
    }

    #[test]
    fn streams_connect_accept_and_carry_bytes_both_ways() {
        let mut t = Sockets::default();
        let l = t.create(AF_INET, Ty::Stream);
        assert_eq!(t.listen(l, 1), Err(Errno::EDESTADDRREQ));
        bind(&mut t, l, &v4([127, 0, 0, 1], 0)).unwrap();
        let name = t.local_name(l).unwrap();
        let port = u16::from_be_bytes([name[2], name[3]]);
        assert!(port >= EPHEMERAL);
        assert_eq!(bind(&mut t, l, &v4([127, 0, 0, 1], 9)), Err(Errno::EINVAL), "already bound");
        t.listen(l, 4).unwrap();
        assert!(t.is_listening(l));
        assert_eq!(t.accept(l), Ok(None));
        assert_eq!(t.poll(l), 0);

        let c = t.create(AF_INET, Ty::Stream);
        assert_eq!(t.poll(c), POLLOUT | POLLHUP);
        assert_eq!(t.recv_stream(c, 8, false, false), Err(Errno::ENOTCONN));
        assert_eq!(t.peer_name(c), Err(Errno::ENOTCONN));
        let dest = v4([127, 0, 0, 1], port);
        let found = t.lookup(Ty::Stream, &Addr::parse(&dest).unwrap()).unwrap();
        assert_eq!(found, l);
        assert_eq!(t.connect_stream(c, found, &dest), Ok(true));
        assert_eq!(t.connect_stream(c, found, &dest), Err(Errno::EISCONN));
        assert_eq!(t.poll(l), POLLIN);
        let s = t.accept(l).unwrap().unwrap();
        // names: the client got an ephemeral port, each side sees the other
        assert_eq!(t.peer_name(c).unwrap(), dest);
        assert_eq!(t.local_name(s).unwrap(), dest);
        assert_eq!(t.peer_name(s).unwrap(), t.local_name(c).unwrap());
        assert_ne!(t.local_name(c).unwrap()[2..4], [0, 0]);

        assert_eq!(t.recv_stream(s, 8, false, false), Ok(None));
        assert_eq!(t.send_stream(c, b"hello"), Ok(Some(5)));
        assert_eq!(t.poll(s), POLLIN | POLLOUT);
        assert_eq!(t.readable_bytes(s), 5);
        assert_eq!(t.recv_stream(s, 2, true, false), Ok(Some(b"he".to_vec())), "peek");
        assert_eq!(t.recv_stream(s, 8, false, true), Ok(None), "MSG_WAITALL wants all eight");
        assert_eq!(t.recv_stream(s, 2, false, false), Ok(Some(b"he".to_vec())));
        assert_eq!(t.send_stream(s, b"HI"), Ok(Some(2)));
        assert_eq!(t.recv_stream(c, 8, false, false), Ok(Some(b"HI".to_vec())));

        // half close: the reader drains, then sees the end; the other direction still works
        t.shutdown(c, 1).unwrap();
        assert_eq!(t.send_stream(c, b"x"), Err(Errno::EPIPE));
        assert_eq!(t.recv_stream(s, 8, false, true), Ok(Some(b"llo".to_vec())));
        assert_eq!(t.recv_stream(s, 8, false, false), Ok(Some(Vec::new())));
        assert_ne!(t.poll(s) & POLLRDHUP, 0);
        assert_eq!(t.send_stream(s, b"late"), Ok(Some(4)));
        assert_eq!(t.recv_stream(c, 8, false, false), Ok(Some(b"late".to_vec())));
        // full close: the peer's writes fail
        t.close(c);
        assert_eq!(t.send_stream(s, b"x"), Err(Errno::EPIPE));
        assert_ne!(t.poll(s) & POLLHUP, 0);
        assert_eq!(t.shutdown(s, 9), Err(Errno::EINVAL));
        t.close(s);
        t.close(l);
        assert!(t.is_empty());
        // the port is free again
        let again = t.create(AF_INET, Ty::Stream);
        bind(&mut t, again, &v4([0, 0, 0, 0], port)).unwrap();
    }

    #[test]
    fn stream_buffers_fill_and_unread_data_resets() {
        let mut t = Sockets::default();
        let (a, b) = t.pair(Ty::Stream);
        let chunk = alloc::vec![7u8; STREAM_CAP - 10];
        assert_eq!(t.send_stream(a, &chunk), Ok(Some(STREAM_CAP - 10)));
        assert_eq!(t.send_stream(a, &chunk), Ok(Some(10)), "a short write fills the buffer");
        assert_eq!(t.send_stream(a, &chunk), Ok(None));
        assert_eq!(t.poll(a) & POLLOUT, 0);
        assert_eq!(t.send_stream(a, b""), Ok(Some(0)));
        // shutting down reading discards what is there and what comes
        t.shutdown(b, 0).unwrap();
        assert_eq!(t.send_stream(a, b"dropped"), Ok(Some(7)));
        assert_eq!(t.recv_stream(b, 8, false, false), Ok(Some(Vec::new())));
        // closing with unread data resets the peer
        let (a, b) = t.pair(Ty::Stream);
        t.send_stream(a, b"never read").unwrap();
        t.close(b);
        assert_eq!(t.recv_stream(a, 8, false, false), Err(Errno::ECONNRESET));
        assert_eq!(t.recv_stream(a, 8, false, false), Ok(Some(Vec::new())), "reported once");
        assert_eq!(t.get(a).unwrap().ty, Ty::Stream);
    }

    #[test]
    fn listeners_refuse_queue_and_reset() {
        let mut t = Sockets::default();
        let c = t.create(AF_INET, Ty::Stream);
        let dest = v4([127, 0, 0, 1], 99);
        assert_eq!(t.lookup(Ty::Stream, &Addr::parse(&dest).unwrap()), None);
        // connecting to something that does not listen
        let not_listening = t.create(AF_INET, Ty::Stream);
        bind(&mut t, not_listening, &dest).unwrap();
        assert_eq!(t.connect_stream(c, not_listening, &dest), Err(Errno::ECONNREFUSED));
        t.listen(not_listening, 0).unwrap();
        assert_eq!(t.listen(c, 1), Err(Errno::EDESTADDRREQ));
        // backlog 0 still queues one connection; the next waits
        assert_eq!(t.connect_stream(c, not_listening, &dest), Ok(true));
        let c2 = t.create(AF_INET, Ty::Stream);
        assert_eq!(t.connect_stream(c2, not_listening, &dest), Ok(false));
        t.listen(not_listening, 5).unwrap();
        assert_eq!(t.connect_stream(c2, not_listening, &dest), Ok(true));
        assert_eq!(t.connect_stream(not_listening, not_listening, &dest), Err(Errno::EINVAL));
        assert_eq!(t.accept(c), Err(Errno::EINVAL));
        assert_eq!(t.listen(c, 1), Err(Errno::EINVAL), "connected");
        // closing the listener resets what nobody accepted
        t.close(not_listening);
        assert_eq!(t.recv_stream(c, 1, false, false), Ok(Some(Vec::new())));
        assert_eq!(t.send_stream(c2, b"x"), Err(Errno::EPIPE));
        let d = t.create(AF_INET, Ty::Dgram);
        assert_eq!(t.listen(d, 1), Err(Errno::EOPNOTSUPP));
    }

    #[test]
    fn binding_rules() {
        let mut t = Sockets::default();
        let a = t.create(AF_INET, Ty::Stream);
        assert_eq!(bind(&mut t, a, &v4([10, 1, 2, 3], 80)), Err(Errno::EADDRNOTAVAIL));
        assert_eq!(bind(&mut t, a, &v6(1, 80)), Err(Errno::EAFNOSUPPORT));
        bind(&mut t, a, &v4([127, 0, 0, 1], 80)).unwrap();
        let b = t.create(AF_INET, Ty::Stream);
        assert_eq!(bind(&mut t, b, &v4([0, 0, 0, 0], 80)), Err(Errno::EADDRINUSE));
        // the same port is free for datagrams and for IPv6
        let u = t.create(AF_INET, Ty::Dgram);
        bind(&mut t, u, &v4([127, 0, 0, 1], 80)).unwrap();
        let s6 = t.create(AF_INET6, Ty::Stream);
        bind(&mut t, s6, &v6(0, 80)).unwrap();
        assert!(!t.is_unbound(s6) && t.is_unbound(b));
        // an IPv4 destination reaches a wildcard IPv6 socket unless V6ONLY
        let dual = t.create(AF_INET6, Ty::Stream);
        bind(&mut t, dual, &v6(0, 81)).unwrap();
        let dest = Addr::parse(&v4([127, 0, 0, 1], 81)).unwrap();
        assert_eq!(t.lookup(Ty::Stream, &dest), Some(dual));
        t.get_mut(dual).unwrap().v6only = true;
        assert_eq!(t.lookup(Ty::Stream, &dest), None);
        assert_eq!(t.lookup(Ty::Stream, &Addr::parse(&v6(1, 81)).unwrap()), Some(dual));
        // abstract names
        let x = t.create(AF_UNIX, Ty::Stream);
        bind(&mut t, x, b"\x01\0\0abs").unwrap();
        let y = t.create(AF_UNIX, Ty::Stream);
        assert_eq!(bind(&mut t, y, b"\x01\0\0abs"), Err(Errno::EADDRINUSE));
        assert_eq!(bind(&mut t, a, b"\x01\0\0other"), Err(Errno::EINVAL), "already bound");
        assert_eq!(bind(&mut t, b, b"\x01\0\0other"), Err(Errno::EAFNOSUPPORT));
        assert_eq!(bind(&mut t, y, b"\x01\0/path"), Err(Errno::EINVAL), "paths are the caller's job");
        let abs = Addr::parse(b"\x01\0\0abs").unwrap();
        assert_eq!(t.lookup(Ty::Stream, &abs), Some(x));
        assert_eq!(t.lookup(Ty::Dgram, &abs), None);
        assert_eq!(t.lookup(Ty::Stream, &Addr::Path(b"/x".to_vec())), None);
        t.set_path_name(y, b"\x01\0/path\0").unwrap();
        assert_eq!(t.set_path_name(y, b"\x01\0/other\0"), Err(Errno::EINVAL));
        assert_eq!(t.local_name(y).unwrap(), b"\x01\0/path\0");
        t.close(x);
        assert_eq!(t.lookup(Ty::Stream, &abs), None);
        assert_eq!(t.len(), 6);
    }

    #[test]
    fn datagrams_keep_their_boundaries_and_sender() {
        let mut t = Sockets::default();
        let (a, b) = (t.create(AF_INET, Ty::Dgram), t.create(AF_INET, Ty::Dgram));
        bind(&mut t, b, &v4([127, 0, 0, 1], 5353)).unwrap();
        assert_eq!(t.recv_dgram(b, 64, false), Ok(None));
        assert_eq!(t.poll(b), POLLOUT);
        assert_eq!(t.deliver(a, b, b"one"), Ok(true));
        assert_eq!(t.deliver(a, b, b"second"), Ok(true));
        assert_eq!(t.readable_bytes(b), 3);
        // the sender was bound to an ephemeral port on the way
        let from = t.local_name(a).unwrap();
        assert_eq!(&from[4..8], [127, 0, 0, 1]);
        assert_eq!(t.recv_dgram(b, 64, true), dg(&from, b"one", 3));
        assert_eq!(t.recv_dgram(b, 2, false), dg(&from, b"on", 3), "the rest of a datagram is lost");
        assert_eq!(t.recv_dgram(b, 64, false), dg(&from, b"second", 6));
        assert_eq!(t.deliver(a, b, &alloc::vec![0; DGRAM_MAX + 1]), Err(Errno::EMSGSIZE));
        // a full queue
        let big = alloc::vec![0u8; DGRAM_MAX];
        while t.deliver(a, b, &big) == Ok(true) {}
        assert_eq!(t.deliver(a, b, &big), Ok(false));
        t.shutdown(b, 0).unwrap();
        assert_eq!(t.deliver(a, b, b"ignored"), Ok(true));
        assert_eq!(t.recv_dgram(b, 8, false).unwrap().unwrap().full, 0);
        // a default destination, and clearing it
        t.connect_dgram(a, Some((Addr::parse(&v4([127, 0, 0, 1], 5353)).unwrap(), v4([127, 0, 0, 1], 5353)))).unwrap();
        assert!(t.dgram_dest(a).is_some());
        assert_eq!(t.peer_name(a).unwrap(), v4([127, 0, 0, 1], 5353));
        t.connect_dgram(a, None).unwrap();
        assert_eq!((t.dgram_dest(a), t.peer_name(a)), (None, Err(Errno::ENOTCONN)));
        // a pending error is reported once
        t.get_mut(a).unwrap().err = Some(Errno::ECONNREFUSED);
        assert_ne!(t.poll(a) & POLLERR, 0);
        assert_eq!(t.recv_dgram(a, 8, false), Err(Errno::ECONNREFUSED));
        assert_eq!(t.recv_dgram(a, 8, false), Ok(None));
        // datagrams do not go to stream sockets
        let s = t.create(AF_INET, Ty::Stream);
        assert_eq!(t.deliver(a, s, b"x"), Err(Errno::EPROTOTYPE));
        assert_eq!(t.dgram_peer(a), Err(Errno::ENOTCONN));
    }

    #[test]
    fn datagram_socketpairs() {
        let mut t = Sockets::default();
        let (a, b) = t.pair(Ty::Dgram);
        assert_eq!(t.dgram_peer(a), Ok(b));
        assert_eq!(t.deliver(a, b, b"uds"), Ok(true));
        assert_eq!(t.poll(b), POLLIN | POLLOUT);
        assert_eq!(t.recv_dgram(b, 64, false), dg(&unbound_name(AF_UNIX), b"uds", 3));
        assert_eq!(t.connect_dgram(a, None), Err(Errno::EISCONN));
        t.shutdown(a, 2).unwrap();
        t.close(b);
        assert_eq!(t.dgram_peer(a), Err(Errno::ECONNREFUSED));
        assert_eq!(t.recv_dgram(a, 8, false).unwrap().unwrap().full, 0, "nothing more will come");
        assert_ne!(t.poll(a) & POLLIN, 0);
        assert_eq!(t.poll(999), POLLERR);
        assert!(t.get(999).is_err() && t.get_mut(999).is_err());
        t.close(999);
        // a fresh stream socket cannot be shut down; a datagram socket can
        let s = t.create(AF_UNIX, Ty::Stream);
        assert_eq!(t.shutdown(s, 1), Err(Errno::ENOTCONN));
        let d = t.create(AF_UNIX, Ty::Dgram);
        assert_eq!(t.shutdown(d, 1), Ok(()));
        assert_eq!(t.local_name(d).unwrap(), unbound_name(AF_UNIX));
    }
}
