{
  description = "Fast VM sandboxes for AI agents";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
    }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];

      forAllSystems =
        f:
        nixpkgs.lib.genAttrs supportedSystems (
          system:
          let
            pkgs = import nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            };
          in
          f { inherit system pkgs; }
        );

      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      version = cargoToml.workspace.package.version;

      toolchainToml = builtins.fromTOML (builtins.readFile ./rust-toolchain.toml);
      rustVersion = toolchainToml.toolchain.channel;

      libkrunfwInfo = {
        x86_64-linux = {
          asset = "libkrunfw-x86_64.tgz";
          dir = "x86_64-linux-gnu";
          sha256 = "25a5554137dcc11dd71246627264f67539154ee783aa8450acfa79139e802e64";
        };
        aarch64-linux = {
          asset = "libkrunfw-aarch64.tgz";
          dir = "aarch64-linux-gnu";
          sha256 = "c031d9b582b766b921701e2427c0feb318e63c38207796ef196b613f311de98e";
        };
      };

      guestTargets = {
        x86_64-linux = "x86_64-unknown-linux-musl";
        aarch64-linux = "aarch64-unknown-linux-musl";
        aarch64-darwin = "aarch64-unknown-linux-musl";
      };

      mkPackages =
        { system, pkgs }:
        let
          inherit (pkgs) lib stdenv;

          rustToolchain = pkgs.rust-bin.stable.${rustVersion}.minimal.override {
            extensions = toolchainToml.toolchain.components;
            targets = toolchainToml.toolchain.targets;
          };

          rustPlatform = pkgs.makeRustPlatform {
            cargo = rustToolchain;
            rustc = rustToolchain;
          };

          libkrun =
            if stdenv.isLinux then
              stdenv.mkDerivation (finalAttrs: {
                pname = "kumoba-libkrun";
                version = "1.19.8";

                src = pkgs.fetchFromGitHub {
                  owner = "libkrun";
                  repo = "libkrun";
                  tag = "v${finalAttrs.version}";
                  hash = "sha256-JcMkgtoNlY2cK32ZjlyGCne2gIWXTSqQSEiOadUSd4E=";
                };

                patches = [
                  ./patches/libkrun-1.19.8/0001-close-regressions.patch
                  ./patches/libkrun-1.19.8/0002-drain-before-reset.patch
                  ./patches/libkrun-1.19.8/0003-snapshot.patch
                ];

                cargoDeps = rustPlatform.fetchCargoVendor {
                  inherit (finalAttrs) src patches;
                  hash = "sha256-vaZsZ2rwHuCrvP5iB/ZP7I48W6V7tz1RaySMHVG69DY=";
                };

                nativeBuildInputs = [
                  rustPlatform.cargoSetupHook
                  pkgs.pkg-config
                  rustToolchain
                ];

                buildInputs = [
                  pkgs.glibc
                  pkgs.glibc.static
                  pkgs.zstd
                ];

                doCheck = true;

                buildPhase = ''
                  runHook preBuild
                  cargo build -p libkrun --release --locked --offline --features blk
                  runHook postBuild
                '';

                checkPhase = ''
                  runHook preCheck
                  cargo test -p krun-devices --locked --offline --features blk close_regressions -- --test-threads=1
                  cargo test -p krun-devices --locked --offline --features blk
                  cargo test -p krun-vmm --locked --offline --features blk snapshot
                  runHook postCheck
                '';

                installPhase = ''
                  runHook preInstall
                  mkdir -p $out/lib
                  install -m 0644 target/release/libkrun.so $out/lib/libkrun.so.1
                  ln -s libkrun.so.1 $out/lib/libkrun.so
                  runHook postInstall
                '';

                meta = {
                  description = "Patched libkrun 1.19.8 built for kumoba";
                  homepage = "https://github.com/libkrun/libkrun";
                  license = lib.licenses.asl20;
                  platforms = [
                    "x86_64-linux"
                    "aarch64-linux"
                  ];
                };
              })
            else
              null;

          libkrunfw =
            if stdenv.isLinux then
              let
                fw = libkrunfwInfo.${system};
              in
              stdenv.mkDerivation {
                pname = "kumoba-libkrunfw";
                version = "5.6.4";

                src = pkgs.fetchurl {
                  url = "https://github.com/containers/libkrunfw/releases/download/v5.6.4/${fw.asset}";
                  inherit (fw) sha256;
                };

                sourceRoot = ".";
                dontConfigure = true;
                dontBuild = true;
                dontStrip = true;
                dontPatchELF = true;

                installPhase = ''
                  runHook preInstall
                  mkdir -p $out/lib
                  install -m 0644 lib/${fw.dir}/libkrunfw.so.5 $out/lib/libkrunfw.so.5
                  ln -s libkrunfw.so.5 $out/lib/libkrunfw.so
                  runHook postInstall
                '';

                meta = {
                  description = "Prebuilt libkrunfw 5.6.4 kernel payload for kumoba";
                  homepage = "https://github.com/containers/libkrunfw";
                  license = lib.licenses.gpl2Only;
                  platforms = [
                    "x86_64-linux"
                    "aarch64-linux"
                  ];
                };
              }
            else
              null;

          kumoba = rustPlatform.buildRustPackage {
            pname = "kumoba";
            inherit version;

            src = self;

            cargoLock = {
              lockFile = ./Cargo.lock;
            };

            postPatch = ''
              substituteInPlace crates/kumobad/src/testing.rs \
                --replace-fail '/bin/sleep' '${pkgs.coreutils}/bin/sleep' \
                --replace-fail '/bin/cat' '${pkgs.coreutils}/bin/cat'
              substituteInPlace crates/kumobad/src/service/tests.rs \
                --replace-fail '/bin/sleep' '${pkgs.coreutils}/bin/sleep'
              substituteInPlace crates/kumobad/src/warm.rs \
                --replace-fail '/usr/bin/false' '${pkgs.coreutils}/bin/false'
            '';

            nativeBuildInputs = lib.optionals stdenv.isDarwin [
              pkgs.darwin.sigtool
            ];

            cargoBuildFlags = [
              "-p"
              "kumobad"
            ]
            ++ lib.optionals stdenv.isDarwin [
              "-p"
              "kumoba-view"
            ];

            cargoTestFlags = [
              "-p"
              "kumobad"
              "--bins"
            ];

            postInstall =
              lib.optionalString stdenv.isLinux ''
                mkdir -p $out/lib
                ln -s ${libkrun}/lib/libkrun.so.1 $out/lib/libkrun.so.1
                ln -s ${libkrunfw}/lib/libkrunfw.so.5 $out/lib/libkrunfw.so.5
              ''
              + lib.optionalString stdenv.isDarwin ''
                mv $out/bin/kumoba-view $out/bin/kumoba-view-host
              '';

            postFixup = lib.optionalString stdenv.isDarwin ''
              codesign --force --sign - --entitlements ${./scripts/hvf-entitlements.plist} $out/bin/kumoba-worker
            '';

            meta = {
              description = "Fast VM sandboxes for AI agents";
              homepage = "https://kumoba.dev";
              license = lib.licenses.asl20;
              mainProgram = "kumoba";
              platforms = supportedSystems;
            };
          };
        in
        {
          default = kumoba;
          inherit kumoba;
        }
        // lib.optionalAttrs stdenv.isLinux {
          inherit libkrun libkrunfw;
        };
    in
    {
      packages = forAllSystems mkPackages;

      apps = forAllSystems (
        { system, ... }:
        let
          pkg = self.packages.${system}.kumoba;
        in
        {
          default = {
            type = "app";
            program = "${pkg}/bin/kumoba";
          };
          kumoba = {
            type = "app";
            program = "${pkg}/bin/kumoba";
          };
          kumobad = {
            type = "app";
            program = "${pkg}/bin/kumobad";
          };
        }
      );

      devShells = forAllSystems (
        { system, pkgs }:
        let
          inherit (pkgs) lib stdenv;
          guestTarget = guestTargets.${system};
          devRust = pkgs.rust-bin.stable.${rustVersion}.minimal.override {
            extensions = toolchainToml.toolchain.components;
            targets = toolchainToml.toolchain.targets ++ [ guestTarget ];
          };
          linuxPkgs = self.packages.${system};
        in
        {
          default = pkgs.mkShell {
            packages = [
              devRust
              pkgs.nodejs_22
              pkgs.zstd
              pkgs.e2fsprogs
              pkgs.pkg-config
              pkgs.python3
              pkgs.git
              pkgs.curl
              pkgs.patch
              pkgs.cargo-deny
              pkgs.shellcheck
              pkgs.actionlint
            ]
            ++ lib.optionals stdenv.isLinux [
              pkgs.glibc.static
              linuxPkgs.libkrun
              linuxPkgs.libkrunfw
            ];

            shellHook = lib.optionalString stdenv.isLinux ''
              export KUMOBAD_LIBKRUN="${linuxPkgs.libkrun}/lib/libkrun.so.1"
              export KUMOBAD_LIBKRUNFW="${linuxPkgs.libkrunfw}/lib/libkrunfw.so.5"
            '';
          };
        }
      );

      checks = forAllSystems (
        { system, ... }:
        {
          kumoba = self.packages.${system}.kumoba;
        }
      );
    };
}
