//! `xtask initramfs OUT ENTRY...`: write a `newc` cpio archive.
//!
//! Entries: `dir/`, `dst=src` (a host file), `dst->target` (a symlink),
//! `dst:=text` (a file with that text).

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.split_first() {
        Some((cmd, rest)) if cmd == "initramfs" && !rest.is_empty() => rest[1..]
            .iter()
            .map(|s| xtask::parse_entry(s))
            .collect::<Result<Vec<_>, _>>()
            .and_then(|entries| xtask::build_initramfs(&entries, &xtask::read_host))
            .and_then(|img| std::fs::write(&rest[0], img).map_err(|e| format!("{}: {e}", rest[0]))),
        _ => Err("usage: xtask initramfs OUT ENTRY...".to_string()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}
