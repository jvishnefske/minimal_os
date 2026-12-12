//! Host tool for minimal_os.
//!
//! - `xtask initramfs OUT ENTRY...`: write a `newc` cpio archive. Entries:
//!   `dir/`, `dst=src` (a host file), `dst->target` (a symlink), `dst:=text`
//!   (a file with that text).
//! - `xtask kernel-rust [--all] TREE OUTDIR [LABEL]`: inventory the `.rs`
//!   files of a Linux kernel source tree into `OUTDIR/inventory.md` and
//!   `OUTDIR/inventory.tsv` (see `scripts/kernel-rust-inventory.sh`). Only
//!   permissively licensed files are listed unless `--all` is given.

use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "usage: xtask initramfs OUT ENTRY...\n       xtask kernel-rust [--all] TREE OUTDIR [LABEL]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.split_first() {
        Some((cmd, rest)) if cmd == "initramfs" && !rest.is_empty() => rest[1..]
            .iter()
            .map(|s| xtask::parse_entry(s))
            .collect::<Result<Vec<_>, _>>()
            .and_then(|entries| xtask::build_initramfs(&entries, &xtask::read_host))
            .and_then(|img| std::fs::write(&rest[0], img).map_err(|e| format!("{}: {e}", rest[0]))),
        Some((cmd, rest)) if cmd == "kernel-rust" => {
            let (filter, rest) = match rest.split_first() {
                Some((flag, tail)) if flag == "--all" => (xtask::kernel_rust::Filter::All, tail),
                _ => (xtask::kernel_rust::Filter::Permissive, rest),
            };
            if (2..=3).contains(&rest.len()) {
                let label = rest.get(2).map_or(rest[0].as_str(), String::as_str);
                xtask::kernel_rust::run(Path::new(&rest[0]), Path::new(&rest[1]), label, filter).map(|n| println!("{n} Rust files -> {}", rest[1]))
            } else {
                Err(USAGE.to_string())
            }
        }
        _ => Err(USAGE.to_string()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}
