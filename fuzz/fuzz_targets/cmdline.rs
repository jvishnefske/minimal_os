//! Kernel command line parsing: any text parses, and printing the result
//! back (every word quoted) parses to the same thing.
#![no_main]
#![forbid(unsafe_code)]

use libfuzzer_sys::fuzz_target;
use mos_core::cmdline::Cmdline;

/// A command line that says what `c` says. Words never contain `"` (the
/// parser removes them), so quoting each one keeps it whole.
fn print(c: &Cmdline) -> String {
    let mut words = Vec::new();
    if let Some(init) = &c.init {
        words.push(format!("init={init}"));
    }
    words.extend(c.env.iter().cloned());
    if c.semihosting_exit {
        words.push("mos.exit=semihosting".into());
    }
    if c.trace {
        words.push("mos.trace=1".into());
    }
    if c.no_console_irq {
        words.push("mos.console_irq=off".into());
    }
    if let Some(kib) = c.ramdisk {
        words.push(format!("mos.ramdisk={kib}"));
    }
    if let Some(name) = &c.irq_off {
        words.push(format!("mos.irq_off={name}"));
    }
    let mut s: Vec<String> = words.iter().map(|w| format!("\"{w}\"")).collect();
    s.push("--".into());
    s.extend(c.args.iter().map(|w| format!("\"{w}\"")));
    s.join(" ")
}

fuzz_target!(|s: &str| {
    let c = Cmdline::parse(s);
    for w in c.env.iter().chain(&c.args).chain(&c.init).chain(&c.irq_off) {
        assert!(!w.contains('"'), "quotes are removed");
    }
    for e in &c.env {
        let (k, _) = e.split_once('=').expect("environment words are KEY=value");
        assert!(!k.is_empty() && !k.contains('.'));
    }
    assert_eq!(Cmdline::parse(&print(&c)), c);
});
