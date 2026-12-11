//! `mos-run [--stdin FILE] PROGRAM [ARGS...]`: a test init.
//!
//! Runs PROGRAM as a child (so that it is not process 1, whose signal
//! semantics are special), reaps everything, reports how the program ended
//! and exits with its status. When this is process 1 the kernel then powers
//! off with the same status.

#![no_std]
#![no_main]

use mos_user::{AT_FDCWD, Args, nr, println, sys};

const SIGCHLD: usize = 17;

#[unsafe(no_mangle)]
fn mos_main(args: &Args) -> i32 {
    let mut first = 1;
    let mut stdin = None;
    if args.arg(1) == Some(b"--stdin") && args.argc > 3 {
        // SAFETY: argv[2] is a NUL-terminated string from the kernel.
        stdin = Some(unsafe { *args.argv.add(2) });
        first = 3;
    }
    if first >= args.argc {
        println!("usage: mos-run [--stdin FILE] PROGRAM [ARGS...]");
        return 2;
    }
    // SAFETY: argv holds argc valid pointers followed by a null pointer.
    let (prog, argv) = unsafe { (*args.argv.add(first), args.argv.add(first)) };
    let pid = sys(nr::CLONE, &[SIGCHLD, 0, 0, 0, 0]);
    if pid < 0 {
        println!("[run] fork failed: errno {}", -pid);
        return 126;
    }
    if pid == 0 {
        if let Some(path) = stdin {
            let fd = sys(nr::OPENAT, &[AT_FDCWD, path as usize, 0, 0]);
            if fd < 0 || sys(nr::DUP3, &[fd as usize, 0, 0]) < 0 {
                println!("[run] cannot open the stdin file: errno {}", -fd);
                return 126;
            }
            sys(nr::CLOSE, &[fd as usize]);
        }
        let e = sys(nr::EXECVE, &[prog as usize, argv as usize, args.envp as usize]);
        println!("[run] exec failed: errno {}", -e);
        return 127;
    }
    loop {
        let mut status = 0u32;
        let got = sys(nr::WAIT4, &[usize::MAX, &raw mut status as usize, 0, 0]);
        if got < 0 {
            println!("[run] wait failed: errno {}", -got);
            return 126;
        }
        if got != pid {
            continue;
        }
        let sig = status & 0x7f;
        if sig == 0 {
            let code = (status >> 8) & 0xff;
            println!("[run] exit code={code}");
            return code as i32;
        }
        println!("[run] killed by signal={sig}");
        return 128 + sig as i32;
    }
}
