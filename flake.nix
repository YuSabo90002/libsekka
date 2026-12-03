{
  description = "libsekka — Japanese kana-kanji conversion library implementing the Sekka input model";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, fenix }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs { inherit system; };
      lib = pkgs.lib;

      # Pin the exact Rust release used by the development environment and CI.
      # nixpkgs ships a different patch release, so fenix provides this one.
      rustToolchain = (fenix.packages.${system}.toolchainOf {
        channel = "1.100.1";
        sha256 = "sha256-W3A3rtdDaQW5yOvFr5JVTfngRUCKKUqPCPIW/3aH0nM=";
      }).minimalToolchain;

      rustPlatform = pkgs.makeRustPlatform {
        cargo = rustToolchain;
        rustc = rustToolchain;
      };

      cargoToml = lib.importTOML ./Cargo.toml;

      # Arguments shared by `cargo cbuild` and `cargo cinstall`. The library
      # directory is set explicitly so that nothing lands in lib64.
      cargoCArgs = lib.escapeShellArgs [
        "--release"
        "--frozen"
        "--prefix=${placeholder "out"}"
        "--libdir=lib"
        "--target"
        pkgs.stdenv.hostPlatform.rust.rustcTarget
      ];

      libsekka = rustPlatform.buildRustPackage {
        pname = "libsekka";
        version = cargoToml.package.version;

        src = lib.cleanSource ./.;

        cargoLock.lockFile = ./Cargo.lock;

        nativeBuildInputs = [ pkgs.cargo-c ];

        # Build the C ABI (shared library, pkg-config file and header) next to
        # the regular build; the default install phase still installs the
        # sekka-dict-tool binary into the same output.
        postBuild = ''
          ${pkgs.buildPackages.rust.envVars.setEnv} cargo cbuild ${cargoCArgs}
        '';

        postInstall = ''
          ${pkgs.buildPackages.rust.envVars.setEnv} cargo cinstall ${cargoCArgs}
        '';

        meta = {
          description = cargoToml.package.description;
          homepage = cargoToml.package.repository;
          license = lib.licenses.gpl3Plus;
          mainProgram = "sekka-dict-tool";
          platforms = [ system ];
        };
      };
    in
    {
      packages.${system} = {
        inherit libsekka;
        default = libsekka;
      };
    };
}
