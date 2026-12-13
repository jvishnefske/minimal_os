//! The console line discipline under any sequence of received bytes, reads,
//! `termios` changes and writes: reads agree with `readable` and `pending`,
//! settings round-trip through the user structure, output processing only
//! adds carriage returns.
#![no_main]
#![forbid(unsafe_code)]

use libfuzzer_sys::arbitrary::{self, Arbitrary};
use libfuzzer_sys::fuzz_target;
use mos_core::tty::{ICANON, ISIG, ONLCR, OPOST, Termios, Tty};

#[derive(Arbitrary, Debug)]
enum Op {
    Input(Vec<u8>),
    Read(u16),
    /// the user structure, and whether to flush queued input
    SetTermios([u8; 36], bool),
    /// the default settings with these local modes
    SetLflag(u32, bool),
    Output(Vec<u8>),
}

fuzz_target!(|ops: Vec<Op>| {
    let mut tty = Tty::default();
    for op in ops.into_iter().take(256) {
        match op {
            Op::Input(bytes) => {
                for b in bytes {
                    if !tty.can_accept() {
                        break;
                    }
                    let r = tty.input(b);
                    if r.signal.is_some() {
                        assert!(tty.termios.lflag & ISIG != 0);
                    }
                }
            }
            Op::Read(max) => {
                let max = max as usize;
                let (readable, pending) = (tty.readable(), tty.pending());
                let canonical = tty.termios.lflag & ICANON != 0;
                match tty.read(max) {
                    Some(v) => {
                        assert!(v.len() <= max);
                        assert!(v.len() <= pending);
                        assert_eq!(tty.pending(), pending - v.len());
                        if canonical {
                            assert!(readable);
                        }
                    }
                    None => assert!(!readable, "a readable terminal returned nothing"),
                }
            }
            Op::SetTermios(raw, flush) => {
                let t = Termios::from_bytes(&raw);
                assert_eq!(t.to_bytes(), raw.to_vec());
                assert_eq!(Termios::from_bytes(&t.to_bytes()), t);
                tty.set_termios(t, flush);
            }
            Op::SetLflag(lflag, flush) => {
                let t = Termios { lflag, ..Termios::default() };
                tty.set_termios(t, flush);
            }
            Op::Output(data) => {
                let out = tty.output(&data);
                if tty.termios.oflag & (OPOST | ONLCR) == OPOST | ONLCR {
                    let want: Vec<u8> = data.iter().flat_map(|&b| if b == b'\n' { vec![b'\r', b'\n'] } else { vec![b] }).collect();
                    assert_eq!(out, want);
                } else {
                    assert_eq!(out, data);
                }
            }
        }
    }
});
