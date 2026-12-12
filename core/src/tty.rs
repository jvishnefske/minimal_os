//! The console terminal: line discipline, echo and `termios`.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::abi::{Packer, SIGINT, SIGQUIT, Unpacker};

#[allow(missing_docs)]
mod flags {
    pub const ICRNL: u32 = 0o400;
    pub const IXON: u32 = 0o2000;
    pub const OPOST: u32 = 0o1;
    pub const ONLCR: u32 = 0o4;
    pub const ISIG: u32 = 0o1;
    pub const ICANON: u32 = 0o2;
    pub const ECHO: u32 = 0o10;
    pub const ECHOE: u32 = 0o20;
    pub const ECHOK: u32 = 0o40;
    pub const ECHOCTL: u32 = 0o1000;
    pub const ECHOKE: u32 = 0o4000;
    pub const IEXTEN: u32 = 0o100000;
    pub const VINTR: usize = 0;
    pub const VQUIT: usize = 1;
    pub const VERASE: usize = 2;
    pub const VKILL: usize = 3;
    pub const VEOF: usize = 4;
    pub const VMIN: usize = 6;
}
pub use flags::*;

/// Terminal settings (`struct termios` as the kernel defines it: 36 bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Termios {
    /// input modes
    pub iflag: u32,
    /// output modes
    pub oflag: u32,
    /// control modes
    pub cflag: u32,
    /// local modes
    pub lflag: u32,
    /// line discipline
    pub line: u8,
    /// control characters
    pub cc: [u8; 19],
}

impl Default for Termios {
    fn default() -> Self {
        let mut cc = [0u8; 19];
        cc[VINTR] = 3;
        cc[VQUIT] = 0x1c;
        cc[VERASE] = 0x7f;
        cc[VKILL] = 0x15;
        cc[VEOF] = 4;
        cc[VMIN] = 1;
        cc[8] = 0x11; // VSTART
        cc[9] = 0x13; // VSTOP
        cc[10] = 0x1a; // VSUSP
        Termios {
            iflag: ICRNL | IXON,
            oflag: OPOST | ONLCR,
            // B38400 | CS8 | CREAD | HUPCL
            cflag: 0o17 | 0o60 | 0o200 | 0o2000,
            lflag: ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | ECHOKE | IEXTEN,
            line: 0,
            cc,
        }
    }
}

impl Termios {
    /// The user structure.
    pub fn to_bytes(&self) -> Vec<u8> {
        Packer::default().u32(self.iflag).u32(self.oflag).u32(self.cflag).u32(self.lflag).u8(self.line).bytes(&self.cc).done()
    }

    /// From the user structure (36 bytes).
    pub fn from_bytes(b: &[u8]) -> Self {
        let mut u = Unpacker(b);
        let (iflag, oflag, cflag, lflag) = (u.u32(), u.u32(), u.u32(), u.u32());
        let mut cc = [0u8; 19];
        let rest = u.0;
        let line = rest.first().copied().unwrap_or(0);
        let n = rest.len().saturating_sub(1).min(19);
        cc[..n].copy_from_slice(&rest[1..1 + n]);
        Termios { iflag, oflag, cflag, lflag, line, cc }
    }
}

/// The console terminal.
pub struct Tty {
    /// current settings
    pub termios: Termios,
    /// the line being edited (canonical mode)
    edit: Vec<u8>,
    /// input ready for `read`: completed lines, or raw bytes
    ready: VecDeque<u8>,
    /// positions in `ready` (counted from its front) after which a read
    /// stops: line ends and EOF marks
    breaks: VecDeque<usize>,
    /// Foreground process group, which the terminal's signals go to. 0:
    /// none, until a process makes the terminal its controlling terminal
    /// (`TIOCSCTTY`) or names a group (`TIOCSPGRP`). As on Linux, the
    /// console is nobody's controlling terminal at boot: Ctrl-C must not
    /// reach an init that never asked for it (to init, SIGINT means
    /// "reboot").
    pub pgrp: i32,
    /// window size: rows, columns
    pub winsize: (u16, u16),
}

impl Default for Tty {
    fn default() -> Self {
        Tty { termios: Termios::default(), edit: Vec::new(), ready: VecDeque::new(), breaks: VecDeque::new(), pgrp: 0, winsize: (24, 80) }
    }
}

/// What a received byte caused besides queueing input.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Input {
    /// bytes to echo to the console
    pub echo: Vec<u8>,
    /// signal for the foreground process group
    pub signal: Option<i32>,
}

