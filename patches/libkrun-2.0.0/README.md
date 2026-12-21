# Kumoba's Linux libkrun build

The Linux tarballs and Nix packages pair libkrun 2.0.0 with libkrun_init 0.1.0 and libkrunfw 6.1.1 (ABI 6). The guest agent still speaks Kumoba protocol v3. Only the worker loads these libraries. No system libraries are replaced.

## Provenance

- [libkrun v2.0.0](https://github.com/libkrun/libkrun/tree/35010041be248e17d662730b1869d249151918e2) at `35010041be248e17d662730b1869d249151918e2`, under [Apache 2.0](LICENSE.upstream).
- [Source archive](https://api.github.com/repos/libkrun/libkrun/tarball/v2.0.0) SHA-256 `4019c747f3aba923cc5ab575d8ba3669056cdced6d8a6286798c5ecd71c8ed21`.
- Cargo.lock SHA-256 before patching `13879613b8b60d04ec7f3776062ab8529a9674b740cfbc88af019fafc82cec01`, afterwards `7872ba08148f79bea89d9d20ad732c69157ec7529a2f02b66e2e6b5b37b95187`. The only additions are existing serde dependencies for krun-devices. Both libkrun and Kumoba use imago 0.2.6.
- init/init-binary/Cargo.lock SHA-256 `453e667d3cd84f0ed1ab8c345285f0597ef7e5addca83d244fd53019fbf1ecb0`.
- [Firmware release](https://github.com/libkrun/libkrunfw/releases/tag/v6.1.1). [prepare-libkrun.sh](../../scripts/prepare-libkrun.sh) pins both architecture digests.
- [Patch digests](SHA256SUMS). The patches are local to Kumoba.

## Patch order

1. `0001-close-regressions.patch` exercises combined readable/hang-up, zero credit with queued bytes, missing receive descriptors, empty EOF with zero credit, partial delivery and forwarded credit, and a write-half close. Linux observes the real epoll event. macOS supplies the combined flags to the same Unix proxy with real socket pairs.
2. `0002-zero-credit-eof.patch` peeks only when a read has no credit. EOF can still send a send-only shutdown, and buffered bytes wait for credit. This preserves upstream's half-close semantics, backpressure, descriptor refill and send budget.
3. `0003-snapshot.patch` ports Kumoba's previous KVM state code to the 2.0 VMM. It adapts the device interface and worker changes from vadik likholetov's [proposal #762](https://github.com/libkrun/libkrun/pull/762) through [2ef5670](https://github.com/libkrun/libkrun/commit/2ef5670ab0c52f13bd43b5b4e6d26cf376561bda), specifically the device changes from 24cd03c, 6f837b9 and 2ef5670. It uses serde for the transport and queue state. The patch includes the generated ffier schema and header for the new Rust methods.
4. `0004-init-workspace.patch` gives the excluded musl init binary an explicit workspace so builds nested inside Kumoba do not resolve its outer Cargo.toml. It also passes `--locked` to the nested Cargo build.
5. `0005-sparse-writes.patch` compares each page against one zero buffer and writes adjacent nonzero pages in runs of up to 1 MiB. The writer reads every page, including untouched pages backed by a previous snapshot or swap. It leaves holes for zero pages and syncs the complete image before saving VM state.
6. `0006-vmgenid.patch` adds a VM generation ID and an ACPI Generic Event Device to x86_64 Linux KVM. It uses the existing ACPI builder API and has no new dependencies.
7. `0009-virtiofs.patch` adds confined Linux passthrough devices, saves FUSE state and delays the restore handshake until all descriptors have been reopened. It includes regenerated ffier bindings. The Cargo lockfiles are unchanged.
8. `0010-check-restore.patch` validates an incoming memory move with the destination VMM before the source can be deleted.

## Host folders

The Rust runtime records device, inode and birth time for each grant. The worker requires the patched `krun_fs_device_confine` API and refuses root. The VMM pins each root with `openat2` without following symlinks. Only a dedicated request thread handles that share. Synchronous vCPU queues are disabled for these devices. Each thread enters its own Landlock domain covering filesystem rights through ABI 3, with read or read/write access to that root only. The read-only FUSE wrapper also rejects mutations. The guest sees a fixed owner, with no idmaps, writeback cache or xattrs. Guest names are single components. Special files, hard links and nested mounts are excluded.

Capture retains the live server for local resume and records lookup counts, FUSE options, next IDs, relative paths, host identities and open handles. The private saved state contains no new root grant. On restore, the VMM checks the device tag, access mode and original root, resolves relative paths beneath its pinned descriptor without crossing mounts or following symlinks, and checks each identity. It reopens handles via verified descriptors with an allowlist of status flags that excludes creation and truncation. The guest supplies offsets with I/O requests. A fork shares live host data, including changes by siblings, and inherits the same limits.

For mounted restores, `krun_vmm_builder_restore_barrier` moves the worker's stdio handshake into the VMM between device restore and queue activation. A failed reopen leaves saved RAM available for retry. A failed capture resumes the original server with its handles intact. Changes to the host files themselves are never rolled back. A deleted but open file has no safe reopen path, so close it before capture. As with an unmounted VM, a failure after the host commits and starts device I/O cannot safely replay the snapshot.

## VM generation ID

The worker enables ACPI at boot for all x86_64 Linux guests. Upstream libkrun 2.0.0 defaults to MP tables and command-line virtio discovery. With ACPI, the DSDT describes the virtio devices, `VMGENCTR` and `ACPI0013`. The generation ID occupies 16 bytes at GPA `0xdf000` in the reserved page below the RSDP. The interrupt allocator keeps GSI 23 free for the event device.

Before starting vCPUs, the VMM writes a new ID from the host's `/dev/urandom`. On every restore, including each forked child, it does this after mapping private RAM and restoring the interrupt controllers, then pulses GSI 23. The event device's `_EVT` method sends `Notify(VGEN, 0x80)`. An ID write or interrupt ioctl failure aborts VM startup. The parent and ordinary pause/resume keep their ID.

The [x86_64 config](https://github.com/libkrun/libkrunfw/blob/v6.1.1/config-libkrunfw_x86_64) already enables ACPI and `CONFIG_VMGENID=y`. In the [pinned Linux 7.3.8 kernel](https://github.com/libkrun/libkrunfw/blob/v6.1.1/Makefile), the [GED driver](https://github.com/libkrun/linux/blob/v6.1.1-7.3.8/drivers/acpi/evged.c) dispatches the interrupt. The [vmgenid driver](https://github.com/libkrun/linux/blob/v6.1.1-7.3.8/drivers/virt/vmgenid.c) reads the address from `ADDR` and calls [add_vmfork_randomness](https://github.com/libkrun/linux/blob/v6.1.1-7.3.8/drivers/char/random.c) when the ID changes. Linux mixes the ID without crediting entropy, reseeds an initialized CRNG and calls kernel notifiers. Delivery is asynchronous. Copied processes can run before the kernel handles the interrupt. This driver sends no general userspace reseed notification. The fork agent still supplies host entropy, requests a reseed and replaces a nonempty machine ID.

## Capture and restore

`0010-check-restore.patch` adds a validation mode for fleet moves. A dedicated worker resolves `kumoba_check_restore_v2` before building the VM and checks the checkpoint with the destination KVM and a disposable disk. It exits after the VMM restores CPU and device state, before resuming devices or starting vCPUs. A library without the symbol cannot validate a move.

Kumoba configures MMIO devices, an in-kernel irqchip, a NullFs init overlay and an ext4 root on a raw or qcow2 disk. The native balloon device reclaims free pages. Vsock uses CID 3, no TSI flags and only the configured Unix sockets.

Stock 2.0 queues pause and resume asynchronously. The added `krun_vmm_handle_pause_sync` and `krun_vmm_handle_resume_sync` wait for the upstream event loop to finish those operations. `krun_vmm_handle_snapshot` pauses the guest and quiesces devices before saving queues, interrupts, CPU state and sparse guest RAM. On success it leaves the VM paused. If a synchronous pause or capture fails on a running VM, the event loop waits for every vCPU to resume before returning the error. It preserves an existing pause. If an explicit resume fails, rollback fails or a device loses its queues, the VMM terminates the worker to avoid reporting a partially running guest. The block worker flushes and syncs its image. The vsock transport resets stale connections on restore.

`krun_vmm_builder_restore_from` accepts a trusted directory with `manifest.json`, `vmstate.json` and `memory.img`. Only x86_64 Linux KVM supports capture and restore. The VMM checks format 3 (format 2 lacks the device), libkrun version, architecture, CPU, vCPU count, device list and memory layout before decoding state. Restores map RAM privately so forks share clean pages. Before consuming saved RAM, the host checks for libkrun_init and waits for the worker to load its libraries and prepare the VM builder. The worker waits for the host to persist the updated manifest before starting the VM. If setup fails, fix the host libraries and retry the same hibernation. If the VMM rejects a local hibernation without host mounts after setup, Kumoba boots from the existing disk. Forks and mounted restores fail instead. Moved hibernations keep a disk rollback copy and a durable checkpoint reference until the guest agent answers and its clock is set. Before upgrading, resume old hibernations and save work to disk if you need anything held only in RAM.

Libkrun 2.0's optional parallel reads serve guest block requests. They do not read guest RAM for capture. Kumoba keeps the default serial mode. With a read pool, the block worker must stop accepting jobs, drain completions into guest memory and the used ring, and join the readers before the VMM captures the queue. Enabling it would need a guest I/O benchmark and a pause test with outstanding reads.

## Measuring capture

The [desktop smoke test](../../scripts/desktop-smoke.sh) times four hibernate and restore cycles and one live fork of a 2 GiB sandbox with Chromium open. Compare the same CLI and cycle across runs. The first capture reads anonymous RAM. Later captures include private mappings of earlier images. Each cycle writes a fresh RAM-only marker, and the test checks the restored browser field and isolation after the child writes to memory.

To time the writer alone, run the ignored `benchmark_snapshot_writer` test in a release build of the patched libkrun with the builder's features. It writes 240 KiB of data per 512 KiB of a 2 GiB mapping and times `write_memory` through file sync. With 4 KiB pages the fixture requests 4,096 writes instead of 245,760, with the same 960 MiB of data. Actual savings depend on how often zero pages break up runs.

## Reproduce

On a supported Linux host with Rust 1.99.0 and its matching musl guest target, use the [host setup script](../../scripts/prepare-linux-host.sh). It installs the build prerequisites, builds the patched libraries, verifies the firmware and writes the trusted paths to `.local/linux-host.env`. Set `KUMOBAD_LIBKRUN` to the patched libkrun.so.2 with libkrun_init.so.0 beside it, and `KUMOBAD_LIBKRUNFW` to libkrunfw.so.6 when configuring paths manually.

The [builder](../../scripts/build-libkrun-closefix.sh) verifies archive and patch digests, applies patches without fuzz, runs the device and snapshot tests and records the inputs and outputs in `.local/libkrun-closefix/patched/build-manifest.txt`. Its `stock` mode applies only the regressions and workspace fix. The empty-close and exact-credit cases should fail before the EOF fix. A build error is not evidence of a regression.

The x86_64 KVM CI job runs the guest tests in [agent_vm.rs](../../crates/kumoba/tests/agent_vm.rs), including open host file continuity, read-only enforcement, retry after path replacement, removal and replacement of the init library during hibernation, the kernel’s VM-fork reseed notice and distinct IDs in saved RAM across repeated restores and sibling forks, fork isolation, truncated RAM and downgrade of a memory manifest to the 1.x format. The release job checks the two shared objects against glibc 2.28.
