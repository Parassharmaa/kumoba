---
title: Formal verification
description: "How kumoba uses Verus to mathematically prove VM isolation, virtio DMA bounds, host-folder confinement, snapshot safety, egress blocks and secret redaction on every commit."
---

kumoba uses [Verus](https://github.com/verus-lang/verus) to write mathematical specifications directly alongside the Rust code that guards the host-guest boundary. On every commit, the [`verus proofs`](https://github.com/Parassharmaa/kumoba/actions/workflows/ci.yml) CI job translates those functions and their specifications into logic and asks the Z3 SMT solver to prove that the implementation cannot violate them at compile time, with zero runtime overhead.

## Why verify the boundary

When an AI agent runs untrusted code inside a sandbox, host safety depends on the small boundary layer between the VM and the host machine: memory maps, virtual device rings, shared-folder path checks, outbound network filters, and secret redaction. Verifying those invariants mathematically complements testing and code review:

- **Coding-agent users**: host folders cannot be escaped via crafted paths or symlinks, secrets cannot leak out of streaming responses, and outbound traffic cannot reach private networks or cloud metadata endpoints.
- **Platform and infrastructure engineers**: kumoba's built-in Rust VMM (`kumoba-vmm`) carries machine-checked invariants for memory layout, virtqueues, vsock credits, block bounds, and snapshots without external `libkrun` C patches to maintain.
- **Security reviewers and enterprise teams**: every proof is open source, checked automatically in CI on every pull request, and reproducible locally in under two minutes.

## What is proved today

The workspace verifies **976 proof obligations with 0 errors** across five crates:

| Area | Crate / Modules | What Verus proves |
| --- | --- | --- |
| **Guest memory & IRQs** | `kumoba-vmm` (`layout.rs`, `kernel.rs`, `cmdline.rs`) | Every x86_64 and ARM64 RAM region, kernel segment, ACPI/FDT window, VMGenID page and `virtio-mmio` slot is page-aligned, overflow-free, pairwise disjoint and assigned a unique GSI or SPI. |
| **Virtio transport & DMA** | `kumoba-vmm` (`virtio/mmio.rs`, `virtio/queue.rs`, `virtio/blk.rs`) | Split-virtqueue descriptor chains terminate within queue length, never index out of bounds, never DMA outside guest RAM, and every 512-byte disk sector request stays within image capacity. |
| **Vsock flow control** | `kumoba-vmm` (`virtio/vsock/state.rs`) | Credit accounting (`buf_alloc`, `fwd_cnt`, `tx_cnt`) never overflows or underflows, stream tables stay bounded, and zero-credit shutdowns still deliver EOF cleanly. |
| **Host-folder confinement** | `kumoba-vmm` (`virtio/fs/policy.rs`) | FUSE lookups reject `/` and traversal components (`.`, `..`), read-only mounts refuse every mutating open flag, and inode/handle tables obey hard ceilings. |
| **Snapshots & restore barrier** | `kumoba-vmm` (`lifecycle.rs`, `snapshot/sparse.rs`, `snapshot/format.rs`, `lib.rs`) | Snapshots run only while all vCPUs are parked, coalesced sparse runs cover every non-zero guest page exactly once, and manifest validation rejects mismatched architecture, vCPU count, RAM size or format version before memory is mapped. |
| **ARM64 trap & register decoding** | `kumoba-vmm` (`backend/arm64/decode.rs`, `backend/arm64/regs.rs`) | `ESR_EL2` MMIO access width (1/2/4/8 bytes), register index (`Rt`), direction and PSCI function classification decode cleanly without out-of-range shifts or casts. |
| **Network egress blocks** | `kumoba` (`egress/address.rs`) | The always-blocked IPv4/IPv6 check refuses exactly loopback, link-local, cloud metadata and embedded IPv4 forms (IPv4-mapped, IPv4-compatible, SIIT, NAT64, 6to4), regardless of sandbox policy. |
| **Streaming secret redaction** | `kumoba` (`secrets/scrub.rs`) | Single-pass streaming replacement finds the leftmost-longest match and never flushes an undecided secret prefix across chunk boundaries. |
| **Checkpoints & episode resets** | `kumoba` (`checkpoint/state.rs`) | Checkpoint state transitions refuse deletion while any sandbox disk reference or live `mmap` mapping is held, forbid reusing a deleted checkpoint state, and prove that reusing a covering running slot across an in-place reset (or releasing it on failure) preserves admission ledger soundness without overflow or underflow. |
| **Port proxy & wildcard preview policy** | `kumobad` (`preview_policy.rs`) | Header filtering strips hop-by-hop headers, `X-Kumoba-Preview-Token`, `X-Kumoba-Forwarded-Authorization`, and daemon bearer `Authorization` so credentials never leak to guests; wildcard subdomain host parsing rejects apex/look-alike/multi-label spoofing and is injective; bootstrap `Set-Cookie` headers never emit `Domain=` (strictly host-only); and token claims strictly bind sandbox id, port, control access, and expiry. |
| **Live-view codec & daemon limits** | `kumoba-view-codec`, `kumobad`, `kumoba-protocol` | Screen diff encoding/decoding bounds, daemon admission/rate limits and protocol framing invariants hold across all inputs. |

## What is outside the proof boundary

Formal verification is strongest when its assumptions are stated plainly. The following components form the **Trusted Computing Base (TCB)** and are verified by testing, OS confinement and code review rather than Verus proofs:

- **Hardware and host hypervisor**: CPU virtualization (Intel VT-x, AMD-V, ARM64 EL2), Linux KVM (`/dev/kvm`) and Apple's `Hypervisor.framework` / Virtualization framework.
- **Guest Linux kernel**: the prebuilt `libkrunfw` kernel payload running inside each sandbox.
- **OS kernel confinement primitives**: Linux `openat2(RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH)`, `statx`, Landlock ABI 3, and macOS Seatbelt profiles.
- **Isolated `unsafe` FFI and mmap boundary**: `kumoba-vmm` confines its `unsafe` blocks strictly to KVM/HVF syscalls, guest RAM `mmap` slices and the small macOS Apple silicon SIMD register shim.
- **Standard Rust libraries, compiler and Verus/Z3 toolchain**.

## Verify it yourself

Anyone can re-check every proof from a clean checkout:

```sh
bash scripts/verify.sh
```

`scripts/verify.sh` downloads the pinned Verus release into `.local/verus` and verifies `kumoba-protocol`, `kumoba-vmm`, `kumoba`, `kumoba-view-codec` and `kumobad`. Normal `cargo build` ignores proof code completely, so verification adds zero runtime cost.

See also the [security model](/security) and [how kumoba works](/architecture).