impl Tty {
    /// Room for more input (the kernel stops draining the UART when full).
    pub fn can_accept(&self) -> bool {
        self.ready.len() + self.edit.len() < 65536
    }

    fn echo_byte(&self, b: u8, out: &mut Vec<u8>) {
        if self.termios.lflag & ECHO == 0 {
            return;
        }
        match b {
            b'\n' => out.extend_from_slice(b"\r\n"),
            0..=31 if b != b'\t' && self.termios.lflag & ECHOCTL != 0 => out.extend_from_slice(&[b'^', b + 0x40]),
            _ => out.push(b),
        }
    }

    fn commit_line(&mut self) {
        self.ready.extend(self.edit.drain(..));
        self.breaks.push_back(self.ready.len());
    }

    /// Process one byte received from the serial line.
    pub fn input(&mut self, mut b: u8) -> Input {
        let mut r = Input::default();
        let t = &self.termios;
        if b == b'\r' && t.iflag & ICRNL != 0 {
            b = b'\n';
        }
        if t.lflag & ISIG != 0 {
            let sig = if b == t.cc[VINTR] {
                Some(SIGINT)
            } else if b == t.cc[VQUIT] {
                Some(SIGQUIT)
            } else {
                None
            };
            if sig.is_some() {
                self.echo_byte(b, &mut r.echo);
                r.echo.extend_from_slice(b"\r\n");
                self.edit.clear();
                r.signal = sig;
                return r;
            }
        }
        if t.lflag & ICANON == 0 {
            self.echo_byte(b, &mut r.echo);
            self.ready.push_back(b);
            return r;
        }
        if b == t.cc[VERASE] || b == 8 {
            if self.edit.pop().is_some() && t.lflag & ECHO != 0 {
                r.echo.extend_from_slice(b"\x08 \x08");
            }
        } else if b == t.cc[VKILL] {
            if t.lflag & ECHO != 0 {
                for _ in 0..self.edit.len() {
                    r.echo.extend_from_slice(b"\x08 \x08");
                }
            }
            self.edit.clear();
        } else if b == t.cc[VEOF] {
            // end of file: hand over what is typed; an empty line reads as 0
            self.commit_line();
        } else {
            self.echo_byte(b, &mut r.echo);
            self.edit.push(b);
            if b == b'\n' {
                self.commit_line();
            }
        }
        r
    }

    /// Input for a `read` of up to `max` bytes; `None` when the reader must
    /// wait. In canonical mode a read returns at most one line, and an
    /// empty result is the end-of-file mark (Ctrl-D).
    pub fn read(&mut self, max: usize) -> Option<Vec<u8>> {
        if self.termios.lflag & ICANON != 0 {
            let line_end = *self.breaks.front()?;
            let n = line_end.min(max);
            let out: Vec<u8> = self.ready.drain(..n).collect();
            if n == line_end {
                self.breaks.pop_front();
            }
            for b in self.breaks.iter_mut() {
                *b -= n;
            }
            Some(out)
        } else {
            if self.ready.is_empty() {
                // VMIN = 0: a polling read returns nothing rather than wait
                return (self.termios.cc[VMIN] == 0 || max == 0).then(Vec::new);
            }
            let n = max.min(self.ready.len());
            let out = self.ready.drain(..n).collect();
            self.breaks.clear();
            Some(out)
        }
    }

    /// A read would not block.
    pub fn readable(&self) -> bool {
        if self.termios.lflag & ICANON != 0 { !self.breaks.is_empty() } else { !self.ready.is_empty() }
    }

    /// Bytes a read could return now (`FIONREAD`).
    pub fn pending(&self) -> usize {
        if self.termios.lflag & ICANON != 0 { self.breaks.back().copied().unwrap_or(0) } else { self.ready.len() }
    }

    /// Apply output processing (`\n` to `\r\n` with `OPOST|ONLCR`).
    pub fn output(&self, data: &[u8]) -> Vec<u8> {
        if self.termios.oflag & (OPOST | ONLCR) != (OPOST | ONLCR) {
            return data.to_vec();
        }
        let mut out = Vec::with_capacity(data.len() + 8);
        for &b in data {
            if b == b'\n' {
                out.push(b'\r');
            }
            out.push(b);
        }
        out
    }

