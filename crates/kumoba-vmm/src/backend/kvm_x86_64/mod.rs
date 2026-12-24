//! Linux `x86_64` KVM backend, MMIO bus, minimal COM1/i8042/ACPI I/O port
//! handling, synchronous pause/snapshot/restore barrier, and multi-vCPU execution loop.

pub mod acpi;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod boot;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod snapshot;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod runtime {
    use super::acpi::{
        ACPI_RESET_PORT, ACPI_RESET_VALUE, ACPI_SLEEP_CTRL_PORT, ACPI_SLEEP_STATUS_PORT,
        publish_vmgenid, write_acpi_tables,
    };
    use super::boot::{configure_cpuid, configure_vcpu, write_boot_structures};
    use super::snapshot::{
        X86VcpuState, X86VmState, capture_vcpu_state, capture_vm_wide_state, restore_vcpu_state,
        restore_vm_wide_state,
    };
    use crate::{
        ControlCommand, GuestArch, Result, VmmConfig, VmmError,
        backend::{GuestMemoryRegion, Hypervisor, IrqController, VcpuBackend, VcpuExit, VmBackend},
        cmdline::build_linux_cmdline,
        kernel::KernelPayload,
        layout::{
            MIB, MmioSlot, X86_CMDLINE_ADDR, X86MmioAllocator, X86RamLayout, plan_x86_64_ram,
        },
        lifecycle::{VmLifecycle, VmPhase},
        snapshot::{
            MmioTransportSnapshot, SerialSnapshot, advise_guest_memory_dontdump,
            format::{ARCH_X86_64, SNAPSHOT_FORMAT_VERSION, SnapshotManifest, VMM_ENGINE_ID},
            load_snapshot_dir, map_memory_image_private, write_snapshot_dir_with_options,
        },
        virtio::{
            balloon::VirtioBalloon,
            console::VirtioConsole,
            mmio::{MmioTransport, VirtioDevice},
            rng::VirtioRng,
        },
    };
    use kvm_bindings::{kvm_pit_config, kvm_userspace_memory_region};
    use kvm_ioctls::{Kvm, VcpuExit as KvmExit, VcpuFd, VmFd};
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

    const KVM_TSS_ADDR: usize = 0xfffb_d000;
    const I8042_CMD_PORT: u16 = 0x0064;
    const I8042_CMD_RESET: u8 = 0xfe;
    const COM1_BASE: u16 = 0x03f8;
    const COM1_END: u16 = 0x03ff;

    /// In-kernel KVM IOAPIC/LAPIC interrupt controller.
    pub struct KvmIrqController {
        vm: Arc<VmFd>,
    }

    impl KvmIrqController {
        /// Creates an interrupt controller backed by `vm`.
        #[must_use]
        pub fn new(vm: Arc<VmFd>) -> Self {
            Self { vm }
        }
    }

    impl IrqController for KvmIrqController {
        fn trigger_irq(&self, irq: u32) -> Result<()> {
            self.vm
                .set_irq_line(irq, true)
                .map_err(|e| VmmError::Hypervisor(format!("set_irq_line({irq}, true): {e}")))?;
            self.vm
                .set_irq_line(irq, false)
                .map_err(|e| VmmError::Hypervisor(format!("set_irq_line({irq}, false): {e}")))?;
            Ok(())
        }
    }

    /// Minimal COM1 16550A serial output handler for early kernel logs.
    struct SerialCom1 {
        sink: Arc<Mutex<Box<dyn Write + Send>>>,
        ier: u8,
        lcr: u8,
        mcr: u8,
        scr: u8,
    }

    impl SerialCom1 {
        fn new(sink: Arc<Mutex<Box<dyn Write + Send>>>) -> Self {
            Self {
                sink,
                ier: 0,
                lcr: 0,
                mcr: 0,
                scr: 0,
            }
        }

        fn snapshot(&self) -> SerialSnapshot {
            SerialSnapshot {
                ier: self.ier,
                lcr: self.lcr,
                mcr: self.mcr,
                scr: self.scr,
            }
        }

        fn restore(&mut self, snap: SerialSnapshot) {
            self.ier = snap.ier;
            self.lcr = snap.lcr;
            self.mcr = snap.mcr;
            self.scr = snap.scr;
        }

        fn read(&self, offset: u16) -> u8 {
            match offset {
                1 => self.ier,
                3 => self.lcr,
                4 => self.mcr,
                5 => 0x60, // LSR: THR empty + transmitter empty
                6 => 0xb0, // MSR: CTS + DSR + DCD
                7 => self.scr,
                _ => 0,
            }
        }

        fn write(&mut self, offset: u16, val: u8) {
            match offset {
                0 => {
                    if (self.lcr & 0x80) == 0
                        && let Ok(mut sink) = self.sink.lock()
                    {
                        let _ = sink.write_all(&[val]);
                    }
                }
                1 => self.ier = val,
                3 => self.lcr = val,
                4 => self.mcr = val,
                7 => self.scr = val,
                _ => {}
            }
        }
    }

    /// Routes guest MMIO exits to the registered `virtio-mmio` transports.
    pub struct MmioBus {
        devices: Vec<(MmioSlot, Arc<Mutex<MmioTransport>>)>,
    }

    impl MmioBus {
        /// Creates an empty MMIO bus.
        #[must_use]
        pub fn new() -> Self {
            Self {
                devices: Vec::new(),
            }
        }

        /// Registers `transport` at `slot`.
        pub fn register(&mut self, slot: MmioSlot, transport: Arc<Mutex<MmioTransport>>) {
            self.devices.push((slot, transport));
        }

        /// Returns all allocated slots (used to emit ACPI DSDT `VRT*` nodes).
        #[must_use]
        pub fn slots(&self) -> Vec<MmioSlot> {
            self.devices.iter().map(|(slot, _)| *slot).collect()
        }

