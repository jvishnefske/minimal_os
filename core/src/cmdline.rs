//! The kernel command line, parsed the way Linux does it.
//!
//! `init=/path` names the first program. Words after a lone `--` are its
//! arguments. Before the `--`, a word of the form `mos.<key>=<value>` is a
//! kernel option, any other `KEY=value` becomes an environment variable of
//! init, and anything else is ignored. Double quotes group a word with
//! spaces (`"mos.arg=two words"` or `mos.arg="two words"`).

use alloc::string::String;
use alloc::vec::Vec;

/// A parsed command line.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Cmdline {
    /// `init=`: path of the first program.
    pub init: Option<String>,
    /// Words after `--`: arguments for init.
    pub args: Vec<String>,
    /// `KEY=value` words: init's environment.
    pub env: Vec<String>,
    /// `mos.exit=semihosting`: report init's exit status through ARM
    /// semihosting (needs `-semihosting` on the QEMU command line).
    pub semihosting_exit: bool,
    /// `mos.trace=1`: log every syscall on the console.
    pub trace: bool,
    /// `mos.ramdisk=KIB`: add a RAM disk of that many KiB as the next
    /// block device (`/dev/blkN`).
    pub ramdisk: Option<u64>,
    /// `mos.irq_off=NAME`: leave the interrupt line registered under NAME
    /// (as `/proc/interrupts` shows it) masked at the controller. Whatever
    /// waits for that device then waits for ever: the QEMU tests use it as
    /// the negative control that shows block I/O is interrupt driven.
    pub irq_off: Option<String>,
    /// `mos.console_irq=off`: leave the console receive interrupt disabled.
    /// Console input is then never delivered (there is no polling
    /// fallback); the QEMU tests use it as the negative control that shows
    /// input is interrupt driven.
    pub no_console_irq: bool,
}

/// Split on spaces outside double quotes; the quotes are removed.
fn words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in s.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            ' ' | '\t' | '\n' if !quoted => {
                if any {
                    out.push(core::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

impl Cmdline {
    /// Parse a command line.
    pub fn parse(s: &str) -> Cmdline {
        let mut c = Cmdline::default();
        let mut rest = false;
        for w in words(s) {
            if rest {
                c.args.push(w);
            } else if w == "--" {
                rest = true;
            } else if let Some(v) = w.strip_prefix("init=") {
                c.init = Some(v.into());
            } else if let Some(opt) = w.strip_prefix("mos.") {
                match opt {
                    "exit=semihosting" => c.semihosting_exit = true,
                    "trace=1" => c.trace = true,
                    "console_irq=off" => c.no_console_irq = true,
                    _ => {
                        if let Some(kib) = opt.strip_prefix("ramdisk=") {
                            c.ramdisk = kib.parse().ok();
                        } else if let Some(name) = opt.strip_prefix("irq_off=") {
                            c.irq_off = Some(name.into());
                        }
                    }
                }
            } else if w.split_once('=').is_some_and(|(k, _)| !k.is_empty() && !k.contains('.')) {
                c.env.push(w);
            }
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_arguments_and_environment() {
        let c = Cmdline::parse("console=ttyS0 init=/bin/mos-run HOME=/from/env mos.trace=1 quiet -- /bin/args-env one \"two words\"");
        assert_eq!(c.init.as_deref(), Some("/bin/mos-run"));
        assert_eq!(c.args, ["/bin/args-env", "one", "two words"]);
        assert_eq!(c.env, ["console=ttyS0", "HOME=/from/env"]);
        assert!(c.trace && !c.semihosting_exit);
        assert_eq!((c.ramdisk, c.irq_off), (None, None));
        let c = Cmdline::parse("mos.ramdisk=32 mos.irq_off=virtio0");
        assert_eq!((c.ramdisk, c.irq_off.as_deref()), (Some(32), Some("virtio0")));
        assert_eq!(Cmdline::parse("mos.ramdisk=lots").ramdisk, None);
    }

    #[test]
    fn quotes_group_and_may_be_empty() {
        assert_eq!(words("a \"b c\" d=\"e f\"  \"\""), ["a", "b c", "d=e f", ""]);
        let c = Cmdline::parse("mos.exit=semihosting \"RUST_STD_TEST=a b\" mos.unknown=1 virtio.x=1");
        assert!(c.semihosting_exit && !c.no_console_irq);
        assert_eq!(c.env, ["RUST_STD_TEST=a b"]);
        assert!(Cmdline::parse("mos.console_irq=off init=/bin/x").no_console_irq);
        assert_eq!(Cmdline::parse(""), Cmdline::default());
    }
}
