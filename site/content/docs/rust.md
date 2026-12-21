---
title: Rust
description: Use the kumoba Rust crate to boot VM sandboxes directly from Rust without the daemon, with an example that boots an image, runs a command and exits.
---

The [`kumoba`](https://crates.io/crates/kumoba) crate runs VMs directly, without the daemon. It needs the `kumoba-worker` binary, which the installer and `cargo install kumobad` provide.

```sh
cargo add kumoba
```

The repository's [`hello.rs`](https://github.com/Parassharmaa/kumoba/blob/main/crates/kumoba/examples/hello.rs) example boots an image, runs a command and exits:

```sh
cargo run --release -p kumoba --example hello -- ~/.kumoba/bin/kumoba-worker ~/.kumoba/images/default.raw
```

## Upgrade the worker and runtime together

The guest wire protocol stays at v3. Memory snapshots and the host-to-worker restore handshake are separate from that protocol. Before updating the binaries or VM libraries, [save any work held in RAM](/guide/upgrade).

If you construct `kumoba_protocol::WorkerConfig` directly, include its new `mount_ids` field. Use `Vec::new()` for an unmounted guest. For mounted guests, let the runtime capture and check root identities when you configure `SandboxConfig::mounts` or call `Sandbox::set_mounts` while stopped.

On [x86_64 Linux with Landlock](/guide/sandboxes#pause-hibernate-and-fork), `Runtime::fork` copies the sandbox disk and shares the original host folders with the same access modes. A write to a shared folder is visible to the host and siblings. If a saved file cannot be reopened, restore the original file before retrying. A cross-host memory transfer rejects mounted guests.

API documentation is on [docs.rs/kumoba](https://docs.rs/kumoba). To talk to a running daemon from Rust instead, use its [HTTP API](/http-api).
