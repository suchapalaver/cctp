{
  description = "Development shell for the cctp Rust CLI";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    { nixpkgs, rust-overlay, ... }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
    in
    {
      devShells = forAllSystems (
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ (import rust-overlay) ];
          };
          toolchain = (builtins.fromTOML (builtins.readFile ./rust-toolchain.toml)).toolchain;
          rust =
            assert toolchain.channel == "stable";
            pkgs.rust-bin.fromRustupToolchain toolchain;
        in
        {
          default = pkgs.mkShell {
            passthru.rustVersion = rust.version;
            packages =
              with pkgs;
              [
                rust
                cmake
                pkg-config
                stdenv.cc
              ]
              ++ lib.optionals stdenv.hostPlatform.isLinux [
                libusb1
                udev
              ];

            # Keep rust-analyzer on the same sysroot/src as this shell's rustc.
            RUST_SRC_PATH = "${rust}/lib/rustlib/src/rust/library";
          };
        }
      );
    };
}
