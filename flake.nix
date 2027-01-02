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
                --replace-fail '/bin/cat' '${pkgs.coreutils}/bin/cat' \
                --replace-fail 'PATH=/usr/bin:/bin' 'PATH=${pkgs.coreutils}/bin:${pkgs.gnused}/bin'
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
                ln -s ${libkrunfw}/lib/libkrunfw.so.6 $out/lib/libkrunfw.so.6
              ''
              + lib.optionalString stdenv.isDarwin ''
                mkdir -p $out/lib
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
          inherit kumoba libkrunfw;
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
              pkgs.cargo-deny
              pkgs.shellcheck
              pkgs.actionlint
              hostPkgs.libkrunfw
            ] ++ lib.optionals stdenv.isLinux [ pkgs.glibc.static ];

            shellHook = if stdenv.isLinux then ''
              export KUMOBAD_LIBKRUNFW="${hostPkgs.libkrunfw}/lib/libkrunfw.so.6"
            '' else ''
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
