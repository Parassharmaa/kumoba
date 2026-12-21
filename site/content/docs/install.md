---
title: Install options
description: "Every way to install kumoba: the install script, a pinned version, release tarballs, cargo or npm for the CLI and TypeScript SDK, and host requirements."
---

The [getting started guide](/getting-started) uses the installer. These are all the ways to get kumoba.

| What | How |
| --- | --- |
| Daemon, CLI and an image | `curl -fsSL https://kumoba.dev/install.sh \| bash` |
| A specific version | Add `KUMOBA_VERSION=@version@` before `bash` |
| A small test image instead | Add `KUMOBA_IMAGE=test` (5 MB Alpine) |
| The files by hand | A tarball and an image from the [latest release](https://github.com/Parassharmaa/kumoba/releases/latest), checked against `SHA256SUMS` |
| Daemon and CLI from source | `cargo install kumobad` |
| Daemon and CLI with Nix | `nix profile install github:Parassharmaa/kumoba`, or `nix run github:Parassharmaa/kumoba#kumobad` |
| CLI through npm | `npm install -g kumoba`, or `npx kumoba <command>` |
| TypeScript SDK | `npm install kumoba` |
| Rust library | `cargo add kumoba` |

The release and Nix flake include the patched libkrun, libkrun_init and libkrunfw. On macOS they also include a signed `kumoba-worker` and `kumoba-view-host`.

## Requirements

| Host | Needs |
| --- | --- |
| macOS 14 or later, Apple silicon | `brew install zstd` |
| Linux, x86_64 or arm64, glibc 2.28 or later (RHEL 8, Ubuntu 20.04 and newer) | Write access to `/dev/kvm`, and `zstd`. The release includes the libkrun build kumoba needs. |

For a manual installation on a Mac, libkrun 2 requires `libkrun_init.0.dylib` next to `libkrun.2.dylib` and libkrunfw 6. You can keep an existing libkrun 1.x installation with libkrunfw 5 for ordinary boots. To hibernate or fork Linux sandboxes on ARM, use the bundled libraries on a host with a kernel GICv3. On Apple silicon that requires macOS 15 or later.

> [!WARNING]
> Before [upgrading](/guide/upgrade), resume hibernated guests on the original host and save work to disk. An incompatible local x86_64 Linux snapshot can fall back to the existing disk, losing running processes and files held only in RAM.

You need about 2 GB of free disk for the `default` image. `scripts/check-host.sh` in the repository checks a machine and estimates how many sandboxes fit in its memory.

## Sign the worker after `cargo install` (macOS)

The worker needs the Hypervisor.framework entitlement for Linux sandboxes and the Virtualization.framework entitlement for macOS sandboxes. The release build already has both; a `cargo install`ed one needs signing:

```sh
cat > hvf.plist <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>com.apple.security.hypervisor</key><true/><key>com.apple.security.virtualization</key><true/></dict></plist>
PLIST
codesign --force --sign - --entitlements hvf.plist "$(which kumoba-worker)"
```

## Build the live view engine for macOS sandboxes

The [live view of a macOS sandbox](/guide/macos#see-the-screen) is served by `kumoba-view-host`, which `kumobad` starts from the directory it is in. The release build includes it. It is not on crates.io, so after `cargo install` build it from the repository:

```sh
git clone https://github.com/Parassharmaa/kumoba && cd kumoba
cargo build --release -p kumoba-view
cp target/release/kumoba-view "$(dirname "$(which kumobad)")/kumoba-view-host"
```

Linux sandboxes don't need it: their engine is inside the image.
