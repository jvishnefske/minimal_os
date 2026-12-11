//! The smallest user program: prints its arguments and exits 0.

#![no_std]
#![no_main]

use mos_user::{Args, println};

#[unsafe(no_mangle)]
fn mos_main(args: &Args) -> i32 {
    println!("hello from user mode");
    for i in 1..args.argc {
        println!("arg {i}: {}", core::str::from_utf8(args.arg(i).unwrap_or(b"")).unwrap_or("?"));
    }
    0
}
