# Fuzzing mos-core

[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer) targets
for the parts of the portable core that read bytes from outside the kernel:
executables, the initramfs, the device tree, the command line, the console
and user paths. The harnesses are safe Rust (`#![forbid(unsafe_code)]`) and
live outside `core/`, so they do not count toward the coverage floor. This
crate has its own `[workspace]` and its own `rust-toolchain.toml` (nightly,
which cargo-fuzz needs); the rest of the repository keeps its pinned stable.

| target | what it feeds | oracle |
| --- | --- | --- |
| `elf` | `elf::parse` for both architectures | every accepted segment lies inside the file and the user address range, with matching page offsets |
| `cpio` | `cpio::Archive` | members borrow from the archive, the iteration ends; members are written back with `cpio::append` and read again unchanged |
| `fdt` | `fdt::walk`, `fdt::boot_info`, `fdt::total_size` | raw blobs: values borrow from the blob, `walk` and `boot_info` agree; blobs built from an arbitrary tree: every property is found under its node path |
| `cmdline` | `Cmdline::parse` | printing the result back (every word quoted) parses to the same thing |
| `tty` | `Tty` input, reads, `termios` changes and output | reads agree with `readable` and `pending`; `termios` round-trips through the user structure; output only adds `\r` before `\n` |
| `fs_resolve` | `Tmpfs::resolve`, `resolve_parent` on trees of directories, files, hard links and symlinks | terminates (loops end in `ELOOP`), returns live inodes, follows a final symlink when asked, and the canonical path of the result resolves back to it |

`corpus/<target>/` holds small seeds (hand-built executables, an initramfs,
QEMU `virt`-style device tree, command lines from the tests).

## Running

Outside the nix dev shell (it has no rustup or cargo-fuzz):

```sh
cargo install cargo-fuzz --locked
just fuzz 60          # every target for 60 s
cd fuzz && cargo fuzz run elf corpus-work/elf corpus/elf -- -max_total_time=60
```

New inputs go to `corpus-work/` (ignored by git). A crash is written to
`artifacts/<target>/`: reproduce it with `cargo fuzz run <target>
artifacts/<target>/crash-...`, fix `core/` and add the input as a unit test
there.

## CI

`.github/workflows/fuzz.yml` runs every target for 60 s on each pull request
and push to `main`, and for 10 minutes nightly (or as long as a manual run
asks). The grown corpus is cached between runs; crashes are uploaded as
artifacts.