    /// Change the settings; leaving canonical mode releases the line being
    /// edited to readers.
    pub fn set_termios(&mut self, t: Termios, flush: bool) {
        if flush {
            self.edit.clear();
            self.ready.clear();
            self.breaks.clear();
        }
        if t.lflag & ICANON == 0 && !self.edit.is_empty() {
            self.ready.extend(self.edit.drain(..));
        }
        self.termios = t;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(t: &mut Tty, s: &[u8]) -> Vec<u8> {
        let mut echo = Vec::new();
        for &b in s {
            echo.extend(t.input(b).echo);
        }
        echo
    }

    #[test]
    fn canonical_mode_delivers_whole_lines_with_echo() {
        let mut t = Tty::default();
        assert_eq!(t.read(100), None);
        assert_eq!(feed(&mut t, b"ls -l"), b"ls -l");
        assert!(!t.readable(), "no newline yet");
        assert_eq!(feed(&mut t, b"\recho hi\n"), b"\r\necho hi\r\n", "CR becomes NL; NL echoes as CRLF");
        assert_eq!(t.pending(), 14);
        assert_eq!(t.read(100).unwrap(), b"ls -l\n", "one line per read");
        assert_eq!(t.read(4).unwrap(), b"echo", "a short read leaves the rest of the line");
        assert_eq!(t.read(100).unwrap(), b" hi\n");
        assert_eq!(t.read(100), None);
    }

    #[test]
    fn editing_keys_work() {
        let mut t = Tty::default();
        assert_eq!(feed(&mut t, b"cax\x7ft\n"), b"cax\x08 \x08t\r\n");
        assert_eq!(t.read(100).unwrap(), b"cat\n");
        feed(&mut t, b"junk\x15ok\n");
        assert_eq!(t.read(100).unwrap(), b"ok\n");
        // erasing an empty line echoes nothing
        assert_eq!(feed(&mut t, b"\x7f"), b"");
    }

    #[test]
    fn ctrl_d_is_end_of_file() {
        let mut t = Tty::default();
        feed(&mut t, b"1\n\x04");
        assert_eq!(t.read(100).unwrap(), b"1\n");
        assert_eq!(t.read(100).unwrap(), b"", "EOF");
        assert_eq!(t.read(100), None, "the mark is consumed");
        // with text typed, Ctrl-D sends it without a newline
        feed(&mut t, b"par\x04");
        assert_eq!(t.read(100).unwrap(), b"par");
    }

    #[test]
    fn ctrl_c_signals_the_foreground_group_and_drops_the_line() {
        let mut t = Tty::default();
        feed(&mut t, b"sleep 100");
        let r = t.input(3);
        assert_eq!(r.signal, Some(SIGINT));
        assert_eq!(r.echo, b"^C\r\n");
        assert_eq!(t.input(0x1c).signal, Some(SIGQUIT));
        feed(&mut t, b"\n");
        assert_eq!(t.read(100).unwrap(), b"\n");
    }

    #[test]
    fn raw_mode_passes_bytes_through() {
        let mut t = Tty::default();
        feed(&mut t, b"pend");
        let mut raw = t.termios.clone();
        raw.lflag &= !(ICANON | ECHO | ISIG);
        raw.iflag &= !ICRNL;
        t.set_termios(raw.clone(), false);
        assert_eq!(t.read(100).unwrap(), b"pend", "the edit buffer is released");
        assert_eq!(feed(&mut t, b"a\r\x03"), b"", "no echo");
        assert!(t.readable());
        assert_eq!(t.pending(), 3);
        assert_eq!(t.read(2).unwrap(), b"a\r");
        assert_eq!(t.read(2).unwrap(), b"\x03");
        assert_eq!(t.read(2), None);
        raw.cc[VMIN] = 0;
        t.set_termios(raw, true);
        assert_eq!(t.read(2), Some(Vec::new()));
        assert!(t.can_accept());
    }

    #[test]
    fn output_processing_and_termios_round_trip() {
        let mut t = Tty::default();
        assert_eq!(t.output(b"a\nb\n"), b"a\r\nb\r\n");
        let bytes = t.termios.to_bytes();
        assert_eq!(bytes.len(), 36);
        assert_eq!(Termios::from_bytes(&bytes), t.termios);
        t.termios.oflag = 0;
        assert_eq!(t.output(b"a\n"), b"a\n");
        // echo of control characters uses caret notation; tabs pass
        t.termios.lflag |= ECHO;
        assert_eq!(feed(&mut t, b"\x01\t"), b"^A\t");
    }
}
