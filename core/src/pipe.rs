//! Pipes: a bounded byte queue with reader and writer counts.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::errno::{Errno, KResult};

/// Capacity of a pipe, as on Linux.
pub const PIPE_CAP: usize = 65536;
/// Writes up to this size are atomic.
pub const PIPE_BUF: usize = 4096;

/// One pipe.
#[derive(Default)]
pub struct Pipe {
    buf: VecDeque<u8>,
    /// open read ends
    pub readers: u32,
    /// open write ends
    pub writers: u32,
    /// read ends ever opened (a FIFO's blocked opener watches these)
    pub r_opens: u64,
    /// write ends ever opened
    pub w_opens: u64,
}

impl Pipe {
    /// Bytes waiting to be read.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// True when no byte is waiting.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Take up to `max` bytes. `Some(empty)` is end of file (no writer
    /// left); `None` means the reader must wait.
    pub fn read(&mut self, max: usize) -> Option<Vec<u8>> {
        if self.buf.is_empty() {
            return (self.writers == 0 || max == 0).then(Vec::new);
        }
        let n = max.min(self.buf.len());
        Some(self.buf.drain(..n).collect())
    }

    /// Append bytes. `Ok(None)` means the writer must wait for room;
    /// `EPIPE` means no reader is left.
    pub fn write(&mut self, data: &[u8]) -> KResult<Option<usize>> {
        if self.readers == 0 {
            return Err(Errno::EPIPE);
        }
        let room = PIPE_CAP - self.buf.len();
        if data.is_empty() {
            return Ok(Some(0));
        }
        if room == 0 || (data.len() <= PIPE_BUF && room < data.len()) {
            return Ok(None);
        }
        let n = room.min(data.len());
        self.buf.extend(&data[..n]);
        Ok(Some(n))
    }

    /// A read would not block.
    pub fn readable(&self) -> bool {
        !self.buf.is_empty() || self.writers == 0
    }

    /// A write of at least one byte would not block.
    pub fn writable(&self) -> bool {
        self.readers == 0 || self.buf.len() + PIPE_BUF <= PIPE_CAP
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pipe() -> Pipe {
        Pipe { readers: 1, writers: 1, ..Pipe::default() }
    }

    #[test]
    fn bytes_flow_in_order_and_eof_follows_the_last_writer() {
        let mut p = pipe();
        assert!(p.is_empty() && !p.readable() && p.writable());
        assert_eq!(p.read(10), None, "empty with a writer: wait");
        assert_eq!(p.read(0), Some(Vec::new()));
        assert_eq!(p.write(b"hello"), Ok(Some(5)));
        assert_eq!(p.write(b""), Ok(Some(0)));
        assert_eq!(p.read(2).unwrap(), b"he");
        assert_eq!(p.len(), 3);
        p.writers = 0;
        assert_eq!(p.read(10).unwrap(), b"llo");
        assert_eq!(p.read(10), Some(Vec::new()), "EOF");
        assert!(p.readable());
    }

    #[test]
    fn full_pipes_block_and_small_writes_are_atomic() {
        let mut p = pipe();
        let big = alloc::vec![7u8; PIPE_CAP + 100];
        assert_eq!(p.write(&big), Ok(Some(PIPE_CAP)), "a large write is partial");
        assert_eq!(p.write(b"x"), Ok(None));
        assert!(!p.writable());
        p.read(100).unwrap();
        assert_eq!(p.write(&[1u8; 200]), Ok(None), "no room for all 200 bytes: wait rather than split");
        assert_eq!(p.write(&[1u8; 100]), Ok(Some(100)));
        p.readers = 0;
        assert_eq!(p.write(b"x"), Err(Errno::EPIPE));
        assert!(p.writable(), "poll reports writable so the writer sees EPIPE");
    }
}
