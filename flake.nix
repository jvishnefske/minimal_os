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
    in
    {
      packages.${system} = {
        inherit toolchain;
        # rust-std's example programs (static, non-PIE, no libc), built from
        # the pinned revision: the M3/M4 workloads. Never committed to git.
        rust-std-examples-x86_64 = rust-std.packages.${system}.examples-x86_64;
        rust-std-examples-aarch64 = rust-std.packages.${system}.examples-aarch64;
        # static musl busybox from the binary cache (the aarch64 one is only
        # copied into an initramfs, never run on the host): the sh, echo,
        # cat and kill that rust-std's examples spawn
        busybox-x86_64 = pkgs.pkgsStatic.busybox;
        busybox-aarch64 = (import nixpkgs { system = "aarch64-linux"; }).pkgsStatic.busybox;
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
