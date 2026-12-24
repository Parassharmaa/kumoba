//! Linux ARM64 (`aarch64`) KVM backend with `GICv3`, FDT, PL011/PL031,
//! parked-vCPU pause/snapshot/restore barrier, and multi-vCPU execution loop.

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub mod snapshot;

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
mod runtime {
    use super::snapshot::{
        Arm64KvmVcpuState, Arm64KvmVmState, KVM_REG_ARM64_TIMER_CNT, capture_vcpu_state,
        capture_vgic_state, read_mpidr, restore_vcpu_state, restore_vgic_state,
        restore_virtual_counter,
    };
    use crate::{
        ControlCommand, Result, VmmConfig, VmmError,
        backend::{
            IrqController,
            arm64::{Arm64MmioBus, fdt::build_arm64_fdt},
        },
        cmdline::build_linux_cmdline,
        kernel::KernelPayload,
        layout::{
            ARM64_GIC_NR_IRQS, ARM64_GICD_BASE, ARM64_GICR_BASE, ARM64_MAX_VCPUS,
            Arm64MmioAllocator, Arm64RamLayout, MIB, plan_aarch64_ram,
        },
        lifecycle::{VmLifecycle, VmPhase},
        snapshot::{
            advise_guest_memory_dontdump,
            format::{ARCH_AARCH64_KVM, SNAPSHOT_FORMAT_VERSION, SnapshotManifest, VMM_ENGINE_ID},
            load_snapshot_dir, map_memory_image_private, write_snapshot_dir_with_options,
        },
        virtio::{
            balloon::VirtioBalloon,
            blk::VirtioBlk,
            console::VirtioConsole,
            mmio::{MmioTransport, VirtioDevice},
            rng::VirtioRng,
            vsock::{GUEST_CID, VirtioVsock, VsockUnixPort},
        },
    };
    use kvm_bindings::{
        KVM_ARM_IRQ_NUM_MASK, KVM_ARM_IRQ_TYPE_SHIFT, KVM_ARM_IRQ_TYPE_SPI, KVM_ARM_VCPU_POWER_OFF,
        KVM_ARM_VCPU_PSCI_0_2, KVM_DEV_ARM_VGIC_CTRL_INIT, KVM_DEV_ARM_VGIC_GRP_ADDR,
        KVM_DEV_ARM_VGIC_GRP_CTRL, KVM_DEV_ARM_VGIC_GRP_NR_IRQS, KVM_REG_ARM_CORE, KVM_REG_ARM64,
        KVM_REG_SIZE_U64, KVM_VGIC_V3_ADDR_TYPE_DIST, KVM_VGIC_V3_ADDR_TYPE_REDIST,
        kvm_create_device, kvm_device_attr, kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_V3,
        kvm_userspace_memory_region, kvm_vcpu_init,
    };
    use kvm_ioctls::{DeviceFd, Kvm, VcpuExit as KvmExit, VcpuFd, VmFd};
    use std::{
        io::Write,
        path::Path,
        sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };
    use vm_memory::{
        Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion as _,
    };

    // ARM64 core register KVM_SET_ONE_REG IDs (`user_pt_regs` u32 word offsets).
    #[allow(clippy::cast_lossless)]
    const REG_X0: u64 = KVM_REG_ARM64 | KVM_REG_SIZE_U64 | (KVM_REG_ARM_CORE as u64);
    #[allow(clippy::cast_lossless)]
    const REG_PC: u64 = KVM_REG_ARM64 | KVM_REG_SIZE_U64 | (KVM_REG_ARM_CORE as u64) | 0x40;
    #[allow(clippy::cast_lossless)]
    const REG_PSTATE: u64 = KVM_REG_ARM64 | KVM_REG_SIZE_U64 | (KVM_REG_ARM_CORE as u64) | 0x42;
    /// EL1h with DAIF masked (`D | A | I | F | EL1h = 0x3c5`).
    const PSR_EL1H_DAIF: u64 = 0x3c5;