        /// Returns ordered Virtio device IDs attached to this bus.
        #[must_use]
        pub fn device_ids(&self) -> Vec<u32> {
            self.devices
                .iter()
                .map(|(_, t)| t.lock().map_or(0, |d| d.device_id()))
                .collect()
        }

        /// Pauses all devices synchronously, rolling back on error.
        ///
        /// # Errors
        /// Returns an error if any device fails to pause or its mutex is poisoned.
        pub fn pause_all(&self) -> Result<()> {
            for (paused, (_, transport)) in self.devices.iter().enumerate() {
                let res = transport
                    .lock()
                    .map_err(|_| VmmError::Hypervisor("device mutex poisoned".into()))
                    .and_then(|mut dev| dev.pause());
                if let Err(e) = res {
                    for (_, prev) in &self.devices[..paused] {
                        if let Ok(mut dev) = prev.lock() {
                            let _ = dev.resume();
                        }
                    }
                    return Err(e);
                }
            }
            Ok(())
        }

        /// Resumes all devices synchronously.
        ///
        /// # Errors
        /// Returns an error if any device fails to resume or its mutex is poisoned.
        pub fn resume_all(&self) -> Result<()> {
            for (_, transport) in &self.devices {
                let mut dev = transport
                    .lock()
                    .map_err(|_| VmmError::Hypervisor("device mutex poisoned".into()))?;
                dev.resume()?;
            }
            Ok(())
        }

        /// Updates the `virtio-balloon` target (in 4 KiB pages) on the bus.
        ///
        /// # Errors
        /// Returns an error if the balloon transport mutex is poisoned or IRQ
        /// injection fails.
        pub fn set_balloon_pages(&self, num_pages: u32) -> Result<()> {
            for (_, transport) in &self.devices {
                let mut dev = transport
                    .lock()
                    .map_err(|_| VmmError::Hypervisor("device mutex poisoned".into()))?;
                if dev.device_id() == crate::virtio::device_id::BALLOON {
                    let _ = dev.set_balloon_pages(num_pages)?;
                }
            }
            Ok(())
        }

        /// Captures snapshots for all registered transports in bus order.
        ///
        /// # Errors
        /// Returns an error if any device fails to snapshot or its mutex is poisoned.
        pub fn snapshot_all(&self) -> Result<Vec<MmioTransportSnapshot>> {
            let mut out = Vec::with_capacity(self.devices.len());
            for (_, transport) in &self.devices {
                let dev = transport
                    .lock()
                    .map_err(|_| VmmError::Hypervisor("device mutex poisoned".into()))?;
                out.push(dev.snapshot_state()?);
            }
            Ok(out)
        }

        /// Validates and stages saved transport snapshots behind the restore barrier.
        ///
        /// # Errors
        /// Returns [`VmmError::InvalidConfig`] if `snaps.len()` does not match the
        /// bus device count, or propagates any device restore validation error.
        pub fn prepare_restore_all(&self, snaps: &[MmioTransportSnapshot]) -> Result<()> {
            if snaps.len() != self.devices.len() {
                return Err(VmmError::InvalidConfig(format!(
                    "snapshot device count {} != bus device count {}",
                    snaps.len(),
                    self.devices.len()
                )));
            }
            for ((_, transport), snap) in self.devices.iter().zip(snaps.iter()) {
                let mut dev = transport
                    .lock()
                    .map_err(|_| VmmError::Hypervisor("device mutex poisoned".into()))?;
                dev.prepare_restore(snap)?;
            }
            Ok(())
        }

        /// Commits all staged device restores after `COMMIT_RESTORE`.
        ///
        /// # Errors
        /// Returns an error if any device fails to commit restore or its mutex is poisoned.
        pub fn commit_restore_all(&self) -> Result<()> {
            for (_, transport) in &self.devices {
                let mut dev = transport
                    .lock()
                    .map_err(|_| VmmError::Hypervisor("device mutex poisoned".into()))?;
                dev.commit_restore()?;
            }
            Ok(())
        }

        /// Dispatches an MMIO read at guest physical address `addr`.
        pub fn read(&self, addr: u64, data: &mut [u8]) {
            for (slot, transport) in &self.devices {
                if addr >= slot.addr && addr < slot.addr + slot.size {
                    if let Ok(mut dev) = transport.lock() {
                        dev.read(addr - slot.addr, data);
                    }
                    return;
                }
            }
            data.fill(0);
        }

        /// Dispatches an MMIO write at guest physical address `addr`.
        pub fn write(&self, addr: u64, data: &[u8]) {
            for (slot, transport) in &self.devices {
                if addr >= slot.addr && addr < slot.addr + slot.size {
                    if let Ok(mut dev) = transport.lock() {
                        dev.write(addr - slot.addr, data);
                    }
                    return;
                }
            }
        }
    }

    impl Default for MmioBus {
        fn default() -> Self {
            Self::new()
        }
    }

    /// Linux `x86_64` KVM hypervisor handle.
    pub struct KvmHypervisor {
        kvm: Arc<Kvm>,
    }

    impl KvmHypervisor {
        /// Opens `/dev/kvm`.
        ///
        /// # Errors
        /// Returns [`VmmError::Hypervisor`] if opening `/dev/kvm` fails.
        pub fn open() -> Result<Self> {
            let kvm =
                Kvm::new().map_err(|e| VmmError::Hypervisor(format!("open /dev/kvm: {e}")))?;
            Ok(Self { kvm: Arc::new(kvm) })
        }
    }

    /// Linux `x86_64` KVM VM handle implementing [`VmBackend`].
    pub struct KvmX86Vm {
        kvm: Arc<Kvm>,
        vm: Arc<VmFd>,
        irq: Arc<KvmIrqController>,
        vcpu_count: u8,
    }

    /// Linux `x86_64` KVM vCPU handle implementing [`VcpuBackend`].
    pub struct KvmX86Vcpu {
        id: u8,
        fd: VcpuFd,
    }

