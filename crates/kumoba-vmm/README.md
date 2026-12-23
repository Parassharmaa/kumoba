# kumoba-vmm

[![crates.io](https://img.shields.io/crates/v/kumoba-vmm)](https://crates.io/crates/kumoba-vmm)
[![docs.rs](https://img.shields.io/docsrs/kumoba-vmm)](https://docs.rs/kumoba-vmm)
[![License](https://img.shields.io/crates/l/kumoba-vmm)](https://github.com/Parassharmaa/kumoba/blob/main/LICENSE)

The in-tree Rust virtual machine monitor behind kumoba's Linux sandboxes. Boots Linux microVMs directly on KVM (x86_64 and ARM64) and Apple Hypervisor.framework (ARM64) with virtio-blk, virtio-fs, virtio-vsock, virtio-console, virtio-rng, virtio-balloon, and snapshot/restore, with key memory-layout, DMA-bounds, and device state-machine invariants formally verified in Verus.

Most users interact with kumoba through the [`kumoba`](https://crates.io/crates/kumoba) library or the [`kumobad`](https://crates.io/crates/kumobad) daemon rather than depending on this crate directly.
