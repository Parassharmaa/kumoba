---
title: How it works
description: "How kumoba runs each sandbox as a VM with its own kernel: the kumobad daemon, a kumoba-worker VMM process per VM, the guest agent, disks, network proxy and live view."
---

![Your code calls kumobad over HTTP. kumobad starts one kumoba-worker per sandbox, and each worker boots a VM with its own kernel and talks to the kumoba-guest agent inside it over vsock. Each sandbox's disk comes from an image.](/how-it-works.svg)

## In brief

- **Your code** uses the `kumoba` CLI, the TypeScript SDK, the Rust library or plain HTTP. They all talk to one daemon, on a Unix socket or a loopback port, or over TLS from [another machine](/guide/remote-daemon).
- **kumobad**, the daemon, keeps track of every sandbox, holds secrets in memory, signs browser links and keeps the access log. For each sandbox you start, it starts a worker.
- **kumoba-worker** boots one VM with Kumoba's built-in Rust VMM (`kumoba-vmm`), on KVM on Linux or Hypervisor.framework on macOS, and runs that VM's network proxy.
- **The VM** has its own kernel and its own disk, and no network card: its traffic goes through the worker's proxy, which applies the sandbox's network rules and logs every connection.
- **kumoba-guest**, the guest agent, is the first process in the VM. It runs commands and reads and writes files for the host, over vsock.
- **An image** is a disk to boot from. The `default` image is Debian with Python, Node, Chromium and a desktop. A sandbox's disk starts as a clone of the image, or a thin layer over it, so creating a sandbox doesn't copy the whole image.

A sandbox lives through `create` (its disk is made), `start` (a worker boots the VM), `exec`, `shell` and file calls, `stop` (the VM shuts down and the disk stays) and `delete`. `kumoba run` does all of it in one call. A [macOS sandbox](/guide/macos) works the same way, with Apple's Virtualization framework in place of the Linux VMM.

The rest of this page goes into detail.

## Processes

- **kumobad** is the daemon. It keeps sandbox state, serves the HTTP API, and every 30 seconds stops idle sandboxes and deletes expired ones.
- **kumoba-worker** runs once per running VM. It embeds Kumoba's built-in VMM, boots the VM and hosts that VM's egress proxy. If the daemon dies, the worker shuts its VM down.
- **kumoba-guest** is the first process inside each VM. It runs commands, reads and writes files, and opens tunnels to guest ports for the host. It also offers a proxy on `127.0.0.1:3128`, so tools inside the VM reach the network without a network card.

Host and guest talk over vsock with length-prefixed JSON frames. Each operation opens its own connection, so a long command never blocks a file read. The protocol is version 4; a guest with another version is refused.

## Disks

An image is a raw ext4 filesystem. kumobad keeps one private, read-only shared base copy of each image version under `runtime/bases/`:

- On filesystems that support copy-on-write clones (APFS, XFS, Btrfs), the base copy is a zero-cost clone.
- On filesystems without cloning (such as ext4), kumobad copies the allocated blocks once per image version.

### Per-sandbox storage

How each sandbox gets its disk depends on the host filesystem (`GET /v1/info` reports the active mode as `diskMode`):

- **Copy-on-write layers (`layer`)**: Used on macOS and on Linux filesystems without reflinks. Each sandbox gets a qcow2 layer over the shared base copy, so reads come from the base and writes go only to the layer. Creating a sandbox takes milliseconds and uses only the bytes it writes. macOS uses layers rather than APFS clones because APFS serializes first-write and clone-free operations (~0.2 s each for the `default` image), which previously stalled concurrent creates and deletes.
- **Clones (`reflink`)**: Used on XFS and Btrfs, where each sandbox disk is a direct clone of the shared base copy and costs nothing until the guest writes.
- **Full copies (`copy`)**: Set `KUMOBAD_DISK_MODE=copy` to copy the entire image for every sandbox.

kumobad prepares shared base copies in the background unless doing so would leave less than `KUMOBAD_MIN_FREE_DISK_MIB` plus 2 GiB free. Once an image changes, the old shared copy is freed automatically when the last sandbox using it is deleted.

### Crash recovery and snapshots

kumoba pre-writes all layer metadata tables itself so the VMM only fills in entries without relocating metadata. If a VM is killed ungracefully, kumoba validates and rebuilds cluster counts before the next boot and refuses to boot a layer with unexpected table layouts.

Snapshots remain raw images: snapshotting a layered sandbox flattens its layer onto a copy of the base disk, and restoring a snapshot links its disk as a shared base without copying it. Stopped sandboxes keep their disks until deleted.

## Network

A guest has no network device. Its traffic goes through the worker's proxy, which applies the sandbox's policy (`open`, `allowlist` or `blocked`) and always refuses private addresses. TLS stays end to end, except for hosts with a secret: the proxy terminates those with a per-daemon CA that the guest trusts, so it can add the secret to the request. See [Control network access](/guide/network) and [How secrets work](/secrets).

Every connection attempt goes to an access log under the state directory, marked allowed, denied, or failed when an allowed destination could not be reached. kumobad keeps 72 hours of it.

## Previews

A preview link is a signed token for one sandbox, port and expiry. Requests to it are relayed to the guest port, WebSockets included. Browsers load previews from a separate listener so pages from a sandbox never share the API's origin.

## Live view

`kumoba-view` runs inside the guest next to the desktop and listens on loopback. A browser reaches it through a preview link, like any other guest port.

- It waits for the X server to report a change, then reads only the changed rows through shared memory.
- It keeps a copy of what the browser shows. Each frame is the difference from that copy: areas that moved, pixels coded exactly, and blocks of busy content coded with loss. Lossy blocks are sent exactly once they stop changing.
- The browser decodes frames with the same Rust code, built as WebAssembly, and draws one whole frame per screen refresh.
- The browser acknowledges every frame. From the delay of those acknowledgements the engine sets how many frames may be on the way and how many bytes a second it may send.

A macOS sandbox has nothing inside it that may read the screen, so its engine runs on the host.

- `kumoba-worker` puts the VM's display in a window that is never shown. When asked, it copies the current frame into shared memory, and it passes key and pointer events to the VM's keyboard and pointer.
- `kumobad` starts `kumoba-view-host` on the first desktop link. It reads frames from the worker, encodes them the same way, and serves the viewer on a socket in the sandbox's private directory.
- The desktop link's token says it is a live view, and `kumobad` relays it to that socket instead of a guest port. The engine exits when the sandbox stops.
- The worker also sends the pointer shape macOS sets, read from the same hidden view. For paste, copy and characters the US keyboard layout lacks, it reads and writes the signed-in user's clipboard by running `pbcopy` and `pbpaste` through the guest agent.


## State directory

```
<KUMOBAD_STATE_DIR>/
  meta/<id>.json        sandbox metadata
  preview.key           key that signs preview links
  access/               access log, one file per hour
  runtime/
    bases/              one shared copy of each image version
    sandboxes/<id>/     disk or layer, worker socket, console log
    snapshots/<id>/     snapshot disks
```

Secrets live only in the daemon's memory. Clients send them again after a restart.

## Platforms

- **macOS** uses Hypervisor.framework and Kumoba's built-in ARM64 VMM for Linux guests (with kernel GICv3 on macOS 15+ for pause, hibernate and fork). The worker is signed with the hypervisor and virtualization entitlements.
- **Linux** uses KVM (`x86_64` and `arm64`) with Kumoba's built-in Verus-verified Rust VMM and `libkrunfw` 6.1.1 as the guest kernel payload. The worker attaches a balloon device for free-page reclamation and maps only the agent and egress vsock channels, with no guest NIC exposed.