    impl KvmX86Vcpu {
        /// Accesses the underlying `kvm_ioctls::VcpuFd`.
        #[must_use]
        pub fn fd(&self) -> &VcpuFd {
            &self.fd
        }
    }

    impl Hypervisor for KvmHypervisor {
        type Vm = KvmX86Vm;

        fn create_vm(&self, vcpus: u8) -> Result<Self::Vm> {
            if vcpus == 0 {
                return Err(VmmError::InvalidConfig("vcpu count must be >= 1".into()));
            }
            let vm = self
                .kvm
                .create_vm()
                .map_err(|e| VmmError::Hypervisor(format!("KVM_CREATE_VM: {e}")))?;
            vm.set_tss_address(KVM_TSS_ADDR)
                .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_TSS_ADDR: {e}")))?;
            vm.create_irq_chip()
                .map_err(|e| VmmError::Hypervisor(format!("KVM_CREATE_IRQCHIP: {e}")))?;
            vm.create_pit2(kvm_pit_config {
                flags: 1, // KVM_PIT_SPEAKER_DUMMY
                ..Default::default()
            })
            .map_err(|e| VmmError::Hypervisor(format!("KVM_CREATE_PIT2: {e}")))?;

            let vm = Arc::new(vm);
            let irq = Arc::new(KvmIrqController::new(Arc::clone(&vm)));
            Ok(KvmX86Vm {
                kvm: Arc::clone(&self.kvm),
                vm,
                irq,
                vcpu_count: vcpus,
            })
        }
    }

    impl KvmX86Vm {
        /// Accesses the underlying `kvm_ioctls::VmFd`.
        #[must_use]
        pub fn fd(&self) -> &Arc<VmFd> {
            &self.vm
        }

        /// Accesses the underlying `kvm_ioctls::Kvm`.
        #[must_use]
        pub fn kvm(&self) -> &Arc<Kvm> {
            &self.kvm
        }

        /// Returns a cloned `Arc<dyn IrqController>` for virtio devices.
        #[must_use]
        pub fn irq_arc(&self) -> Arc<dyn IrqController> {
            Arc::clone(&self.irq) as Arc<dyn IrqController>
        }

        /// Returns configured vCPU count.
        #[must_use]
        pub fn vcpu_count(&self) -> u8 {
            self.vcpu_count
        }
    }

    impl VmBackend for KvmX86Vm {
        type Vcpu = KvmX86Vcpu;

        fn arch(&self) -> GuestArch {
            GuestArch::X86_64
        }

        unsafe fn register_memory(&self, region: GuestMemoryRegion) -> Result<()> {
            let mem_region = kvm_userspace_memory_region {
                slot: region.slot,
                flags: if region.read_only { 2 } else { 0 },
                guest_phys_addr: region.guest_addr,
                memory_size: region.size,
                userspace_addr: region.host_addr as u64,
            };
            // SAFETY: Caller guarantees `host_addr..host_addr + size` is valid
            // and outlives this VM.
            unsafe {
                self.vm.set_user_memory_region(mem_region).map_err(|e| {
                    VmmError::Hypervisor(format!("KVM_SET_USER_MEMORY_REGION: {e}"))
                })?;
            }
            Ok(())
        }

        fn create_vcpu(&self, id: u8) -> Result<Self::Vcpu> {
            let fd = self
                .vm
                .create_vcpu(u64::from(id))
                .map_err(|e| VmmError::Hypervisor(format!("KVM_CREATE_VCPU({id}): {e}")))?;
            Ok(KvmX86Vcpu { id, fd })
        }

        fn irq_controller(&self) -> &dyn IrqController {
            self.irq.as_ref()
        }
    }

    impl VcpuBackend for KvmX86Vcpu {
        fn id(&self) -> u8 {
            self.id
        }

        fn run(&mut self) -> Result<VcpuExit> {
            loop {
                match self.fd.run() {
                    Ok(KvmExit::MmioRead(addr, data)) => {
                        let len = u8::try_from(data.len()).unwrap_or(0);
                        return Ok(VcpuExit::MmioRead { addr, len });
                    }
                    Ok(KvmExit::MmioWrite(addr, data)) => {
                        let mut buf = [0u8; 8];
                        let n = data.len().min(8);
                        buf[..n].copy_from_slice(&data[..n]);
                        let len = u8::try_from(n).unwrap_or(0);
                        return Ok(VcpuExit::MmioWrite {
                            addr,
                            data: buf,
                            len,
                        });
                    }
                    Ok(KvmExit::IoIn(port, data)) => {
                        let len = u8::try_from(data.len()).unwrap_or(0);
                        return Ok(VcpuExit::IoIn { port, len });
                    }
                    Ok(KvmExit::IoOut(port, data)) => {
                        let mut buf = [0u8; 4];
                        let n = data.len().min(4);
                        buf[..n].copy_from_slice(&data[..n]);
                        let len = u8::try_from(n).unwrap_or(0);
                        return Ok(VcpuExit::IoOut {
                            port,
                            data: buf,
                            len,
                        });
                    }
                    Ok(KvmExit::Hlt | KvmExit::Shutdown | KvmExit::SystemEvent(_, _)) => {
                        return Ok(VcpuExit::Shutdown);
                    }
                    Ok(_) => {}
                    Err(e) if e.errno() == libc::EINTR || e.errno() == libc::EAGAIN => {
                        return Ok(VcpuExit::Interrupted);
                    }
                    Err(e) => return Err(VmmError::Hypervisor(format!("KVM_RUN: {e}"))),
                }
            }
        }

        fn complete_mmio_read(&mut self, _data: &[u8]) -> Result<()> {
            Ok(())
        }

        fn complete_io_in(&mut self, _data: &[u8]) -> Result<()> {
            Ok(())
        }
    }

    struct CoordState {
        lifecycle: VmLifecycle,
        pause_requested: bool,
        shutdown: bool,
        started_count: usize,
        paused_count: usize,
        exited_count: usize,
        capture_epoch: u64,
        captured_vcpus: Vec<Result<X86VcpuState>>,
        tids: Vec<libc::pthread_t>,
    }

