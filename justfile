# minimal_os: run inside the dev shell (`nix develop`).

coverage_floor := "95"

# list the recipes
default:
    @just --list

# build the kernel, the test userland and the test initramfs (x86_64 | aarch64)
build arch:
    scripts/build.sh {{arch}}

# host unit tests of the portable core and the image tool
test:
    cargo test -p mos-core -p xtask

# formatting, lints (warnings are errors) and shell scripts
check:
    cargo fmt --all --check
    cargo clippy -p mos-core -p xtask --all-targets -- -D warnings
    cargo clippy -p mos-kernel -p mos-user --target x86_64-unknown-none -- -D warnings
    cargo clippy -p mos-kernel -p mos-user --target aarch64-unknown-none-softfloat -- -D warnings
    shellcheck scripts/*.sh
    cargo fmt --manifest-path apps/Cargo.toml --all --check
    cargo clippy --manifest-path apps/Cargo.toml --all-targets -- -D warnings

# line coverage of the host tests, failing below the floor
coverage:
    scripts/coverage.sh {{coverage_floor}}

# fuzz each target in fuzz/ for SECS seconds: the parsers of the portable core
# (ELF, cpio, device tree, command line, tty, path resolution). Needs rustup's
# nightly and cargo-fuzz (`cargo install cargo-fuzz`), so run it outside the
# dev shell; fuzz/README.md has the details.
fuzz secs="60":
    cd fuzz && for t in $(cargo fuzz list); do cargo fuzz run "$t" "corpus-work/$t" "corpus/$t" -- -max_total_time={{secs}} || exit 1; done

# The second script feeds console input from the host over a FIFO and checks
# that it arrives through the UART receive interrupt.

# boot under QEMU: the in-tree programs, then the console receive interrupt
qemu-test arch: (build arch)
    scripts/qemu-test.sh {{arch}}
    scripts/qemu-irq-test.sh {{arch}}

# What replaces the CI boots for now: GitHub Actions runs format, lint, tests
# and coverage only (see .github/workflows/ci.yml).

# the whole gate, locally: check, test, coverage and the QEMU boots of both architectures
gate: check test coverage (qemu-test "x86_64") (qemu-test "aarch64")
    @echo "gate: ok"

# boot under QEMU with the serial console on this terminal
run arch cmdline="init=/bin/mos-run -- /bin/selftest": (build arch)
    scripts/qemu.sh {{arch}} target/mos/{{arch}}/kernel target/mos/{{arch}}/test.cpio "{{cmdline}}"

# rust-std's example programs on the kernel (builds them and busybox with nix)
std-harness arch: (build arch)
    scripts/std-harness.sh {{arch}} "$(nix build --no-link --print-out-paths .#rust-std-examples-{{arch}})/bin" "$(nix build --no-link --print-out-paths .#busybox-{{arch}})/bin/busybox"

# the same programs on host Linux: the baseline
std-harness-host arch:
    MOS_HOST=1 scripts/std-harness.sh {{arch}} "$(nix build --no-link --print-out-paths .#rust-std-examples-{{arch}})/bin"

# embassy's executor, timers and channels on rust-std, as a program on the kernel (apps/embassy-demo)
embassy-test arch: (build arch)
    scripts/embassy-test.sh {{arch}} "$(nix build --no-link --print-out-paths .#apps-{{arch}})/bin"

# std's own test suite on the kernel, one test executable per boot (panic: abort | unwind)
stdtests arch panic="abort": (build arch)
    scripts/stdtests.sh {{arch}} "$(nix build --no-link --print-out-paths .#stdtests-{{panic}}-{{arch}})/bin" $(grep -v '^#' scripts/stdtests-skip-{{panic}})

# rust-std on the kernel: its examples, std's own tests under both panic strategies, and embassy
userland arch: (std-harness arch) (stdtests arch "abort") (stdtests arch "unwind") (embassy-test arch)
    @echo "userland {{arch}}: ok"

# the middleware multicall binary as PID 1 (mw: path of the static executable);
# with embassy="yes", its shell also runs embassy-demo
mw-test arch mw embassy="": (build arch)
    scripts/mw-test.sh {{arch}} {{mw}} {{ if embassy == "" { "" } else { "\"$(nix build --no-link --print-out-paths .#apps-" + arch + ")/bin/embassy-demo\"" } }}

# list the permissively licensed Rust files of a Linux kernel tag or tree (docs/kernel-rust/TAG)
kernel-rust src="v7.3":
    scripts/kernel-rust-inventory.sh {{src}}
