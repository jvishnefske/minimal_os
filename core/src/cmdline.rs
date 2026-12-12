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
    /// `mos.blktest=1`: exercise every block device at boot.
    pub blk_test: bool,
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
                    "blktest=1" => c.blk_test = true,
                    "console_irq=off" => c.no_console_irq = true,
                    _ => {}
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
        assert!(c.trace && !c.semihosting_exit && !c.blk_test);
        assert!(Cmdline::parse("mos.blktest=1").blk_test);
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