    /// Decision returned by the host across the ARM64 restore barrier.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Arm64RestoreDecision {
        /// Validate-only (`check-restore`): exit cleanly without starting vCPUs.
        CheckOnly,
        /// Commit restore and release parked vCPUs.
        Commit,
    }

    /// KVM ARM64 `GICv3` SPI interrupt controller.
    pub struct KvmArm64IrqController {
        vm: Arc<VmFd>,
    }

    impl IrqController for KvmArm64IrqController {
        fn trigger_irq(&self, spi: u32) -> Result<()> {
            let irq_num = (spi + 32) & KVM_ARM_IRQ_NUM_MASK;
            let kvm_irq = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT) | irq_num;
            self.vm
                .set_irq_line(kvm_irq, true)
                .map_err(|e| VmmError::Hypervisor(format!("ARM64 set_irq_line({spi}, 1): {e}")))?;
            self.vm
                .set_irq_line(kvm_irq, false)
                .map_err(|e| VmmError::Hypervisor(format!("ARM64 set_irq_line({spi}, 0): {e}")))?;
            Ok(())
        }
    }

    struct CoordState {
        lifecycle: VmLifecycle,
        pause_requested: bool,
        shutdown: bool,
        paused_count: usize,
        exited_count: usize,
        capture_epoch: u64,
        captured_vcpus: Vec<Result<Arm64KvmVcpuState>>,
        tids: Vec<libc::pthread_t>,
    }

    struct Arm64VcpuCoordinator {
        vcpu_count: usize,
        pause_flag: AtomicBool,
        shutdown_flag: AtomicBool,
        state: Mutex<CoordState>,
        cv: Condvar,
    }

    impl Arm64VcpuCoordinator {
        fn new(vcpu_count: u8, lifecycle: VmLifecycle) -> Self {
            Self {
                vcpu_count: usize::from(vcpu_count),
                pause_flag: AtomicBool::new(false),
                shutdown_flag: AtomicBool::new(false),
                state: Mutex::new(CoordState {
                    lifecycle,
                    pause_requested: false,
                    shutdown: false,
                    paused_count: 0,
                    exited_count: 0,
                    capture_epoch: 0,
                    captured_vcpus: Vec::new(),
                    tids: Vec::with_capacity(usize::from(vcpu_count)),
                }),
                cv: Condvar::new(),
            }
        }

        fn kick_others(tids: &[libc::pthread_t], skip_self: bool) {
            // SAFETY: `pthread_self()` is always safe on the current thread.
            let me = unsafe { libc::pthread_self() };
            for &tid in tids {
                if skip_self && tid == me {
                    continue;
                }
                // SAFETY: `tid` belongs to a live vCPU thread in this process.
                unsafe {
                    let _ = libc::pthread_kill(tid, libc::SIGUSR1);
                }
            }
        }

        fn signal_shutdown(&self) {
            self.shutdown_flag.store(true, Ordering::Release);
            if let Ok(mut st) = self.state.lock() {
                st.shutdown = true;
                st.lifecycle.mark_stopped();
                let tids = st.tids.clone();
                self.cv.notify_all();
                drop(st);
                Self::kick_others(&tids, true);
            }
        }
    }

    /// Thread-safe synchronous control handle for a running [`Arm64KvmMicroVm`].
    #[derive(Clone)]
    pub struct Arm64KvmHandle {
        gic: Arc<DeviceFd>,
        mem: Arc<GuestMemoryMmap>,
        backing_memory: Option<Arc<std::fs::File>>,
        memory_mib: u32,
        vcpu_count: u8,
        bus: Arc<Arm64MmioBus>,
        coord: Arc<Arm64VcpuCoordinator>,
    }

    impl Arm64KvmHandle {
        /// Executes a synchronous [`ControlCommand`].
        ///
        /// # Errors
        ///
        /// Returns an error if the requested pause, resume, or snapshot operation fails.
        pub fn handle_command(&self, cmd: ControlCommand) -> Result<()> {
            match cmd {
                ControlCommand::Pause => self.pause(),
                ControlCommand::Resume => self.resume(),
                ControlCommand::Snapshot(dir) => self.snapshot(&dir),
                ControlCommand::SnapshotEphemeral(dir) => self.snapshot_with_sync(&dir, false),
                ControlCommand::Balloon(mib) => self.set_balloon_mib(mib),
            }
        }

        /// Adjusts the guest memory balloon target in MiB (`0` deflates fully).
        ///
        /// # Errors
        /// Returns [`VmmError::InvalidConfig`] if `target_mib >= memory_mib`, or
        /// propagates any bus/IRQ failure.
        pub fn set_balloon_mib(&self, target_mib: u32) -> Result<()> {
            let pages =
                crate::virtio::balloon::validate_balloon_target_mib(target_mib, self.memory_mib)?;
            self.bus.set_balloon_pages(pages)
        }

        /// Synchronously pauses all ARM64 vCPUs and quiesces devices.
        ///
        /// # Errors
        ///
        /// Returns an error if the VM is in an incompatible lifecycle phase, stops
        /// while pausing, or device quiesce fails.
        pub fn pause(&self) -> Result<()> {
            {
                let mut st = self
                    .coord
                    .state
                    .lock()
                    .map_err(|_| VmmError::Hypervisor("coordinator mutex poisoned".into()))?;
                if st.lifecycle.phase() == VmPhase::Paused {
                    return Ok(());
                }
                if st.shutdown || !st.lifecycle.begin_pause() {
                    return Err(VmmError::Hypervisor(format!(
                        "cannot pause ARM64 VM in phase {:?}",
                        st.lifecycle.phase()
                    )));
                }
                st.pause_requested = true;
                self.coord.pause_flag.store(true, Ordering::Release);

                while st.paused_count < self.coord.vcpu_count && !st.shutdown {
                    let tids = st.tids.clone();
                    drop(st);
                    Arm64VcpuCoordinator::kick_others(&tids, false);
                    st =
                        self.coord.state.lock().map_err(|_| {
                            VmmError::Hypervisor("coordinator mutex poisoned".into())
                        })?;
                    if st.paused_count >= self.coord.vcpu_count || st.shutdown {
                        break;
                    }
                    let (next_st, _) = self
                        .coord
                        .cv
                        .wait_timeout(st, Duration::from_millis(5))
                        .map_err(|_| VmmError::Hypervisor("coordinator mutex poisoned".into()))?;
                    st = next_st;
                }
                if st.shutdown {
                    st.lifecycle.mark_stopped();
                    return Err(VmmError::Hypervisor(
                        "ARM64 VM stopped while pausing".into(),
                    ));
                }
            }

            if let Err(err) = self.bus.pause_all() {
                let resumed = self.bus.resume_all().is_ok();
                if let Ok(mut st) = self.coord.state.lock() {
                    st.lifecycle.rollback_failed_pause(resumed);
                    if resumed {
                        st.pause_requested = false;
                        self.coord.pause_flag.store(false, Ordering::Release);
                    } else {
                        st.shutdown = true;
                        self.coord.shutdown_flag.store(true, Ordering::Release);
                    }
                    self.coord.cv.notify_all();
                }
                return Err(err);
            }

            let mut st = self
                .coord
                .state
                .lock()
                .map_err(|_| VmmError::Hypervisor("coordinator mutex poisoned".into()))?;
            let _ = st.lifecycle.finish_pause();
            Ok(())
        }

        /// Synchronously resumes all devices and parked ARM64 vCPUs.
        ///
        /// # Errors
        ///
        /// Returns an error if the VM is not paused or device resume fails.
        pub fn resume(&self) -> Result<()> {
            {
                let st = self
                    .coord
                    .state
                    .lock()
                    .map_err(|_| VmmError::Hypervisor("coordinator mutex poisoned".into()))?;
                if st.lifecycle.phase() == VmPhase::Running {
                    return Ok(());
                }
                if st.lifecycle.phase() != VmPhase::Paused {
                    return Err(VmmError::Hypervisor(format!(
                        "cannot resume ARM64 VM in phase {:?}",
                        st.lifecycle.phase()
                    )));
                }
            }

            if let Err(err) = self.bus.resume_all() {
                if let Ok(mut st) = self.coord.state.lock() {
                    let _ = st.lifecycle.resume(false);
                    st.shutdown = true;
                    self.coord.shutdown_flag.store(true, Ordering::Release);
                    self.coord.cv.notify_all();
                }
                return Err(err);
            }

            let mut st = self
                .coord
                .state
                .lock()
                .map_err(|_| VmmError::Hypervisor("coordinator mutex poisoned".into()))?;
            let _ = st.lifecycle.resume(true);
            st.pause_requested = false;
            self.coord.pause_flag.store(false, Ordering::Release);
            self.coord.cv.notify_all();
            Ok(())
        }

        /// Captures a complete sparse ARM64 KVM snapshot into `dir`.
        ///
        /// # Errors
        ///
        /// Returns an error if pausing the VM, capturing vCPU/VGIC/device state,
        /// or writing the snapshot files fails.
        pub fn snapshot(&self, dir: &Path) -> Result<()> {
            self.snapshot_with_sync(dir, true)
        }

        fn snapshot_with_sync(&self, dir: &Path, sync: bool) -> Result<()> {
            let already_paused = {
                let st = self
                    .coord
                    .state
                    .lock()
                    .map_err(|_| VmmError::Hypervisor("coordinator mutex poisoned".into()))?;
                st.lifecycle.phase() == VmPhase::Paused
            };
            if !already_paused {
                self.pause()?;
            }
            match self.capture_while_paused(dir, already_paused, sync) {
                Ok(()) => {
                    let mut st =
                        self.coord.state.lock().map_err(|_| {
                            VmmError::Hypervisor("coordinator mutex poisoned".into())
                        })?;
                    let _ = st.lifecycle.finish_snapshot_ok();
                    Ok(())
                }
                Err(err) => {
                    let resumed = if already_paused {
                        false
                    } else {
                        self.bus.resume_all().is_ok()
                    };
                    if let Ok(mut st) = self.coord.state.lock() {
                        st.lifecycle.finish_snapshot_err(resumed);
                        if !already_paused {
                            if resumed {
                                st.pause_requested = false;
                                self.coord.pause_flag.store(false, Ordering::Release);
                            } else {
                                st.shutdown = true;
                                self.coord.shutdown_flag.store(true, Ordering::Release);
                            }
                            self.coord.cv.notify_all();
                        }
                    }
                    Err(err)
                }
            }
        }

        fn capture_while_paused(&self, dir: &Path, already_paused: bool, sync: bool) -> Result<()> {
            let vcpus =
                {
                    let mut st =
                        self.coord.state.lock().map_err(|_| {
                            VmmError::Hypervisor("coordinator mutex poisoned".into())
                        })?;
                    if !st.lifecycle.begin_snapshot(already_paused) {
                        return Err(VmmError::Hypervisor(format!(
                            "cannot capture ARM64 snapshot in phase {:?}",
                            st.lifecycle.phase()
                        )));
                    }
                    st.captured_vcpus.clear();
                    st.capture_epoch = st.capture_epoch.wrapping_add(1);
                    self.coord.cv.notify_all();
                    while st.captured_vcpus.len() < self.coord.vcpu_count && !st.shutdown {
                        st = self.coord.cv.wait(st).map_err(|_| {
                            VmmError::Hypervisor("coordinator mutex poisoned".into())
                        })?;
                    }
                    if st.shutdown {
                        return Err(VmmError::Hypervisor(
                            "ARM64 VM stopped during snapshot".into(),
                        ));
                    }
                    let drained = std::mem::take(&mut st.captured_vcpus);
                    let mut states = Vec::with_capacity(drained.len());
                    for item in drained {
                        states.push(item?);
                    }
                    states.sort_by_key(|v| v.id);
                    states
                };

            let virtual_counter = vcpus
                .first()
                .and_then(|cpu| {
                    cpu.regs
                        .iter()
                        .find(|&&(id, _)| id == KVM_REG_ARM64_TIMER_CNT)
                        .and_then(|(_, bytes)| bytes.as_slice().try_into().ok())
                        .map(u64::from_le_bytes)
                })
                .ok_or_else(|| {
                    VmmError::Hypervisor("missing CNTVCT_EL0 in captured ARM64 vCPU0 state".into())
                })?;
            let mpidrs: Vec<u64> = vcpus.iter().map(|c| c.mpidr).collect();
            let gic = capture_vgic_state(&self.gic, &mpidrs)?;
            let (pl011, pl031) = self.bus.snapshot_peripherals()?;
            let devices = self.bus.snapshot_all()?;
            let vmstate = Arm64KvmVmState {
                virtual_counter,
                vcpus,
                gic,
                pl011,
                pl031,
                devices,
            };
            let manifest = SnapshotManifest {
                manifest_version: SNAPSHOT_FORMAT_VERSION,
                vmm: VMM_ENGINE_ID.to_string(),
                arch_id: ARCH_AARCH64_KVM,
                vcpus: self.vcpu_count,
                memory_mib: self.memory_mib,
                device_ids: self.bus.device_ids(),
                has_vmgenid: false,
                memory_bytes: u64::from(self.memory_mib) * MIB,
            };
            write_snapshot_dir_with_options(
                dir,
                &manifest,
                &vmstate,
                &self.mem,
                self.backing_memory.as_deref(),
                sync,
            )
        }
    }

    /// Assembled Linux ARM64 KVM microVM.
    pub struct Arm64KvmMicroVm {
        vm: Arc<VmFd>,
        gic: Arc<DeviceFd>,
        mem: Arc<GuestMemoryMmap>,
        backing_memory: Option<Arc<std::fs::File>>,
        memory_mib: u32,
        vcpu_count: u8,
        bus: Arc<Arm64MmioBus>,
        vcpus: Vec<(u8, VcpuFd)>,
        coord: Arc<Arm64VcpuCoordinator>,
    }

    type ConsoleSink = Arc<Mutex<Box<dyn Write + Send>>>;

    impl Arm64KvmMicroVm {
        fn create_vgic_v3(vm: &VmFd) -> Result<DeviceFd> {
            let mut create = kvm_create_device {
                type_: kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_V3,
                fd: 0,
                flags: 0,
            };
            let gic = vm
                .create_device(&mut create)
                .map_err(|e| VmmError::Hypervisor(format!("KVM_CREATE_DEVICE(VGICv3): {e}")))?;

            let dist = ARM64_GICD_BASE;
            gic.set_device_attr(&kvm_device_attr {
                group: KVM_DEV_ARM_VGIC_GRP_ADDR,
                attr: u64::from(KVM_VGIC_V3_ADDR_TYPE_DIST),
                addr: std::ptr::addr_of!(dist) as u64,
                flags: 0,
            })
            .map_err(|e| VmmError::Hypervisor(format!("VGICv3 DIST addr: {e}")))?;

            let redist = ARM64_GICR_BASE;
            gic.set_device_attr(&kvm_device_attr {
                group: KVM_DEV_ARM_VGIC_GRP_ADDR,
                attr: u64::from(KVM_VGIC_V3_ADDR_TYPE_REDIST),
                addr: std::ptr::addr_of!(redist) as u64,
                flags: 0,
            })
            .map_err(|e| VmmError::Hypervisor(format!("VGICv3 REDIST addr: {e}")))?;

            let nr_irqs = ARM64_GIC_NR_IRQS;
            gic.set_device_attr(&kvm_device_attr {
                group: KVM_DEV_ARM_VGIC_GRP_NR_IRQS,
                attr: 0,
                addr: std::ptr::addr_of!(nr_irqs) as u64,
                flags: 0,
            })
            .map_err(|e| VmmError::Hypervisor(format!("VGICv3 NR_IRQS: {e}")))?;

            gic.set_device_attr(&kvm_device_attr {
                group: KVM_DEV_ARM_VGIC_GRP_CTRL,
                attr: u64::from(KVM_DEV_ARM_VGIC_CTRL_INIT),
                addr: 0,
                flags: 0,
            })
            .map_err(|e| VmmError::Hypervisor(format!("VGICv3 INIT: {e}")))?;
            Ok(gic)
        }

        fn init_vcpus(vm: &VmFd, vcpu_count: u8) -> Result<Vec<(u8, VcpuFd)>> {
            let mut kvi = kvm_vcpu_init::default();
            vm.get_preferred_target(&mut kvi)
                .map_err(|e| VmmError::Hypervisor(format!("KVM_ARM_PREFERRED_TARGET: {e}")))?;

            let mut vcpus = Vec::with_capacity(usize::from(vcpu_count));
            for id in 0..vcpu_count {
                let fd = vm
                    .create_vcpu(u64::from(id))
                    .map_err(|e| VmmError::Hypervisor(format!("KVM_CREATE_VCPU({id}): {e}")))?;
                let mut init = kvi;
                init.features[0] |= 1 << KVM_ARM_VCPU_PSCI_0_2;
                if id > 0 {
                    init.features[0] |= 1 << KVM_ARM_VCPU_POWER_OFF;
                }
                fd.vcpu_init(&init)
                    .map_err(|e| VmmError::Hypervisor(format!("KVM_ARM_VCPU_INIT({id}): {e}")))?;
                vcpus.push((id, fd));
            }
            Ok(vcpus)
        }

        fn build_bus(
            mem: &Arc<GuestMemoryMmap>,
            ram_layout: Arm64RamLayout,
            vm: &Arc<VmFd>,
            console_sink: ConsoleSink,
            extra_devices: Vec<Box<dyn VirtioDevice>>,
        ) -> Result<Arm64MmioBus> {
            let mut allocator = Arm64MmioAllocator::new();
            let mut bus = Arm64MmioBus::new(Arc::clone(&console_sink));
            let irq: Arc<dyn IrqController> =
                Arc::new(KvmArm64IrqController { vm: Arc::clone(vm) });
            let mut devices: Vec<Box<dyn VirtioDevice>> = vec![
                Box::new(VirtioConsole::with_shared_sink(console_sink)),
                Box::new(VirtioRng::new()?),
                Box::new(VirtioBalloon::new()),
            ];
            devices.extend(extra_devices);
            for dev in devices {
                let slot = allocator.alloc().ok_or_else(|| {
                    VmmError::InvalidConfig("exceeded maximum ARM64 MMIO device slots".into())
                })?;
                let transport = Arc::new(Mutex::new(MmioTransport::new(
                    dev,
                    Arc::clone(mem),
                    ram_layout.as_ram_layout(),
                    Arc::clone(&irq),
                    slot.gsi,
                )));
                bus.register(slot, transport);
            }
            Ok(bus)
        }

        fn open_vm_and_ram(
            memory_mib: u32,
            vcpu_count: u8,
        ) -> Result<(Arc<VmFd>, Arc<GuestMemoryMmap>, Arm64RamLayout)> {
            if vcpu_count == 0 || vcpu_count > ARM64_MAX_VCPUS {
                return Err(VmmError::InvalidConfig(format!(
                    "ARM64 vCPU count {vcpu_count} out of range 1..={ARM64_MAX_VCPUS}"
                )));
            }
            let ram_layout = plan_aarch64_ram(memory_mib).ok_or_else(|| {
                VmmError::InvalidConfig(format!("invalid ARM64 memory size: {memory_mib} MiB"))
            })?;
            let size = usize::try_from(ram_layout.ram.size)
                .map_err(|_| VmmError::InvalidConfig("ARM64 RAM size exceeds usize".into()))?;
            let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(ram_layout.ram.base), size)])
                .map_err(|e| VmmError::Hypervisor(format!("allocate ARM64 RAM: {e}")))?;
            advise_guest_memory_dontdump(&mem);
            let mem = Arc::new(mem);
            let kvm =
                Kvm::new().map_err(|e| VmmError::Hypervisor(format!("open /dev/kvm: {e}")))?;
            let vm = Arc::new(
                kvm.create_vm()
                    .map_err(|e| VmmError::Hypervisor(format!("KVM_CREATE_VM: {e}")))?,
            );
            for (slot_idx, region) in mem.iter().enumerate() {
                let mem_region = kvm_userspace_memory_region {
                    slot: u32::try_from(slot_idx).unwrap_or(0),
                    flags: 0,
                    guest_phys_addr: region.start_addr().0,
                    memory_size: region.len(),
                    userspace_addr: region.as_ptr() as u64,
                };
                // SAFETY: `mem` outlives `vm` inside `Arm64KvmMicroVm`.
                unsafe {
                    vm.set_user_memory_region(mem_region).map_err(|e| {
                        VmmError::Hypervisor(format!("KVM_SET_USER_MEMORY_REGION: {e}"))
                    })?;
                }
            }
            Ok((vm, mem, ram_layout))
        }

        /// Builds a cold-boot Linux ARM64 KVM microVM.
        ///
        /// # Errors
        ///
        /// Returns an error if the VM configuration is invalid, `/dev/kvm` or `VGICv3`
        /// initialization fails, or loading the kernel/FDT/vCPUs fails.
        pub fn build(
            memory_mib: u32,
            vcpu_count: u8,
            kernel: &KernelPayload,
            egress_enabled: bool,
            extra_cmdline: &[u8],
            console_sink: ConsoleSink,
            extra_devices: Vec<Box<dyn VirtioDevice>>,
        ) -> Result<Self> {
            let (vm, mem, ram_layout) = Self::open_vm_and_ram(memory_mib, vcpu_count)?;
            let cmdline_bytes = build_linux_cmdline(egress_enabled, extra_cmdline)
                .ok_or_else(|| VmmError::InvalidConfig("invalid ARM64 kernel cmdline".into()))?;
            let cmdline =
                std::str::from_utf8(cmdline_bytes.strip_suffix(&[0]).unwrap_or(&cmdline_bytes))
                    .map_err(|_| VmmError::InvalidConfig("ARM64 cmdline must be UTF-8".into()))?;

            kernel.validate_placement(
                ram_layout.ram.base,
                ram_layout.ram.size,
                ram_layout.fdt_addr,
                usize::try_from(crate::layout::ARM64_FDT_MAX_SIZE).unwrap_or(0),
            )?;
            mem.write_slice(kernel.bytes(), GuestAddress(kernel.load_addr()))
                .map_err(|e| VmmError::Hypervisor(format!("write ARM64 kernel: {e}")))?;

            let bus = Self::build_bus(&mem, ram_layout, &vm, console_sink, extra_devices)?;
            let dtb = build_arm64_fdt(vcpu_count, ram_layout, cmdline, &bus.slots())?;
            mem.write_slice(&dtb, GuestAddress(ram_layout.fdt_addr))
                .map_err(|e| VmmError::Hypervisor(format!("write ARM64 FDT: {e}")))?;

            let vcpus = Self::init_vcpus(&vm, vcpu_count)?;
            let gic = Arc::new(Self::create_vgic_v3(&vm)?);

            // Configure BSP entry point (X0 = FDT address, PC = kernel entry, EL1h).
            let bsp = &vcpus[0].1;
            bsp.set_one_reg(REG_PSTATE, &PSR_EL1H_DAIF.to_le_bytes())
                .map_err(|e| VmmError::Hypervisor(format!("set PSTATE: {e}")))?;
            bsp.set_one_reg(REG_X0, &ram_layout.fdt_addr.to_le_bytes())
                .map_err(|e| VmmError::Hypervisor(format!("set X0: {e}")))?;
            bsp.set_one_reg(REG_PC, &kernel.entry_addr().to_le_bytes())
                .map_err(|e| VmmError::Hypervisor(format!("set PC: {e}")))?;

            let mut lifecycle = VmLifecycle::new_cold_boot();
            let _ = lifecycle.start_cold_boot();

            Ok(Self {
                vm,
                gic,
                mem,
                backing_memory: None,
                memory_mib,
                vcpu_count,
                bus: Arc::new(bus),
                vcpus,
                coord: Arc::new(Arm64VcpuCoordinator::new(vcpu_count, lifecycle)),
            })
        }

        /// Loads and validates an ARM64 KVM snapshot behind `VmPhase::RestoringBarrier`.
        ///
        /// # Errors
        ///
        /// Returns an error if the snapshot is missing, invalid, or incompatible,
        /// or if restoring guest RAM, `VGICv3`, vCPU, or device state fails.
        pub fn build_restore(
            snapshot_dir: &Path,
            memory_mib: u32,
            vcpu_count: u8,
            console_sink: ConsoleSink,
            extra_devices: Vec<Box<dyn VirtioDevice>>,
        ) -> Result<Self> {
            let (vm, mem, ram_layout) = Self::open_vm_and_ram(memory_mib, vcpu_count)?;
            let bus = Self::build_bus(&mem, ram_layout, &vm, console_sink, extra_devices)?;
            let expected = SnapshotManifest {
                manifest_version: SNAPSHOT_FORMAT_VERSION,
                vmm: VMM_ENGINE_ID.to_string(),
                arch_id: ARCH_AARCH64_KVM,
                vcpus: vcpu_count,
                memory_mib,
                device_ids: bus.device_ids(),
                has_vmgenid: false,
                memory_bytes: u64::from(memory_mib) * MIB,
            };
            let (_manifest, vmstate, mem_file) =
                load_snapshot_dir::<Arm64KvmVmState>(snapshot_dir, &expected)?;
            if vmstate.vcpus.len() != usize::from(vcpu_count) {
                return Err(VmmError::InvalidConfig(format!(
                    "ARM64 snapshot vCPU count {} != expected {vcpu_count}",
                    vmstate.vcpus.len()
                )));
            }
            map_memory_image_private(&mem, &mem_file)?;

            let vcpus = Self::init_vcpus(&vm, vcpu_count)?;
            let gic = Arc::new(Self::create_vgic_v3(&vm)?);
            let mut mpidrs = Vec::with_capacity(vcpus.len());
            for ((id, vcpu), saved_cpu) in vcpus.iter().zip(vmstate.vcpus.iter()) {
                if saved_cpu.id != *id {
                    return Err(VmmError::InvalidConfig(format!(
                        "ARM64 snapshot vCPU ordering mismatch: {} != {id}",
                        saved_cpu.id
                    )));
                }
                restore_vcpu_state(vcpu, saved_cpu)?;
                mpidrs.push(read_mpidr(vcpu)?);
            }
            restore_virtual_counter(&vcpus[0].1, vmstate.virtual_counter)?;
            restore_vgic_state(&gic, &mpidrs, &vmstate.gic)?;
            bus.restore_peripherals(vmstate.pl011, vmstate.pl031)?;
            bus.prepare_restore_all(&vmstate.devices)?;

            let lifecycle = VmLifecycle::new_restore();
            Ok(Self {
                vm,
                gic,
                mem,
                backing_memory: Some(Arc::new(mem_file)),
                memory_mib,
                vcpu_count,
                bus: Arc::new(bus),
                vcpus,
                coord: Arc::new(Arm64VcpuCoordinator::new(vcpu_count, lifecycle)),
            })
        }

        /// Transitions a parked restored VM into `CheckOnlyValidated`.
        ///
        /// # Errors
        ///
        /// Returns an error if the VM is not in the restoring barrier phase or the
        /// coordinator mutex is poisoned.
        pub fn complete_check_restore(&mut self) -> Result<()> {
            let mut st = self
                .coord
                .state
                .lock()
                .map_err(|_| VmmError::Hypervisor("coordinator mutex poisoned".into()))?;
            if !st.lifecycle.complete_check_restore() {
                return Err(VmmError::Hypervisor(format!(
                    "cannot complete ARM64 check-restore in phase {:?}",
                    st.lifecycle.phase()
                )));
            }
            Ok(())
        }

        /// Commits a parked restored ARM64 VM and activates restored virtio queues.
        ///
        /// # Errors
        ///
        /// Returns an error if the VM is not in the restoring barrier phase or
        /// activating restored device queues fails.
        pub fn commit_restore(&mut self) -> Result<()> {
            {
                let mut st = self
                    .coord
                    .state
                    .lock()
                    .map_err(|_| VmmError::Hypervisor("coordinator mutex poisoned".into()))?;
                if !st.lifecycle.commit_restore() {
                    return Err(VmmError::Hypervisor(format!(
                        "cannot commit ARM64 restore in phase {:?}",
                        st.lifecycle.phase()
                    )));
                }
            }
            self.bus.commit_restore_all()
        }

        /// Returns a thread-safe synchronous control handle.
        #[must_use]
        pub fn handle(&self) -> Arm64KvmHandle {
            Arm64KvmHandle {
                gic: Arc::clone(&self.gic),
                mem: Arc::clone(&self.mem),
                backing_memory: self.backing_memory.as_ref().map(Arc::clone),
                memory_mib: self.memory_mib,
                vcpu_count: self.vcpu_count,
                bus: Arc::clone(&self.bus),
                coord: Arc::clone(&self.coord),
            }
        }

        /// Runs all ARM64 vCPUs until clean guest shutdown or reset.
        ///
        /// # Errors
        ///
        /// Returns an error if the VM lifecycle forbids execution, spawning vCPU
        /// threads fails, or a vCPU exits with an unrecoverable error.
        pub fn run(mut self) -> Result<()> {
            {
                let st = self
                    .coord
                    .state
                    .lock()
                    .map_err(|_| VmmError::Hypervisor("coordinator mutex poisoned".into()))?;
                if !st.lifecycle.vcpus_may_run() {
                    return Err(VmmError::Hypervisor(format!(
                        "refusing to run ARM64 vCPUs in phase {:?}",
                        st.lifecycle.phase()
                    )));
                }
            }
            install_vcpu_kick_handler();
            let _vm_keepalive = Arc::clone(&self.vm);
            let _gic_keepalive = Arc::clone(&self.gic);
            let _mem_keepalive = Arc::clone(&self.mem);
            let mut handles = Vec::with_capacity(self.vcpus.len());
            for (id, vcpu) in self.vcpus.drain(..) {
                let bus = Arc::clone(&self.bus);
                let coord = Arc::clone(&self.coord);
                let handle = std::thread::Builder::new()
                    .name(format!("kumoba-arm64-vcpu-{id}"))
                    .spawn(move || {
                        // SAFETY: `pthread_self()` is always safe.
                        let tid = unsafe { libc::pthread_self() };
                        if let Ok(mut st) = coord.state.lock() {
                            st.tids.push(tid);
                            coord.cv.notify_all();
                        }
                        run_vcpu_loop(id, vcpu, &bus, &coord)
                    })
                    .map_err(VmmError::Io)?;
                handles.push(handle);
            }
            let mut first_err = None;
            for h in handles {
                match h.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) if first_err.is_none() => first_err = Some(e),
                    Err(_) if first_err.is_none() => {
                        first_err = Some(VmmError::Hypervisor("ARM64 vCPU thread panicked".into()));
                    }
                    _ => {}
                }
            }
            match first_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
    }

    extern "C" fn vcpu_kick_signal_handler(_sig: libc::c_int) {}

    fn install_vcpu_kick_handler() {
        static INSTALLED: std::sync::Once = std::sync::Once::new();
        INSTALLED.call_once(|| {
            // SAFETY: No-op SIGUSR1 handler without SA_RESTART to interrupt `KVM_RUN`.
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = vcpu_kick_signal_handler as *const () as usize;
                libc::sigemptyset(&raw mut sa.sa_mask);
                sa.sa_flags = 0;
                libc::sigaction(libc::SIGUSR1, &raw const sa, std::ptr::null_mut());
            }
        });
    }

    fn park_vcpu_while_paused(id: u8, vcpu: &VcpuFd, coord: &Arm64VcpuCoordinator) -> bool {
        let Ok(mut st) = coord.state.lock() else {
            return true;
        };
        st.paused_count += 1;
        let mut seen_epoch = st.capture_epoch;
        coord.cv.notify_all();
        while st.pause_requested && !st.shutdown {
            if st.capture_epoch == seen_epoch {
                let Ok(next_st) = coord.cv.wait(st) else {
                    return true;
                };
                st = next_st;
            } else {
                seen_epoch = st.capture_epoch;
                drop(st);
                let captured = capture_vcpu_state(id, vcpu);
                let Ok(mut re_st) = coord.state.lock() else {
                    return true;
                };
                re_st.captured_vcpus.push(captured);
                coord.cv.notify_all();
                st = re_st;
            }
        }
        st.paused_count = st.paused_count.saturating_sub(1);
        coord.cv.notify_all();
        st.shutdown
    }

    fn run_vcpu_loop(
        id: u8,
        mut vcpu: VcpuFd,
        bus: &Arm64MmioBus,
        coord: &Arm64VcpuCoordinator,
    ) -> Result<()> {
        let mut loop_err = None;
        while !coord.shutdown_flag.load(Ordering::Acquire) {
            if coord.pause_flag.load(Ordering::Acquire) {
                if park_vcpu_while_paused(id, &vcpu, coord) {
                    break;
                }
                continue;
            }
            match vcpu.run() {
                Ok(KvmExit::MmioRead(addr, data)) => bus.read(addr, data),
                Ok(KvmExit::MmioWrite(addr, data)) => bus.write(addr, data),
                Ok(KvmExit::Shutdown | KvmExit::SystemEvent(_, _)) => {
                    coord.signal_shutdown();
                    break;
                }
                Ok(_) => {}
                Err(e) if e.errno() == libc::EINTR || e.errno() == libc::EAGAIN => {}
                Err(e) => {
                    coord.signal_shutdown();
                    loop_err = Some(VmmError::Hypervisor(format!("ARM64 KVM_RUN: {e}")));
                    break;
                }
            }
        }
        if let Ok(mut st) = coord.state.lock() {
            st.exited_count += 1;
            coord.cv.notify_all();
        }
        match loop_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn build_sandbox_devices(
        config: &VmmConfig,
    ) -> Result<(ConsoleSink, Vec<Box<dyn VirtioDevice>>)> {
        if !config.mounts.is_empty() {
            return Err(VmmError::Unsupported(
                "host folder mounts are not enabled on Linux ARM64 yet".into(),
            ));
        }
        let console_file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&config.console)?;
        let console_sink: ConsoleSink = Arc::new(Mutex::new(Box::new(console_file)));
        let blk = VirtioBlk::open(&config.disk, &config.disk_format)?;
        let mut ports = vec![VsockUnixPort {
            port: kumoba_protocol::AGENT_PORT,
            path: config.agent_socket.clone(),
            listen: true,
        }];
        if let Some(egress) = &config.egress_socket {
            ports.push(VsockUnixPort {
                port: kumoba_protocol::EGRESS_PORT,
                path: egress.clone(),
                listen: false,
            });
        }
        let vsock = VirtioVsock::new(GUEST_CID, ports);
        Ok((console_sink, vec![Box::new(blk), Box::new(vsock)]))
    }

    /// Boots or restores a Linux ARM64 sandbox VM with restore-barrier and
    /// synchronous control callbacks.
    ///
    /// # Errors
    ///
    /// Returns an error if configuring devices, building/restoring the VM,
    /// `on_restore_ready`, or executing the vCPU loop fails.
    pub fn run_aarch64_controlled<FReady, FControl>(
        config: &VmmConfig,
        on_restore_ready: FReady,
        on_running: FControl,
    ) -> Result<bool>
    where
        FReady: FnOnce() -> Result<Arm64RestoreDecision>,
        FControl: FnOnce(Arm64KvmHandle),
    {
        let (console_sink, extra_devices) = build_sandbox_devices(config)?;
        let vm = if let Some(snapshot_dir) = &config.restore {
            let mut restored = Arm64KvmMicroVm::build_restore(
                snapshot_dir,
                config.memory_mib,
                config.vcpus,
                console_sink,
                extra_devices,
            )?;
            match on_restore_ready()? {
                Arm64RestoreDecision::CheckOnly => {
                    restored.complete_check_restore()?;
                    return Ok(true);
                }
                Arm64RestoreDecision::Commit => {
                    restored.commit_restore()?;
                    restored
                }
            }
        } else {
            let kernel = KernelPayload::from_libkrunfw(&config.kernel)?;
            Arm64KvmMicroVm::build(
                config.memory_mib,
                config.vcpus,
                &kernel,
                config.egress_socket.is_some(),
                b"",
                console_sink,
                extra_devices,
            )?
        };
        on_running(vm.handle());
        vm.run()?;
        Ok(false)
    }
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub use runtime::{
    Arm64KvmHandle, Arm64KvmMicroVm, Arm64RestoreDecision, KvmArm64IrqController,
    run_aarch64_controlled,
};
