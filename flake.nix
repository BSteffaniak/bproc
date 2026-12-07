{
  description = "bproc - TUI network monitor and throttler for Linux";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      flake-utils,
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };

        # Host crates build on stable (bcode's dependency graph does not
        # compile on nightly); only the eBPF programs need nightly, which
        # `cargo xtask build-ebpf` finds through BPROC_NIGHTLY_{CARGO,RUSTC}.
        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-src" ];
          # bmux_mermaid_render (through the embedded bcode) builds its
          # renderer as a wasm guest at compile time.
          targets = [ "wasm32-unknown-unknown" ];
        };

        nightlyToolchain = pkgs.rust-bin.nightly.latest.default.override {
          extensions = [
            "rust-src"
            "llvm-tools-preview"
          ];
        };

        # bpf-linker reads rustc's LLVM bitcode, so it must be built against the
        # same LLVM major as the nightly above (`rustc -vV | grep LLVM`).
        llvmPackages = pkgs.llvmPackages_23;
        bpfLinker = pkgs.bpf-linker.override { llvmPackagesForLinker = llvmPackages; };
      in
      {
        devShells.default = pkgs.mkShell {
          buildInputs = [
            # Rust toolchain
            rustToolchain

            # eBPF tooling (bpf-linker works on macOS too)
            bpfLinker
            llvmPackages.clang
            llvmPackages.llvm

            # Build dependencies
            pkgs.pkg-config
            pkgs.openssl
            pkgs.libpcap # for pnet

            # Shell
            pkgs.fish
          ]
          # Linux-only packages
          ++ pkgs.lib.optionals pkgs.stdenv.isLinux [
            pkgs.bpftools
            pkgs.nftables
          ];

          BPROC_NIGHTLY_CARGO = "${nightlyToolchain}/bin/cargo";
          BPROC_NIGHTLY_RUSTC = "${nightlyToolchain}/bin/rustc";

          shellHook = ''
            # Only exec fish if we're in an interactive shell (not running a command)
            if [ -z "$IN_NIX_SHELL_FISH" ] && [ -z "$BASH_EXECUTION_STRING" ]; then
              case "$-" in
                *i*) export IN_NIX_SHELL_FISH=1; exec fish ;;
              esac
            fi
          '';
        };
      }
    );
}
