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
      rust-overlay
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
          sha256 = "bbe49a97488feeda3fbec9fed5cac2193ee022e352ab2745f709ed64d5d622db";
        };
        aarch64-linux = {
          asset = "libkrunfw-aarch64.tgz";
          dir = "aarch64-linux-gnu";
          sha256 = "025c0b6459acaa2d737193e075dbab98f33051b3e269168dc689560904439e17";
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
            targets = toolchainToml.toolchain.targets ++ [ guestTargets.${system} ];
          };

          rustPlatform = pkgs.makeRustPlatform {
            cargo = rustToolchain;
            rustc = rustToolchain;
          };

          libkrun = stdenv.mkDerivation (finalAttrs: {
            pname = "kumoba-libkrun";
            version = "2.0.0";

            src = pkgs.fetchurl {
              name = "libkrun-${finalAttrs.version}.tar.gz";
              url = "https://api.github.com/repos/libkrun/libkrun/tarball/v${finalAttrs.version}";
              sha256 = "4019c747f3aba923cc5ab575d8ba3669056cdced6d8a6286798c5ecd71c8ed21";
            };

            patches = [
              ./patches/libkrun-2.0.0/0001-close-regressions.patch
              ./patches/libkrun-2.0.0/0002-zero-credit-eof.patch
              ./patches/libkrun-2.0.0/0003-snapshot.patch
              ./patches/libkrun-2.0.0/0004-init-workspace.patch
              ./patches/libkrun-2.0.0/0005-sparse-writes.patch
              ./patches/libkrun-2.0.0/0006-vmgenid.patch
              ./patches/libkrun-2.0.0/0009-virtiofs.patch
              ./patches/libkrun-2.0.0/0010-check-restore.patch
              ./patches/libkrun-2.0.0/0011-arm-snapshot.patch
            ];

            # krun-init is a separate musl workspace with its own lockfile.
            cargoDeps = pkgs.symlinkJoin {
              name = "libkrun-vendor";
              paths = [
                (rustPlatform.fetchCargoVendor {
                  inherit (finalAttrs) src patches;
                  hash = "sha256-l6K2XEdAg+JDX7bJUh8C/X79GYFIYS7UuWw4F2jpwRc=";
                })
                (rustPlatform.fetchCargoVendor {
                  inherit (finalAttrs) src patches;
                  cargoRoot = "init/init-binary";
                  hash = "sha256-llkeTuSaOnFNWYMM1A0nVXGTu5kSxOpC6l2qeLGpb38=";
                })
              ];
            };

            nativeBuildInputs = [
              rustPlatform.cargoSetupHook
              pkgs.pkg-config
              rustToolchain
            ] ++ lib.optionals stdenv.isDarwin [ pkgs.darwin.sigtool ];

            buildInputs = lib.optionals stdenv.isLinux [
              pkgs.glibc
              pkgs.glibc.static
              pkgs.zstd
            ];

            doCheck = true;

            buildPhase = ''
              runHook preBuild
              touch init/init-binary/src/lib.rs
              cargo build -p libkrun --release --locked --offline --features blk,ffi
              ${lib.optionalString stdenv.isDarwin ''
                RUSTFLAGS="-C linker=rust-lld" cargo build --locked --offline --release \
                  --manifest-path init/init-binary/Cargo.toml --bin krun-init \
                  --target aarch64-unknown-linux-musl --target-dir "$PWD/target/init"
                export KRUN_INIT_BINARY_PATH="$PWD/target/init/aarch64-unknown-linux-musl/release/krun-init"
              ''}
              cargo build -p krun-init-blob --release --locked --offline --no-default-features --features ffi,libkrun-via-cdylib/ffier-dynlookup
              runHook postBuild
            '';

            checkPhase = ''
              runHook preCheck
              cargo test -p krun-devices --locked --offline --features blk close_regressions -- --test-threads=1
              ${if stdenv.isLinux then ''
                cargo test -p krun-devices --locked --offline --features blk
              '' else ''
                cargo test -p krun-devices --locked --offline --features blk snapshot
                cargo test -p krun-hvf --locked --offline vtimer_tests
              ''}
              cargo test -p libkrun --locked --offline --features blk,ffi snapshot
              runHook postCheck
            '';

            installPhase = ''
              runHook preInstall
              mkdir -p $out/lib
              ${if stdenv.isLinux then ''
                install -m 0644 target/release/libkrun.so $out/lib/libkrun.so.2
                install -m 0644 target/release/libkrun_init.so $out/lib/libkrun_init.so.0
                ln -s libkrun.so.2 $out/lib/libkrun.so
              '' else ''
                install -m 0644 target/release/libkrun.dylib $out/lib/libkrun.2.dylib
                install -m 0644 target/release/libkrun_init.dylib $out/lib/libkrun_init.0.dylib
              ''}
              runHook postInstall
            '';

            meta = {
              description = "Patched libkrun 2.0.0 built for kumoba";
              homepage = "https://github.com/libkrun/libkrun";
              license = lib.licenses.asl20;
              platforms = supportedSystems;
            };
          });

          libkrunfw =
            if stdenv.isLinux then
              let
                fw = libkrunfwInfo.${system};
              in
              stdenv.mkDerivation {
                pname = "kumoba-libkrunfw";
                version = "6.1.1";

                src = pkgs.fetchurl {
                  url = "https://github.com/libkrun/libkrunfw/releases/download/v6.1.1/${fw.asset}";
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
                  install -m 0644 lib/${fw.dir}/libkrunfw.so.6 $out/lib/libkrunfw.so.6
                  ln -s libkrunfw.so.6 $out/lib/libkrunfw.so
                  runHook postInstall
                '';

                meta = {
                  description = "Prebuilt libkrunfw 6.1.1 kernel payload for kumoba";
                  homepage = "https://github.com/libkrun/libkrunfw";
                  license = lib.licenses.gpl2Only;
                  platforms = [
                    "x86_64-linux"
                    "aarch64-linux"
                  ];
                };
              }
            else
              stdenv.mkDerivation {
                pname = "kumoba-libkrunfw";
                version = "6.1.1";
                src = pkgs.fetchurl {
                  url = "https://github.com/libkrun/libkrunfw/releases/download/v6.1.1/libkrunfw-prebuilt-aarch64.tgz";
                  sha256 = "5fcb9f1c9f988644cf75e5e0f631245119b842fb60eee3b2378742a6bc620e8b";
                };
                buildFlags = [ "libkrunfw.6.dylib" ];
                installPhase = ''
                  mkdir -p $out/lib
                  install -m 0644 libkrunfw.6.dylib $out/lib/
                '';
                meta.license = lib.licenses.gpl2Only;
              };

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
                ln -s ${libkrun}/lib/libkrun.so.2 $out/lib/libkrun.so.2
                ln -s ${libkrun}/lib/libkrun_init.so.0 $out/lib/libkrun_init.so.0
                ln -s ${libkrunfw}/lib/libkrunfw.so.6 $out/lib/libkrunfw.so.6
              ''
              + lib.optionalString stdenv.isDarwin ''
                mkdir -p $out/lib
                ln -s ${libkrun}/lib/libkrun.2.dylib $out/lib/
                ln -s ${libkrun}/lib/libkrun_init.0.dylib $out/lib/
                ln -s ${libkrunfw}/lib/libkrunfw.6.dylib $out/lib/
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
          inherit kumoba libkrun libkrunfw;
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
          hostPkgs = self.packages.${system};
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
              hostPkgs.libkrun
              hostPkgs.libkrunfw
            ] ++ lib.optionals stdenv.isLinux [ pkgs.glibc.static ];

            shellHook = if stdenv.isLinux then ''
              export KUMOBAD_LIBKRUN="${hostPkgs.libkrun}/lib/libkrun.so.2"
              export KUMOBAD_LIBKRUNFW="${hostPkgs.libkrunfw}/lib/libkrunfw.so.6"
            '' else ''
              export KUMOBAD_LIBKRUN="${hostPkgs.libkrun}/lib/libkrun.2.dylib"
              export KUMOBAD_LIBKRUNFW="${hostPkgs.libkrunfw}/lib/libkrunfw.6.dylib"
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
