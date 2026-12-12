{
  description = "minimal_os: a Rust kernel that runs static *-unknown-linux-none executables under QEMU";

  inputs = {
    # rust-std (the real Rust std on Linux without libc) supplies the test
    # userland; pinned by flake.lock. Its nixpkgs and rust-overlay are reused
    # so QEMU and the toolchains come from one pinned set.
    rust-std.url = "github:jvishnefske/rust-std";
    nixpkgs.follows = "rust-std/nixpkgs";
    rust-overlay.follows = "rust-std/rust-overlay";
  };

  outputs = { self, nixpkgs, rust-overlay, rust-std }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs { inherit system; overlays = [ rust-overlay.overlays.default ]; };
      # the stable toolchain pinned in rust-toolchain.toml, with the two
      # bare-metal targets, rustfmt, clippy and llvm-tools (rust-lld, llvm-cov)
      toolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;

      # apps/ (embassy-demo) on rust-std's std: its pinned nightly, its
      # patched std sources, and an offline cargo whose crates are std's
      # own plus those of apps/Cargo.lock
      rs = rust-std.packages.${system};
      appsVendor = pkgs.symlinkJoin {
        name = "mos-apps-vendor";
        paths = [ "${rs.std-src}/library/vendor" (pkgs.rustPlatform.importCargoLock { lockFile = ./apps/Cargo.lock; }) ];
      };
      appsCargoConfig = pkgs.writeText "config.toml" ''
        [source.crates-io]
        replace-with = "vendored"

        [source.vendored]
        directory = "${appsVendor}"

        [net]
        offline = true
      '';
      appsFor = triple: targetArg: pkgs.stdenv.mkDerivation {
        name = "mos-apps-${triple}";
        src = pkgs.lib.fileset.toSource {
          root = ./apps;
          fileset = pkgs.lib.fileset.unions [ ./apps/Cargo.toml ./apps/Cargo.lock ./apps/embassy-demo ];
        };
        nativeBuildInputs = [ rs.toolchain ];
        # static binaries: nothing for fixup (strip, patchelf) to do
        dontFixup = true;
        buildPhase = ''
          export CARGO_HOME=$TMPDIR/cargo-home
          mkdir -p $CARGO_HOME
          cp ${appsCargoConfig} $CARGO_HOME/config.toml
          export LINUX_NONE_STD_SRC=${rs.std-src}
          export __CARGO_TESTS_ONLY_SRC_ROOT=${rs.std-src}/library
          cargo build --release --locked --config ${rust-std}/linux-none.toml --target ${targetArg}
        '';
        installPhase = ''
          mkdir -p $out/bin
          find target/${triple}/release -maxdepth 1 -type f -executable -exec cp {} $out/bin/ \;
        '';
      };

      # rust-std's example programs, built as its own harness builds them
      # (cargo's dev profile; its flake builds them in release mode): the
      # backtrace cases of scripts/std-harness.sh expect every frame, which
      # optimization folds away, and symbolize names and file:line from
      # the executable's own DWARF. Only `backtrace` keeps its debug info,
      # so that all of them fit one initramfs.
      examplesFor = triple: targetArg: pkgs.stdenv.mkDerivation {
        name = "mos-rust-std-examples-${triple}";
        src = rust-std;
        nativeBuildInputs = [ rs.toolchain pkgs.llvmPackages.bintools-unwrapped ];
        dontFixup = true;
        buildPhase = ''
          export CARGO_HOME=$TMPDIR/cargo-home
          mkdir -p $CARGO_HOME
          cp ${rs.cargo-config} $CARGO_HOME/config.toml
          export LINUX_NONE_STD_SRC=${rs.std-src}
          export __CARGO_TESTS_ONLY_SRC_ROOT=${rs.std-src}/library
          export CARGO_PROFILE_DEV_DEBUG=limited
          cd apps
          cargo build -p examples -p fuzzee --target ${targetArg}
        '';
        installPhase = ''
          mkdir -p $out/bin
          find target/${triple}/debug -maxdepth 1 -type f -executable -exec cp {} $out/bin/ \;
          find $out/bin -type f ! -name backtrace -exec llvm-strip --strip-debug {} +
        '';
      };

      # std's own integration tests (rust-std's apps/stdtests: the
      # library/std/tests of its patched tree) as libtest executables, built
      # but not run, for the kernel to run (scripts/stdtests.sh). `abort`
      # builds them with -Zpanic-abort-tests (every test in a child process of
      # the test binary), `unwind` with panic=unwind (every test on a thread).
      stdtestsFor = triple: targetArg: panic: pkgs.stdenv.mkDerivation {
        name = "mos-stdtests-${panic}-${triple}";
        src = rust-std;
        nativeBuildInputs = [ rs.toolchain pkgs.jq ];
        dontFixup = true;
        buildPhase = ''
          export CARGO_HOME=$TMPDIR/cargo-home
          mkdir -p $CARGO_HOME target/linux-none
          cp ${rs.cargo-config} $CARGO_HOME/config.toml
          ln -s ${rs.std-src} target/linux-none/std-src
          export LINUX_NONE_STD_SRC=${rs.std-src}
          export __CARGO_TESTS_ONLY_SRC_ROOT=${rs.std-src}/library
          cd apps
          flags=(--target ${targetArg} -p stdtests --no-run --message-format=json)
          if [ ${panic} = unwind ]; then
            flags+=(-Zbuild-std=std,panic_abort,panic_unwind,test
              -Zbuild-std-features=compiler-builtins-mem,backtrace,panic-unwind
              --config 'profile.dev.panic="unwind"'
              --config 'target.${triple}.rustflags=["-Cpanic=unwind"]')
          else
            flags+=(-Zbuild-std=std,panic_abort,test -Zpanic-abort-tests)
          fi
          cargo test "''${flags[@]}" > build.json
        '';
        # each test target under its own name
        installPhase = ''
          mkdir -p $out/bin
          jq -r 'select(.reason == "compiler-artifact" and .profile.test and .executable != null)
            | "\(.target.name) \(.executable)"' build.json |
          while read -r name exe; do cp "$exe" "$out/bin/$name"; done
        '';
      };
    in
    {
      packages.${system} = {
        inherit toolchain;
        # rust-std's example programs (static, non-PIE, no libc), built from
        # the pinned revision: the M3/M4 workloads. Never committed to git.
        rust-std-examples-x86_64 = examplesFor "x86_64-unknown-linux-none" "x86_64-unknown-linux-none";
        rust-std-examples-aarch64 = examplesFor "aarch64-unknown-linux-none" "../targets/aarch64-unknown-linux-none.json";
        # static musl busybox from the binary cache (the aarch64 one is only
        # copied into an initramfs, never run on the host): the sh, echo,
        # cat and kill that rust-std's examples spawn
        busybox-x86_64 = pkgs.pkgsStatic.busybox;
        busybox-aarch64 = (import nixpkgs { system = "aarch64-linux"; }).pkgsStatic.busybox;
        # apps/ built for the kernel: embassy-demo
        apps-x86_64 = appsFor "x86_64-unknown-linux-none" "x86_64-unknown-linux-none";
        apps-aarch64 = appsFor "aarch64-unknown-linux-none" "${rust-std}/targets/aarch64-unknown-linux-none.json";
        # std's own test suite, for scripts/stdtests.sh
        stdtests-abort-x86_64 = stdtestsFor "x86_64-unknown-linux-none" "x86_64-unknown-linux-none" "abort";
        stdtests-unwind-x86_64 = stdtestsFor "x86_64-unknown-linux-none" "x86_64-unknown-linux-none" "unwind";
        stdtests-abort-aarch64 = stdtestsFor "aarch64-unknown-linux-none" "../targets/aarch64-unknown-linux-none.json" "abort";
        stdtests-unwind-aarch64 = stdtestsFor "aarch64-unknown-linux-none" "../targets/aarch64-unknown-linux-none.json" "unwind";
      };

      devShells.${system}.default = pkgs.mkShell {
        packages = [
          toolchain
          pkgs.qemu
          pkgs.just
          pkgs.shellcheck
          pkgs.strace
        ];
      };
    };
}