    struct VcpuCoordinator {
        vcpu_count: usize,
        pause_flag: AtomicBool,
        shutdown_flag: AtomicBool,
        state: Mutex<CoordState>,
        cv: Condvar,
    }

    impl VcpuCoordinator {
        fn new(vcpu_count: u8, lifecycle: VmLifecycle) -> Self {
            Self {
                vcpu_count: usize::from(vcpu_count),
                pause_flag: AtomicBool::new(false),
                shutdown_flag: AtomicBool::new(false),
                state: Mutex::new(CoordState {
                    lifecycle,
                    pause_requested: false,
                    shutdown: false,
                    started_count: 0,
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
            // SAFETY: `pthread_self()` is always safe to call on the current thread.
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

    /// Thread-safe synchronous control handle for a running [`X86MicroVm`].
    #[derive(Clone)]
    pub struct X86VmHandle {
        vm: Arc<KvmX86Vm>,
        mem: Arc<GuestMemoryMmap>,
        backing_memory: Option<Arc<std::fs::File>>,
        memory_mib: u32,
        bus: Arc<MmioBus>,
        serial: Arc<Mutex<SerialCom1>>,
        coord: Arc<VcpuCoordinator>,
    }

    impl X86VmHandle {
        /// Executes a synchronous [`ControlCommand`] (`pause`, `resume`, or `snapshot`).
        ///
        /// # Errors
        /// Propagates any error from [`Self::pause`], [`Self::resume`], or
        /// [`Self::snapshot`].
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

        /// Synchronously pauses all vCPUs and quiesces all devices. Idempotent.
        ///
        /// # Errors
        /// Returns [`VmmError::Hypervisor`] if the VM is not in a pausable
        /// phase, stops while pausing, or any device fails to pause.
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
                        "cannot pause VM in phase {:?}",
                        st.lifecycle.phase()
                    )));
                }
                st.pause_requested = true;
                self.coord.pause_flag.store(true, Ordering::Release);

                while st.paused_count < self.coord.vcpu_count && !st.shutdown {
                    let tids = st.tids.clone();
                    drop(st);
                    VcpuCoordinator::kick_others(&tids, false);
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
                    return Err(VmmError::Hypervisor("VM stopped while pausing".into()));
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
            if !st.lifecycle.finish_pause() {
                return Err(VmmError::Hypervisor(
                    "failed to finalize pause state".into(),
                ));
            }
            Ok(())
        }

        /// Synchronously resumes all devices and vCPUs. Fail-closed on resume error.
        ///
        /// # Errors
        /// Returns [`VmmError::Hypervisor`] if the VM is not paused or if
        /// resuming any device fails.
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
                        "cannot resume VM in phase {:?}",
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

        /// Captures a complete sparse snapshot into `dir`.
        ///
        /// Leaves the VM `Paused` on success. On failure, restores the previous
        /// running/paused state (or fails closed if rollback fails).
        ///
        /// # Errors
        /// Returns an error if pausing the VM, capturing vCPU/device state, or
        /// writing snapshot files to `dir` fails.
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

            let capture_res = self.capture_while_paused(dir, already_paused, sync);
            match capture_res {
                Ok(()) => {
                    let mut st =
                        self.coord.state.lock().map_err(|_| {
                            VmmError::Hypervisor("coordinator mutex poisoned".into())
                        })?;
                    if !st.lifecycle.finish_snapshot_ok() {
                        return Err(VmmError::Hypervisor("failed to finalize snapshot".into()));
                    }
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
            let vcpu_states =
                {
                    let mut st =
                        self.coord.state.lock().map_err(|_| {
                            VmmError::Hypervisor("coordinator mutex poisoned".into())
                        })?;
                    if !st.lifecycle.begin_snapshot(already_paused) {
                        return Err(VmmError::Hypervisor(format!(
                            "cannot begin snapshot in phase {:?}",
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
                        return Err(VmmError::Hypervisor("VM stopped during snapshot".into()));
                    }
                    let drained: Vec<Result<X86VcpuState>> = std::mem::take(&mut st.captured_vcpus);
                    let mut states = Vec::with_capacity(drained.len());
                    for item in drained {
                        states.push(item?);
                    }
                    states.sort_by_key(|v| v.id);
                    states
                };

            let vm_wide = capture_vm_wide_state(self.vm.fd())?;
            let serial = self
                .serial
                .lock()
                .map_err(|_| VmmError::Hypervisor("serial mutex poisoned".into()))?
                .snapshot();
            let devices = self.bus.snapshot_all()?;
            let vmstate = X86VmState {
                vm_wide,
                vcpus: vcpu_states,
                serial,
                devices,
            };
            let manifest = SnapshotManifest {
                manifest_version: SNAPSHOT_FORMAT_VERSION,
                vmm: VMM_ENGINE_ID.to_string(),
                arch_id: ARCH_X86_64,
                vcpus: self.vm.vcpu_count(),
                memory_mib: self.memory_mib,
                device_ids: self.bus.device_ids(),
                has_vmgenid: true,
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

    /// Assembled Linux `x86_64` KVM microVM ready to execute its vCPU loop.
    pub struct X86MicroVm {
        vm: Arc<KvmX86Vm>,
        mem: Arc<GuestMemoryMmap>,
        backing_memory: Option<Arc<std::fs::File>>,
        memory_mib: u32,
        ram_layout: X86RamLayout,
        bus: Arc<MmioBus>,
        serial: Arc<Mutex<SerialCom1>>,
        vcpus: Vec<KvmX86Vcpu>,
        coord: Arc<VcpuCoordinator>,
    }

    impl X86MicroVm {
        fn allocate_guest_memory(ram_layout: X86RamLayout) -> Result<Arc<GuestMemoryMmap>> {
            let mut ranges = vec![(
                GuestAddress(ram_layout.low.base),
                usize::try_from(ram_layout.low.size)
                    .map_err(|_| VmmError::InvalidConfig("low RAM size exceeds usize".into()))?,
            )];
            if let Some(high) = ram_layout.high {
                ranges.push((
                    GuestAddress(high.base),
                    usize::try_from(high.size).map_err(|_| {
                        VmmError::InvalidConfig("high RAM size exceeds usize".into())
                    })?,
                ));
            }
            let mem = GuestMemoryMmap::from_ranges(&ranges)
                .map_err(|e| VmmError::Hypervisor(format!("allocate guest RAM: {e}")))?;
            advise_guest_memory_dontdump(&mem);
            Ok(Arc::new(mem))
        }

        fn register_guest_memory(vm: &KvmX86Vm, mem: &GuestMemoryMmap) -> Result<()> {
            for (slot_idx, region) in mem.iter().enumerate() {
                let slot = u32::try_from(slot_idx)
                    .map_err(|_| VmmError::InvalidConfig("memory slot count exceeds u32".into()))?;
                // SAFETY: `mem` owns the mmap allocation and is stored inside `X86MicroVm`
                // alongside `vm`, outliving all KVM accesses.
                unsafe {
                    vm.register_memory(GuestMemoryRegion {
                        slot,
                        guest_addr: region.start_addr().0,
                        size: region.len(),
                        host_addr: region.as_ptr() as usize,
                        read_only: false,
                    })?;
                }
            }
            Ok(())
        }

        fn build_bus(
            mem: &Arc<GuestMemoryMmap>,
            ram_layout: X86RamLayout,
            vm: &KvmX86Vm,
            console_sink: Arc<Mutex<Box<dyn Write + Send>>>,
            extra_devices: Vec<Box<dyn VirtioDevice>>,
        ) -> Result<MmioBus> {
            let mut allocator = X86MmioAllocator::new();
            let mut bus = MmioBus::new();
            let mut devices: Vec<Box<dyn VirtioDevice>> = vec![
                Box::new(VirtioConsole::with_shared_sink(console_sink)),
                Box::new(VirtioRng::new()?),
                Box::new(VirtioBalloon::new()),
            ];
            devices.extend(extra_devices);

            for dev in devices {
                let slot = allocator.alloc().ok_or_else(|| {
                    VmmError::InvalidConfig("exceeded maximum x86_64 MMIO device slots".into())
                })?;
                let transport = Arc::new(Mutex::new(MmioTransport::new(
                    dev,
                    Arc::clone(mem),
                    ram_layout,
                    vm.irq_arc(),
                    slot.gsi,
                )));
                bus.register(slot, transport);
            }
            Ok(bus)
        }

        /// Builds a cold-boot `x86_64` KVM microVM with `virtio-console`,
        /// `virtio-rng`, `virtio-balloon`, plus any additional `extra_devices`.
        ///
        /// # Errors
        /// Returns an error if RAM/kernel validation, KVM setup, ACPI/boot
        /// table writing, or vCPU initialization fails.
        pub fn build(
            memory_mib: u32,
            vcpu_count: u8,
            kernel: &KernelPayload,
            egress_enabled: bool,
            extra_cmdline: &[u8],
            console_sink: Arc<Mutex<Box<dyn Write + Send>>>,
            extra_devices: Vec<Box<dyn VirtioDevice>>,
        ) -> Result<Self> {
            let ram_layout = plan_x86_64_ram(memory_mib).ok_or_else(|| {
                VmmError::InvalidConfig(format!("invalid guest memory size: {memory_mib} MiB"))
            })?;
            let cmdline = build_linux_cmdline(egress_enabled, extra_cmdline).ok_or_else(|| {
                VmmError::InvalidConfig("kernel command line invalid or exceeds 4096 bytes".into())
            })?;
            kernel.validate_placement(
                ram_layout.low.base,
                ram_layout.low.size,
                X86_CMDLINE_ADDR,
                cmdline.len(),
            )?;

            let mem = Self::allocate_guest_memory(ram_layout)?;
            let hypervisor = KvmHypervisor::open()?;
            let vm = Arc::new(hypervisor.create_vm(vcpu_count)?);
            Self::register_guest_memory(&vm, &mem)?;

            // Copy uncompressed kernel into guest RAM.
            mem.write_slice(kernel.bytes(), GuestAddress(kernel.load_addr()))
                .map_err(|e| VmmError::Hypervisor(format!("copy kernel to RAM: {e}")))?;

            // Write Linux zero page, GDT, 64-bit page tables, and cmdline.
            write_boot_structures(&mem, ram_layout, &cmdline)?;

            let bus = Self::build_bus(
                &mem,
                ram_layout,
                &vm,
                Arc::clone(&console_sink),
                extra_devices,
            )?;

            // Write hardware-reduced ACPI tables and initial random VMGenID.
            write_acpi_tables(&mem, vcpu_count, &bus.slots())?;
            publish_vmgenid(&mem, false, |_| Ok(()))?;

            // Create and initialize all vCPUs.
            let mut vcpus = Vec::with_capacity(usize::from(vcpu_count));
            for id in 0..vcpu_count {
                let vcpu = vm.create_vcpu(id)?;
                configure_vcpu(vm.kvm(), vcpu.fd(), id, vcpu_count, kernel.entry_addr())?;
                vcpus.push(vcpu);
            }

            let mut lifecycle = VmLifecycle::new_cold_boot();
            let _ = lifecycle.start_cold_boot();

            Ok(Self {
                vm,
                mem,
                backing_memory: None,
                memory_mib,
                ram_layout,
                bus: Arc::new(bus),
                serial: Arc::new(Mutex::new(SerialCom1::new(console_sink))),
                vcpus,
                coord: Arc::new(VcpuCoordinator::new(vcpu_count, lifecycle)),
            })
        }

        /// Loads and validates a snapshot behind the Verus-verified restore
        /// barrier (`VmPhase::RestoringBarrier`).
        ///
        /// Neither vCPUs nor device worker threads run until [`Self::commit_restore`]
        /// is called. Call [`Self::complete_check_restore`] for `check-restore` mode.
        ///
        /// # Errors
        /// Returns an error if snapshot manifest/state validation, private RAM
        /// mapping, or KVM/device restore fails.
        pub fn build_restore(
            snapshot_dir: &Path,
            memory_mib: u32,
            vcpu_count: u8,
            console_sink: Arc<Mutex<Box<dyn Write + Send>>>,
            extra_devices: Vec<Box<dyn VirtioDevice>>,
        ) -> Result<Self> {
            let ram_layout = plan_x86_64_ram(memory_mib).ok_or_else(|| {
                VmmError::InvalidConfig(format!("invalid guest memory size: {memory_mib} MiB"))
            })?;
            let mem = Self::allocate_guest_memory(ram_layout)?;
            let hypervisor = KvmHypervisor::open()?;
            let vm = Arc::new(hypervisor.create_vm(vcpu_count)?);
            Self::register_guest_memory(&vm, &mem)?;

            let bus = Self::build_bus(
                &mem,
                ram_layout,
                &vm,
                Arc::clone(&console_sink),
                extra_devices,
            )?;

            let expected = SnapshotManifest {
                manifest_version: SNAPSHOT_FORMAT_VERSION,
                vmm: VMM_ENGINE_ID.to_string(),
                arch_id: ARCH_X86_64,
                vcpus: vcpu_count,
                memory_mib,
                device_ids: bus.device_ids(),
                has_vmgenid: true,
                memory_bytes: u64::from(memory_mib) * MIB,
            };
            let (_manifest, vmstate, mem_file) =
                load_snapshot_dir::<X86VmState>(snapshot_dir, &expected)?;
            if vmstate.vcpus.len() != usize::from(vcpu_count) {
                return Err(VmmError::InvalidConfig(format!(
                    "snapshot vCPU state count {} != expected {vcpu_count}",
                    vmstate.vcpus.len()
                )));
            }

            map_memory_image_private(&mem, &mem_file)?;
            restore_vm_wide_state(vm.fd(), &vmstate.vm_wide)?;

            let mut vcpus = Vec::with_capacity(usize::from(vcpu_count));
            for (expected_id, vcpu_state) in vmstate.vcpus.iter().enumerate() {
                let id = u8::try_from(expected_id)
                    .map_err(|_| VmmError::InvalidConfig("vCPU id exceeds u8".into()))?;
                if vcpu_state.id != id {
                    return Err(VmmError::InvalidConfig(format!(
                        "snapshot vCPU ordering mismatch: found {}, expected {id}",
                        vcpu_state.id
                    )));
                }
                let vcpu = vm.create_vcpu(id)?;
                configure_cpuid(vm.kvm(), vcpu.fd(), id, vcpu_count)?;
                restore_vcpu_state(vm.fd(), vcpu.fd(), vcpu_state)?;
                vcpus.push(vcpu);
            }

            let mut serial = SerialCom1::new(console_sink);
            serial.restore(vmstate.serial);
            bus.prepare_restore_all(&vmstate.devices)?;

            let lifecycle = VmLifecycle::new_restore();
            Ok(Self {
                vm,
                mem,
                backing_memory: Some(Arc::new(mem_file)),
                memory_mib,
                ram_layout,
                bus: Arc::new(bus),
                serial: Arc::new(Mutex::new(serial)),
                vcpus,
                coord: Arc::new(VcpuCoordinator::new(vcpu_count, lifecycle)),
            })
        }

        /// Transitions a parked restored VM into `CheckOnlyValidated` without
        /// ever activating device queues or executing any vCPU instruction.
        ///
        /// # Errors
        /// Returns [`VmmError::Hypervisor`] if the VM is not currently in
        /// `RestoringBarrier` or the coordinator mutex is poisoned.
        pub fn complete_check_restore(&mut self) -> Result<()> {
            let mut st = self
                .coord
                .state
                .lock()
                .map_err(|_| VmmError::Hypervisor("coordinator mutex poisoned".into()))?;
            if !st.lifecycle.complete_check_restore() {
                return Err(VmmError::Hypervisor(format!(
                    "cannot complete check-restore in phase {:?}",
                    st.lifecycle.phase()
                )));
            }
            Ok(())
        }

        /// Releases the restore barrier after `COMMIT_RESTORE`: activates
        /// restored device queues, rotates `VMGenID`, and pulses ACPI GED GSI 23.
        ///
        /// # Errors
        /// Returns an error if the VM is not in `RestoringBarrier`, if committing
        /// restored devices fails, or if updating `VMGenID` fails.
        pub fn commit_restore(&mut self) -> Result<()> {
            {
                let mut st = self
                    .coord
                    .state
                    .lock()
                    .map_err(|_| VmmError::Hypervisor("coordinator mutex poisoned".into()))?;
                if !st.lifecycle.commit_restore() {
                    return Err(VmmError::Hypervisor(format!(
                        "cannot commit restore in phase {:?}",
                        st.lifecycle.phase()
                    )));
                }
            }
            self.bus.commit_restore_all()?;
            let irq = self.vm.irq_arc();
            publish_vmgenid(&self.mem, true, |gsi| irq.trigger_irq(gsi))?;
            Ok(())
        }

        /// Returns a thread-safe synchronous control handle for pause, resume,
        /// and snapshot commands.
        #[must_use]
        pub fn handle(&self) -> X86VmHandle {
            X86VmHandle {
                vm: Arc::clone(&self.vm),
                mem: Arc::clone(&self.mem),
                backing_memory: self.backing_memory.as_ref().map(Arc::clone),
                memory_mib: self.memory_mib,
                bus: Arc::clone(&self.bus),
                serial: Arc::clone(&self.serial),
                coord: Arc::clone(&self.coord),
            }
        }

        /// Returns a reference to guest memory.
        #[must_use]
        pub fn memory(&self) -> &Arc<GuestMemoryMmap> {
            &self.mem
        }

        /// Returns the planned RAM layout.
        #[must_use]
        pub fn ram_layout(&self) -> X86RamLayout {
            self.ram_layout
        }

        /// Runs all vCPUs until the guest shuts down or resets.
        ///
        /// # Errors
        /// Returns an error if the VM lifecycle prohibits execution, spawning
        /// vCPU threads fails, or a vCPU encounters a fatal KVM error.
        pub fn run(mut self) -> Result<()> {
            {
                let st = self
                    .coord
                    .state
                    .lock()
                    .map_err(|_| VmmError::Hypervisor("coordinator mutex poisoned".into()))?;
                if !st.lifecycle.vcpus_may_run() {
                    return Err(VmmError::Hypervisor(format!(
                        "refusing to run vCPUs in lifecycle phase {:?}",
                        st.lifecycle.phase()
                    )));
                }
            }

            install_vcpu_kick_handler();
            let _vm_keepalive = Arc::clone(&self.vm);
            let _mem_keepalive = Arc::clone(&self.mem);
            let mut handles = Vec::with_capacity(self.vcpus.len());
            for vcpu in self.vcpus.drain(..) {
                let vm = Arc::clone(&self.vm);
                let bus = Arc::clone(&self.bus);
                let serial = Arc::clone(&self.serial);
                let coord = Arc::clone(&self.coord);
                let handle = std::thread::Builder::new()
                    .name(format!("kumoba-vcpu-{}", vcpu.id()))
                    .spawn(move || {
                        // SAFETY: `pthread_self()` is always safe to call on the current thread.
                        let self_tid = unsafe { libc::pthread_self() };
                        if let Ok(mut st) = coord.state.lock() {
                            st.tids.push(self_tid);
                            st.started_count += 1;
                            coord.cv.notify_all();
                        }
                        run_vcpu_loop(&vm, vcpu, &bus, &serial, &coord)
                    })
                    .map_err(VmmError::Io)?;
                handles.push(handle);
            }
            let mut first_err: Option<VmmError> = None;
            for handle in handles {
                match handle.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                    Err(_) => {
                        if first_err.is_none() {
                            first_err = Some(VmmError::Hypervisor("vCPU thread panicked".into()));
                        }
                    }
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
            // SAFETY: Installs a no-op signal handler without SA_RESTART so
            // `pthread_kill(tid, SIGUSR1)` interrupts `KVM_RUN` with `EINTR`.
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = vcpu_kick_signal_handler as *const () as usize;
                libc::sigemptyset(&raw mut sa.sa_mask);
                sa.sa_flags = 0;
                libc::sigaction(libc::SIGUSR1, &raw const sa, std::ptr::null_mut());
            }
        });
    }

    fn park_vcpu_while_paused(vm: &KvmX86Vm, vcpu: &KvmX86Vcpu, coord: &VcpuCoordinator) -> bool {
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
                let captured = capture_vcpu_state(vm.kvm(), vm.fd(), vcpu.id(), vcpu.fd());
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
        vm: &KvmX86Vm,
        mut vcpu: KvmX86Vcpu,
        bus: &MmioBus,
        serial: &Mutex<SerialCom1>,
        coord: &VcpuCoordinator,
    ) -> Result<()> {
        let mut loop_err: Option<VmmError> = None;
        while !coord.shutdown_flag.load(Ordering::Acquire) {
            if coord.pause_flag.load(Ordering::Acquire) {
                if park_vcpu_while_paused(vm, &vcpu, coord) {
                    break;
                }
                continue;
            }
            match vcpu.fd.run() {
                Ok(KvmExit::MmioRead(addr, data)) => {
                    bus.read(addr, data);
                }
                Ok(KvmExit::MmioWrite(addr, data)) => {
                    bus.write(addr, data);
                }
                Ok(KvmExit::IoIn(port, data)) => {
                    if (COM1_BASE..=COM1_END).contains(&port) && data.len() == 1 {
                        data[0] = serial.lock().map_or(0, |s| s.read(port - COM1_BASE));
                    } else if port == 0x70
                        || port == 0x71
                        || port == ACPI_SLEEP_CTRL_PORT
                        || port == ACPI_SLEEP_STATUS_PORT
                    {
                        // Return 0 so Linux's rtc_cmos probe does not spin ~1.3s on UIP=0xff
                        // and ACPI S5 sleep status reads WAK_STS = 0 cleanly.
                        data.fill(0);
                    } else {
                        data.fill(0xff);
                    }
                }
                Ok(KvmExit::IoOut(port, data)) => {
                    if (COM1_BASE..=COM1_END).contains(&port) && data.len() == 1 {
                        if let Ok(mut s) = serial.lock() {
                            s.write(port - COM1_BASE, data[0]);
                        }
                    } else if (port == I8042_CMD_PORT && data.first() == Some(&I8042_CMD_RESET))
                        || (port == ACPI_SLEEP_CTRL_PORT
                            && data.first().is_some_and(|b| (b & 0x20) != 0))
                        || (port == ACPI_RESET_PORT && data.first() == Some(&ACPI_RESET_VALUE))
                    {
                        coord.signal_shutdown();
                        break;
                    }
                }
                Ok(KvmExit::Shutdown | KvmExit::SystemEvent(_, _)) => {
                    coord.signal_shutdown();
                    break;
                }
                Ok(_) => {}
                Err(e) if e.errno() == libc::EINTR || e.errno() == libc::EAGAIN => {}
                Err(e) => {
                    coord.signal_shutdown();
                    loop_err = Some(VmmError::Hypervisor(format!("KVM_RUN: {e}")));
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

    /// Decision returned by the host across the restore barrier.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum RestoreDecision {
        /// Validate-only (`check-restore`): exit cleanly without starting vCPUs.
        CheckOnly,
        /// Commit restore and start guest execution.
        Commit,
    }

    type ConsoleSink = Arc<Mutex<Box<dyn Write + Send>>>;

    fn build_sandbox_devices(
        config: &VmmConfig,
    ) -> Result<(ConsoleSink, Vec<Box<dyn VirtioDevice>>)> {
        if config.mounts.len() != config.mount_ids.len() {
            return Err(VmmError::InvalidConfig(
                "host mount identities must match configured host mounts 1:1".into(),
            ));
        }
        let console_file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&config.console)?;
        let console_sink: ConsoleSink = Arc::new(Mutex::new(Box::new(console_file)));

        let blk = crate::virtio::blk::VirtioBlk::open(&config.disk, &config.disk_format)?;
        let mut extra_devices: Vec<Box<dyn VirtioDevice>> = vec![Box::new(blk)];

        for (index, (mount, mount_id)) in config
            .mounts
            .iter()
            .zip(config.mount_ids.iter())
            .enumerate()
        {
            let tag = format!("kumoba-{index}");
            let fs = crate::virtio::fs::VirtioFs::open_confined(
                tag,
                mount.source.clone(),
                mount_id.clone(),
                mount.read_only,
            )?;
            extra_devices.push(Box::new(fs));
        }

        let mut ports = vec![crate::virtio::vsock::VsockUnixPort {
            port: kumoba_protocol::AGENT_PORT,
            path: config.agent_socket.clone(),
            listen: true,
        }];
        if let Some(egress) = &config.egress_socket {
            ports.push(crate::virtio::vsock::VsockUnixPort {
                port: kumoba_protocol::EGRESS_PORT,
                path: egress.clone(),
                listen: false,
            });
        }
        let vsock = crate::virtio::vsock::VirtioVsock::new(crate::virtio::vsock::GUEST_CID, ports);
        extra_devices.push(Box::new(vsock));
        Ok((console_sink, extra_devices))
    }

    /// Boots or restores a Linux `x86_64` sandbox VM with full restore-barrier
    /// and synchronous control-handle callbacks.
    ///
    /// - When `config.restore` is `Some(dir)`, builds and validates the VM behind
    ///   `VmPhase::RestoringBarrier`, calls `on_restore_ready()`, and either
    ///   completes `check-restore` (returning `Ok(true)`) or commits the restore
    ///   and runs the guest (returning `Ok(false)` on clean guest shutdown).
    /// - Before vCPUs start running, invokes `on_running(handle)` so the caller
    ///   can spawn its synchronous control loop (`pause`, `resume`, `snapshot`).
    ///
    /// # Errors
    /// Returns an error if device initialization, kernel loading, snapshot
    /// restoration, `on_restore_ready`, or VM execution fails.
    pub fn run_x86_64_controlled<FReady, FControl>(
        config: &VmmConfig,
        on_restore_ready: FReady,
        on_running: FControl,
    ) -> Result<bool>
    where
        FReady: FnOnce() -> Result<RestoreDecision>,
        FControl: FnOnce(X86VmHandle),
    {
        let (console_sink, extra_devices) = build_sandbox_devices(config)?;
        let vm = if let Some(snapshot_dir) = &config.restore {
            let mut restored = X86MicroVm::build_restore(
                snapshot_dir,
                config.memory_mib,
                config.vcpus,
                console_sink,
                extra_devices,
            )?;
            match on_restore_ready()? {
                RestoreDecision::CheckOnly => {
                    restored.complete_check_restore()?;
                    return Ok(true);
                }
                RestoreDecision::Commit => {
                    restored.commit_restore()?;
                    restored
                }
            }
        } else {
            let kernel = KernelPayload::from_libkrunfw(&config.kernel)?;
            X86MicroVm::build(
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

    /// Boots and runs a single Linux `x86_64` sandbox VM from [`crate::VmmConfig`]
    /// until the guest shuts down (without a control pipe or restore barrier).
    ///
    /// # Errors
    /// Propagates any error from [`run_x86_64_controlled`].
    pub fn run_x86_64(config: &VmmConfig) -> Result<()> {
        let _ = run_x86_64_controlled(config, || Ok(RestoreDecision::Commit), |_| {})?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::path::PathBuf;

        struct SharedBuffer(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedBuffer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if let Ok(mut guard) = self.0.lock() {
                    guard.extend_from_slice(buf);
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        #[test]
        fn boots_libkrunfw_x86_64_kernel_on_kvm_when_available() {
            if !Path::new("/dev/kvm").exists() {
                return;
            }
            let fw_path = std::env::var_os("KUMOBAD_LIBKRUNFW")
                .map(PathBuf::from)
                .or_else(|| {
                    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .join("../../.local/libkrunfw/lib/x86_64-linux-gnu/libkrunfw.so.6");
                    p.is_file().then_some(p)
                });
            let Some(fw_path) = fw_path else {
                return;
            };
            let kernel = KernelPayload::from_libkrunfw(&fw_path).expect("load libkrunfw");
            let captured = Arc::new(Mutex::new(Vec::new()));
            let sink: Arc<Mutex<Box<dyn Write + Send>>> =
                Arc::new(Mutex::new(Box::new(SharedBuffer(Arc::clone(&captured)))));

            let vm = X86MicroVm::build(256, 2, &kernel, false, b"loglevel=7", sink, Vec::new())
                .expect("build X86MicroVm");
            vm.run().expect("run X86MicroVm until clean shutdown");

            let log = String::from_utf8_lossy(&captured.lock().unwrap()).into_owned();
            assert!(
                log.contains("ACPI:") || log.contains("ACPI "),
                "expected ACPI initialization on virtio-console output, got:\n{log}"
            );
            assert!(
                log.contains("VFS:") || log.contains("NET: Registered PF_VSOCK"),
                "expected full Linux kernel init through VFS on virtio-console output, got:\n{log}"
            );
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use runtime::{
    KvmHypervisor, KvmIrqController, KvmX86Vcpu, KvmX86Vm, MmioBus, RestoreDecision, X86MicroVm,
    X86VmHandle, run_x86_64, run_x86_64_controlled,
};
