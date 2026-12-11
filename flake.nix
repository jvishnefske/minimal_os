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
