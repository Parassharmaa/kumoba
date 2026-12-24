//! macOS Apple Silicon (`aarch64-apple-darwin`) `Hypervisor.framework` backend
//! with macOS 15+ kernel `GICv3`, Verus-verified MMIO decoder & vtimer continuity,
//! C SIMD Q0–Q31 state preservation, and parked-vCPU pause/snapshot/restore.

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod ffi;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod runtime {
    use super::ffi::{
        HV_EXIT_REASON_CANCELED, HV_EXIT_REASON_EXCEPTION, HV_EXIT_REASON_VTIMER_ACTIVATED,
        HV_MEMORY_EXEC, HV_MEMORY_READ, HV_MEMORY_WRITE, HV_REG_CPSR, HV_REG_FPCR, HV_REG_FPSR,
        HV_REG_PC, HV_REG_X0, HV_SYS_REG_MPIDR_EL1, HvfGicApi, SAVED_SYS_REGS, hv_check,
        hv_vcpu_create, hv_vcpu_destroy, hv_vcpu_exit_t, hv_vcpu_get_reg, hv_vcpu_get_sys_reg,
        hv_vcpu_get_vtimer_offset, hv_vcpu_run, hv_vcpu_set_reg, hv_vcpu_set_sys_reg,
        hv_vcpu_set_vtimer_mask, hv_vcpu_set_vtimer_offset, hv_vcpu_t, hv_vcpus_exit, hv_vm_create,
        hv_vm_destroy, hv_vm_map, kumoba_hvf_get_q, kumoba_hvf_set_q, mach_absolute_time,
    };
    use crate::{
        ControlCommand, Result, VmmConfig, VmmError,
        backend::{
            IrqController,
            arm64::{
                Arm64MmioBus,
                decode::{
                    EC_DATA_ABORT_LOWER, EC_HVC64, EC_WFX, PsciCall, decode_data_abort_isv,
                    decode_esr_ec, decode_psci_function, finalize_mmio_read,
                },
                fdt::build_arm64_fdt,
                pl011::Pl011Snapshot,
                pl031::Pl031Snapshot,
                regs::{compute_restore_vtimer_offset, guest_cntvct_at},
            },
        },
        cmdline::build_linux_cmdline,
        kernel::KernelPayload,
        layout::{
            ARM64_FDT_MAX_SIZE, ARM64_GICD_BASE, ARM64_GICR_BASE, ARM64_MAX_VCPUS,
            Arm64MmioAllocator, Arm64RamLayout, MIB, plan_aarch64_ram,
        },
        lifecycle::{VmLifecycle, VmPhase},
        snapshot::{
            MmioTransportSnapshot,
            format::{ARCH_AARCH64_HVF, SNAPSHOT_FORMAT_VERSION, SnapshotManifest, VMM_ENGINE_ID},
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
    use serde::{Deserialize, Serialize};
    use std::{
        ffi::c_void,
        io::Write,
        path::Path,
        sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread::JoinHandle,
        time::Duration,
    };
    use vm_memory::{
        Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion as _,
    };

    const PSR_EL1H_DAIF: u64 = 0x3c5;
    const PSCI_VERSION_1_0: u64 = 0x0001_0000;
    const PSCI_RET_SUCCESS: u64 = 0;
    const PSCI_RET_NOT_SUPPORTED: u64 = (-1i64).cast_unsigned();
    const PSCI_RET_INVALID_PARAMS: u64 = (-2i64).cast_unsigned();
    const PSCI_RET_ALREADY_ON: u64 = (-4i64).cast_unsigned();

    /// `MPIDR_EL1` affinity of vCPU `id`: `Aff0 = id`, all other levels zero.
    ///
    /// Must match the FDT `cpu@N/reg` value and the PSCI target decoding. It is
    /// derived from the vCPU index, so snapshots do not need to carry it.
    fn vcpu_mpidr(id: u8) -> u64 {
        u64::from(id)
    }

    /// Decision returned by the host across the macOS HVF restore barrier.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum HvfRestoreDecision {
        /// Validate-only (`check-restore`): exit cleanly without starting vCPUs.
        CheckOnly,
        /// Commit restore and release parked vCPUs.
        Commit,
    }

    /// Serialized HVF state for one Apple Silicon vCPU.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct HvfVcpuState {
        pub id: u8,
        pub powered_on: bool,
        pub x_regs: [u64; 31],
        pub pc: u64,
        pub cpsr: u64,
        pub fpcr: u64,
        pub fpsr: u64,
        pub q_regs: Vec<[u8; 16]>,
        pub sys_regs: Vec<(u16, u64)>,
        pub icc_regs: Vec<(u16, u64)>,
    }

    /// Complete serialized state stored in `<snapshot_dir>/vmstate.json` for macOS HVF.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct HvfVmState {
        pub guest_cntvct: u64,
        pub gic_state: Vec<u8>,
        pub vcpus: Vec<HvfVcpuState>,
        pub pl011: Pl011Snapshot,
        pub pl031: Pl031Snapshot,
        pub devices: Vec<MmioTransportSnapshot>,
    }

    struct HvfIrqController {
        gic: Arc<HvfGicApi>,
    }

    impl IrqController for HvfIrqController {
        fn trigger_irq(&self, spi: u32) -> Result<()> {
            self.gic.pulse_spi(spi)
        }
    }

    #[derive(Clone, Copy)]
    struct CpuStartRequest {
        entry_pc: u64,
        context_id: u64,
    }

    /// Setup stages every vCPU passes together before any of them runs.
    ///
    /// `Hypervisor.framework` treats the GIC topology as final once a vCPU runs,
    /// and accepts saved GIC state only after all vCPUs exist with their affinity.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum SetupStage {
        /// vCPUs are being created and given their `MPIDR_EL1` affinity.
        Create,
        /// The GIC is complete. vCPUs load their initial or saved registers.
        LoadRegisters,
        /// Every vCPU is loaded and may enter the guest.
        Run,
    }

    struct HvfCoordState {
        stage: SetupStage,
        stage_done_count: usize,
        lifecycle: VmLifecycle,
        pause_requested: bool,
        shutdown: bool,
        paused_count: usize,
        exited_count: usize,
        capture_epoch: u64,
        pause_guest_cntvct: u64,
        active_vtimer_offset: u64,
        captured_vcpus: Vec<Result<HvfVcpuState>>,
        vcpu_handles: Vec<Option<hv_vcpu_t>>,
        cpu_powered_on: Vec<bool>,
        cpu_start_req: Vec<Option<CpuStartRequest>>,
    }

    struct HvfCoordinator {
        vcpu_count: usize,
        pause_flag: AtomicBool,
        shutdown_flag: AtomicBool,
        state: Mutex<HvfCoordState>,
        cv: Condvar,
    }

    impl HvfCoordinator {
        fn new(vcpu_count: u8, lifecycle: VmLifecycle, initial_offset: u64) -> Self {
            let n = usize::from(vcpu_count);
            let mut powered = vec![false; n];
            if n > 0 {
                powered[0] = true;
            }
            Self {
                vcpu_count: n,
                pause_flag: AtomicBool::new(false),
                shutdown_flag: AtomicBool::new(false),
                state: Mutex::new(HvfCoordState {
                    stage: SetupStage::Create,
                    stage_done_count: 0,
                    lifecycle,
                    pause_requested: false,
                    shutdown: false,
                    paused_count: 0,
                    exited_count: 0,
                    capture_epoch: 0,
                    pause_guest_cntvct: 0,
                    active_vtimer_offset: initial_offset,
                    captured_vcpus: Vec::new(),
                    vcpu_handles: vec![None; n],
                    cpu_powered_on: powered,
                    cpu_start_req: vec![None; n],
                }),
                cv: Condvar::new(),
            }
        }

        /// vCPU side: reports the current stage done, then waits for `next`.
        /// Returns `false` when the VM shut down instead.
        fn finish_stage(&self, next: SetupStage) -> bool {
            let Ok(mut st) = self.state.lock() else {
                return false;
            };
            st.stage_done_count += 1;
            self.cv.notify_all();
            while st.stage < next && !st.shutdown {
                let Ok(woken) = self.cv.wait(st) else {
                    return false;
                };
                st = woken;
            }
            !st.shutdown
        }

        /// Builder side: waits until `vcpus` vCPUs finished the current stage.
        /// Returns `false` when a vCPU failed and shut the VM down.
        fn wait_stage_done(&self, vcpus: usize) -> bool {
            let Ok(mut st) = self.state.lock() else {
                return false;
            };
            while st.stage_done_count < vcpus && !st.shutdown {
                let Ok(woken) = self.cv.wait(st) else {
                    return false;
                };
                st = woken;
            }
            !st.shutdown
        }

        /// Builder side: releases every vCPU into `stage`.
        fn enter_stage(&self, stage: SetupStage) {
            if let Ok(mut st) = self.state.lock() {
                st.stage = stage;
                st.stage_done_count = 0;
                self.cv.notify_all();
            }
        }

        fn kick_all_vcpus(handles: &[hv_vcpu_t]) {
            if !handles.is_empty() {
                let count = u32::try_from(handles.len()).unwrap_or(0);
                // SAFETY: `handles` are live `hv_vcpu_t` handles in this process.
                unsafe {
                    let _ = hv_vcpus_exit(handles.as_ptr(), count);
                }
            }
        }

        fn signal_shutdown(&self) {
            self.shutdown_flag.store(true, Ordering::Release);
            if let Ok(mut st) = self.state.lock() {
                st.shutdown = true;
                st.lifecycle.mark_stopped();
                let handles: Vec<hv_vcpu_t> = st.vcpu_handles.iter().flatten().copied().collect();
                self.cv.notify_all();
                drop(st);
                Self::kick_all_vcpus(&handles);
            }
        }
    }

    /// Thread-safe synchronous control handle for a running macOS HVF microVM.
    #[derive(Clone)]
    pub struct HvfVmHandle {
        gic: Arc<HvfGicApi>,
        mem: Arc<GuestMemoryMmap>,
        memory_mib: u32,
        vcpu_count: u8,
        bus: Arc<Arm64MmioBus>,
        coord: Arc<HvfCoordinator>,
    }

    impl HvfVmHandle {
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

        /// Synchronously pauses all HVF vCPUs and freezes the guest virtual counter.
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
                    .map_err(|_| VmmError::Hypervisor("HVF coordinator poisoned".into()))?;
                if st.lifecycle.phase() == VmPhase::Paused {
                    return Ok(());
                }
                if st.shutdown || !st.lifecycle.begin_pause() {
                    return Err(VmmError::Hypervisor(format!(
                        "cannot pause HVF VM in phase {:?}",
                        st.lifecycle.phase()
                    )));
                }
                st.pause_requested = true;
                self.coord.pause_flag.store(true, Ordering::Release);
                while st.paused_count < self.coord.vcpu_count && !st.shutdown {
                    let handles: Vec<hv_vcpu_t> =
                        st.vcpu_handles.iter().flatten().copied().collect();
                    drop(st);
                    HvfCoordinator::kick_all_vcpus(&handles);
                    st = self
                        .coord
                        .state
                        .lock()
                        .map_err(|_| VmmError::Hypervisor("HVF coordinator poisoned".into()))?;
                    if st.paused_count >= self.coord.vcpu_count || st.shutdown {
                        break;
                    }
                    let (next_st, _) = self
                        .coord
                        .cv
                        .wait_timeout(st, Duration::from_millis(5))
                        .map_err(|_| VmmError::Hypervisor("HVF coordinator poisoned".into()))?;
                    st = next_st;
                }
                if st.shutdown {
                    st.lifecycle.mark_stopped();
                    return Err(VmmError::Hypervisor("HVF VM stopped while pausing".into()));
                }
                // Record exact frozen guest CNTVCT at pause time using Verus-verified arithmetic.
                // SAFETY: `mach_absolute_time()` is thread-safe with no preconditions.
                let host_now = unsafe { mach_absolute_time() };
                st.pause_guest_cntvct = guest_cntvct_at(host_now, st.active_vtimer_offset);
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
                .map_err(|_| VmmError::Hypervisor("HVF coordinator poisoned".into()))?;
            let _ = st.lifecycle.finish_pause();
            Ok(())
        }

        /// Synchronously resumes all devices and vCPUs with continuous `CNTVCT`.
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
                    .map_err(|_| VmmError::Hypervisor("HVF coordinator poisoned".into()))?;
                if st.lifecycle.phase() == VmPhase::Running {
                    return Ok(());
                }
                if st.lifecycle.phase() != VmPhase::Paused {
                    return Err(VmmError::Hypervisor(format!(
                        "cannot resume HVF VM in phase {:?}",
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
                .map_err(|_| VmmError::Hypervisor("HVF coordinator poisoned".into()))?;
            // Recompute VM-wide vtimer_offset so CNTVCT resumes continuously without jump.
            // SAFETY: `mach_absolute_time()` has no preconditions.
            let host_now = unsafe { mach_absolute_time() };
            st.active_vtimer_offset =
                compute_restore_vtimer_offset(host_now, st.pause_guest_cntvct);
            let _ = st.lifecycle.resume(true);
            st.pause_requested = false;
            self.coord.pause_flag.store(false, Ordering::Release);
            self.coord.cv.notify_all();
            Ok(())
        }

        /// Captures a sparse macOS HVF snapshot into `dir`.
        ///
        /// # Errors
        ///
        /// Returns an error if pausing the VM, capturing vCPU/GIC/device state,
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
                    .map_err(|_| VmmError::Hypervisor("HVF coordinator poisoned".into()))?;
                st.lifecycle.phase() == VmPhase::Paused
            };
            if !already_paused {
                self.pause()?;
            }
            match self.capture_while_paused(dir, already_paused, sync) {
                Ok(()) => {
                    let mut st = self
                        .coord
                        .state
                        .lock()
                        .map_err(|_| VmmError::Hypervisor("HVF coordinator poisoned".into()))?;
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
            let (vcpus, guest_cntvct) = {
                let mut st = self
                    .coord
                    .state
                    .lock()
                    .map_err(|_| VmmError::Hypervisor("HVF coordinator poisoned".into()))?;
                if !st.lifecycle.begin_snapshot(already_paused) {
                    return Err(VmmError::Hypervisor(format!(
                        "cannot capture HVF snapshot in phase {:?}",
                        st.lifecycle.phase()
                    )));
                }
                let cnt = st.pause_guest_cntvct;
                st.captured_vcpus.clear();
                st.capture_epoch = st.capture_epoch.wrapping_add(1);
                self.coord.cv.notify_all();
                while st.captured_vcpus.len() < self.coord.vcpu_count && !st.shutdown {
                    st = self
                        .coord
                        .cv
                        .wait(st)
                        .map_err(|_| VmmError::Hypervisor("HVF coordinator poisoned".into()))?;
                }
                if st.shutdown {
                    return Err(VmmError::Hypervisor(
                        "HVF VM stopped during snapshot".into(),
                    ));
                }
                let drained = std::mem::take(&mut st.captured_vcpus);
                let mut states = Vec::with_capacity(drained.len());
                for item in drained {
                    states.push(item?);
                }
                states.sort_by_key(|v| v.id);
                (states, cnt)
            };

            let gic_state = self.gic.save_state()?;
            let (pl011, pl031) = self.bus.snapshot_peripherals()?;
            let devices = self.bus.snapshot_all()?;
            let vmstate = HvfVmState {
                guest_cntvct,
                gic_state,
                vcpus,
                pl011,
                pl031,
                devices,
            };
            let manifest = SnapshotManifest {
                manifest_version: SNAPSHOT_FORMAT_VERSION,
                vmm: VMM_ENGINE_ID.to_string(),
                arch_id: ARCH_AARCH64_HVF,
                vcpus: self.vcpu_count,
                memory_mib: self.memory_mib,
                device_ids: self.bus.device_ids(),
                has_vmgenid: false,
                memory_bytes: u64::from(self.memory_mib) * MIB,
            };
            write_snapshot_dir_with_options(dir, &manifest, &vmstate, &self.mem, None, sync)
        }
    }

    fn capture_hvf_vcpu(
        id: u8,
        vcpu: hv_vcpu_t,
        powered_on: bool,
        gic: &HvfGicApi,
    ) -> Result<HvfVcpuState> {
        let mut x_regs = [0u64; 31];
        let mut pc = 0u64;
        let mut cpsr = 0u64;
        let mut fpcr = 0u64;
        let mut fpsr = 0u64;
        // SAFETY: Valid `hv_vcpu_t` accessed from its owning thread while parked.
        unsafe {
            for (idx, dst) in x_regs.iter_mut().enumerate() {
                hv_check(
                    "hv_vcpu_get_reg",
                    hv_vcpu_get_reg(vcpu, HV_REG_X0 + u32::try_from(idx).unwrap_or(0), dst),
                )?;
            }
            hv_check(
                "hv_vcpu_get_reg(PC)",
                hv_vcpu_get_reg(vcpu, HV_REG_PC, &raw mut pc),
            )?;
            hv_check(
                "hv_vcpu_get_reg(CPSR)",
                hv_vcpu_get_reg(vcpu, HV_REG_CPSR, &raw mut cpsr),
            )?;
            hv_check(
                "hv_vcpu_get_reg(FPCR)",
                hv_vcpu_get_reg(vcpu, HV_REG_FPCR, &raw mut fpcr),
            )?;
            hv_check(
                "hv_vcpu_get_reg(FPSR)",
                hv_vcpu_get_reg(vcpu, HV_REG_FPSR, &raw mut fpsr),
            )?;
        }
        let mut q_regs = Vec::with_capacity(32);
        for reg in 0u32..32 {
            let mut bytes = [0u8; 16];
            // SAFETY: C shim copies 16-byte SIMD vector into `bytes`.
            let rc = unsafe { kumoba_hvf_get_q(vcpu, reg, bytes.as_mut_ptr()) };
            hv_check("kumoba_hvf_get_q", rc)?;
            q_regs.push(bytes);
        }
        let mut sys_regs = Vec::with_capacity(SAVED_SYS_REGS.len());
        for &reg in SAVED_SYS_REGS {
            let mut val = 0u64;
            // SAFETY: Documented HVF sysreg on owning vCPU thread.
            let rc = unsafe { hv_vcpu_get_sys_reg(vcpu, reg, &raw mut val) };
            hv_check("hv_vcpu_get_sys_reg", rc)?;
            sys_regs.push((reg, val));
        }
        let icc_regs = gic.save_icc(vcpu)?;
        Ok(HvfVcpuState {
            id,
            powered_on,
            x_regs,
            pc,
            cpsr,
            fpcr,
            fpsr,
            q_regs,
            sys_regs,
            icc_regs,
        })
    }

    /// Returns the first register a restore needs that `saved` does not hold.
    fn missing_sys_reg(saved: &[(u16, u64)]) -> Option<u16> {
        (SAVED_SYS_REGS.iter().copied()).find(|reg| !saved.iter().any(|(id, _)| id == reg))
    }

    fn restore_hvf_vcpu(
        vcpu: hv_vcpu_t,
        state: &HvfVcpuState,
        vtimer_offset: u64,
        gic: &HvfGicApi,
    ) -> Result<()> {
        if state.q_regs.len() != 32 {
            return Err(VmmError::InvalidConfig(format!(
                "HVF snapshot expected 32 Q registers, found {}",
                state.q_regs.len()
            )));
        }
        if let Some(missing) = missing_sys_reg(&state.sys_regs) {
            return Err(VmmError::InvalidConfig(format!(
                "HVF snapshot lacks system register {missing:#x}; Kumoba 0.24.0 and older \
                 did not save the guest's pointer-authentication keys"
            )));
        }
        // SAFETY: Valid `hv_vcpu_t` accessed from its owning thread before running.
        unsafe {
            for (idx, &val) in state.x_regs.iter().enumerate() {
                hv_check(
                    "hv_vcpu_set_reg",
                    hv_vcpu_set_reg(vcpu, HV_REG_X0 + u32::try_from(idx).unwrap_or(0), val),
                )?;
            }
            hv_check(
                "hv_vcpu_set_reg(PC)",
                hv_vcpu_set_reg(vcpu, HV_REG_PC, state.pc),
            )?;
            hv_check(
                "hv_vcpu_set_reg(CPSR)",
                hv_vcpu_set_reg(vcpu, HV_REG_CPSR, state.cpsr),
            )?;
            hv_check(
                "hv_vcpu_set_reg(FPCR)",
                hv_vcpu_set_reg(vcpu, HV_REG_FPCR, state.fpcr),
            )?;
            hv_check(
                "hv_vcpu_set_reg(FPSR)",
                hv_vcpu_set_reg(vcpu, HV_REG_FPSR, state.fpsr),
            )?;
            for (reg, bytes) in state.q_regs.iter().enumerate() {
                let rc = kumoba_hvf_set_q(vcpu, u32::try_from(reg).unwrap_or(0), bytes.as_ptr());
                hv_check("kumoba_hvf_set_q", rc)?;
            }
            for &(reg, val) in &state.sys_regs {
                if !SAVED_SYS_REGS.contains(&reg) {
                    return Err(VmmError::InvalidConfig(format!(
                        "unexpected HVF sysreg {reg:#x}"
                    )));
                }
                hv_check("hv_vcpu_set_sys_reg", hv_vcpu_set_sys_reg(vcpu, reg, val))?;
            }
            hv_check(
                "hv_vcpu_set_vtimer_offset",
                hv_vcpu_set_vtimer_offset(vcpu, vtimer_offset),
            )?;
        }
        gic.restore_icc(vcpu, &state.icc_regs)
    }

    type ConsoleSink = Arc<Mutex<Box<dyn Write + Send>>>;

    enum VcpuInitMode {
        ColdBoot { fdt_addr: u64, entry_addr: u64 },
        Restored(HvfVcpuState),
    }

    /// Assembled macOS Apple Silicon HVF microVM.
    pub struct HvfMicroVm {
        gic: Arc<HvfGicApi>,
        mem: Arc<GuestMemoryMmap>,
        memory_mib: u32,
        vcpu_count: u8,
        bus: Arc<Arm64MmioBus>,
        coord: Arc<HvfCoordinator>,
        vcpu_threads: Vec<JoinHandle<Result<()>>>,
    }

    impl Drop for HvfMicroVm {
        fn drop(&mut self) {
            // vCPUs may still be parked before their first run (check-restore, setup error).
            if !self.vcpu_threads.is_empty() {
                self.coord.signal_shutdown();
                let _ = self.join_vcpus();
            }
            // SAFETY: Releases process-global HVF VM instance after all vCPU threads exit.
            unsafe {
                let _ = hv_vm_destroy();
            }
        }
    }

    impl HvfMicroVm {
        fn open_vm_and_ram(
            memory_mib: u32,
            vcpu_count: u8,
        ) -> Result<(Arc<HvfGicApi>, Arc<GuestMemoryMmap>, Arm64RamLayout)> {
            if vcpu_count == 0 || vcpu_count > ARM64_MAX_VCPUS {
                return Err(VmmError::InvalidConfig(format!(
                    "HVF vCPU count {vcpu_count} out of range 1..={ARM64_MAX_VCPUS}"
                )));
            }
            let ram_layout = plan_aarch64_ram(memory_mib).ok_or_else(|| {
                VmmError::InvalidConfig(format!("invalid HVF memory size: {memory_mib} MiB"))
            })?;
            let size = usize::try_from(ram_layout.ram.size)
                .map_err(|_| VmmError::InvalidConfig("HVF RAM size exceeds usize".into()))?;
            let mem = Arc::new(
                GuestMemoryMmap::from_ranges(&[(GuestAddress(ram_layout.ram.base), size)])
                    .map_err(|e| VmmError::Hypervisor(format!("allocate HVF RAM: {e}")))?,
            );
            // SAFETY: Creates the process-wide HVF VM.
            unsafe {
                hv_check("hv_vm_create", hv_vm_create(std::ptr::null_mut()))?;
            }
            let gic = Arc::new(HvfGicApi::load()?);
            gic.create(ARM64_GICD_BASE, ARM64_GICR_BASE)?;
            Ok((gic, mem, ram_layout))
        }

        /// Maps guest RAM into the VM.
        ///
        /// HVF binds the host pages present at this call, so a snapshot image must
        /// already be mapped over `mem`: later `MAP_FIXED` remaps never reach the guest.
        fn map_guest_ram(mem: &GuestMemoryMmap) -> Result<()> {
            for region in mem.iter() {
                let len = usize::try_from(region.len())
                    .map_err(|_| VmmError::InvalidConfig("HVF RAM size exceeds usize".into()))?;
                // SAFETY: `region` is a live host mapping of `len` bytes owned by `mem`,
                // which `HvfMicroVm` keeps until after `hv_vm_destroy`.
                unsafe {
                    hv_check(
                        "hv_vm_map",
                        hv_vm_map(
                            region.as_ptr().cast::<c_void>(),
                            region.start_addr().0,
                            len,
                            HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC,
                        ),
                    )?;
                }
            }
            Ok(())
        }

        fn build_bus(
            mem: &Arc<GuestMemoryMmap>,
            ram_layout: Arm64RamLayout,
            gic: &Arc<HvfGicApi>,
            console_sink: ConsoleSink,
            extra_devices: Vec<Box<dyn VirtioDevice>>,
        ) -> Result<Arm64MmioBus> {
            let mut allocator = Arm64MmioAllocator::new();
            let mut bus = Arm64MmioBus::new(Arc::clone(&console_sink));
            let irq: Arc<dyn IrqController> = Arc::new(HvfIrqController {
                gic: Arc::clone(gic),
            });
            let mut devices: Vec<Box<dyn VirtioDevice>> = vec![
                Box::new(VirtioConsole::with_shared_sink(console_sink)),
                Box::new(VirtioRng::new()?),
                Box::new(VirtioBalloon::new()),
            ];
            devices.extend(extra_devices);
            for dev in devices {
                let slot = allocator.alloc().ok_or_else(|| {
                    VmmError::InvalidConfig("exceeded maximum ARM64 MMIO slots".into())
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

        /// Builds a cold-boot macOS Apple Silicon HVF microVM.
        ///
        /// # Errors
        ///
        /// Returns an error if the VM configuration is invalid, HVF or `GICv3`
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
            let (gic, mem, ram_layout) = Self::open_vm_and_ram(memory_mib, vcpu_count)?;
            let cmdline_bytes = build_linux_cmdline(egress_enabled, extra_cmdline)
                .ok_or_else(|| VmmError::InvalidConfig("invalid HVF kernel cmdline".into()))?;
            let cmdline =
                std::str::from_utf8(cmdline_bytes.strip_suffix(&[0]).unwrap_or(&cmdline_bytes))
                    .map_err(|_| VmmError::InvalidConfig("HVF cmdline must be UTF-8".into()))?;

            kernel.validate_placement(
                ram_layout.ram.base,
                ram_layout.ram.size,
                ram_layout.fdt_addr,
                usize::try_from(ARM64_FDT_MAX_SIZE).unwrap_or(0),
            )?;
            mem.write_slice(kernel.bytes(), GuestAddress(kernel.load_addr()))
                .map_err(|e| VmmError::Hypervisor(format!("write HVF kernel: {e}")))?;

            let bus = Self::build_bus(&mem, ram_layout, &gic, console_sink, extra_devices)?;
            let dtb = build_arm64_fdt(vcpu_count, ram_layout, cmdline, &bus.slots())?;
            mem.write_slice(&dtb, GuestAddress(ram_layout.fdt_addr))
                .map_err(|e| VmmError::Hypervisor(format!("write HVF FDT: {e}")))?;

            let mut lifecycle = VmLifecycle::new_cold_boot();
            let _ = lifecycle.start_cold_boot();
            let vcpu_inits = (0..vcpu_count)
                .map(|_| VcpuInitMode::ColdBoot {
                    fdt_addr: ram_layout.fdt_addr,
                    entry_addr: kernel.entry_addr(),
                })
                .collect();

            let mut vm = Self {
                gic,
                mem,
                memory_mib,
                vcpu_count,
                bus: Arc::new(bus),
                coord: Arc::new(HvfCoordinator::new(vcpu_count, lifecycle, 0)),
                vcpu_threads: Vec::new(),
            };
            vm.prepare_vcpus(vcpu_inits, None)?;
            Ok(vm)
        }

        /// Loads and validates a macOS HVF snapshot behind `VmPhase::RestoringBarrier`.
        ///
        /// # Errors
        ///
        /// Returns an error if the snapshot is missing, invalid, or incompatible,
        /// or if restoring guest RAM, `GICv3`, vCPU, or device state fails.
        pub fn build_restore(
            snapshot_dir: &Path,
            memory_mib: u32,
            vcpu_count: u8,
            console_sink: ConsoleSink,
            extra_devices: Vec<Box<dyn VirtioDevice>>,
        ) -> Result<Self> {
            let (gic, mem, ram_layout) = Self::open_vm_and_ram(memory_mib, vcpu_count)?;
            let bus = Self::build_bus(&mem, ram_layout, &gic, console_sink, extra_devices)?;
            let expected = SnapshotManifest {
                manifest_version: SNAPSHOT_FORMAT_VERSION,
                vmm: VMM_ENGINE_ID.to_string(),
                arch_id: ARCH_AARCH64_HVF,
                vcpus: vcpu_count,
                memory_mib,
                device_ids: bus.device_ids(),
                has_vmgenid: false,
                memory_bytes: u64::from(memory_mib) * MIB,
            };
            let (_manifest, vmstate, mem_file) =
                load_snapshot_dir::<HvfVmState>(snapshot_dir, &expected)?;
            if vmstate.vcpus.len() != usize::from(vcpu_count) {
                return Err(VmmError::InvalidConfig(format!(
                    "HVF snapshot vCPU count {} != expected {vcpu_count}",
                    vmstate.vcpus.len()
                )));
            }
            // A vCPU's index selects its affinity and therefore its redistributor.
            if let Some((idx, cpu)) =
                (vmstate.vcpus.iter().enumerate()).find(|(idx, cpu)| usize::from(cpu.id) != *idx)
            {
                return Err(VmmError::InvalidConfig(format!(
                    "HVF snapshot has vCPU {} at index {idx}",
                    cpu.id
                )));
            }
            map_memory_image_private(&mem, &mem_file)?;
            bus.restore_peripherals(vmstate.pl011, vmstate.pl031)?;
            bus.prepare_restore_all(&vmstate.devices)?;

            // SAFETY: `mach_absolute_time()` is always safe.
            let host_now = unsafe { mach_absolute_time() };
            let offset = compute_restore_vtimer_offset(host_now, vmstate.guest_cntvct);
            let lifecycle = VmLifecycle::new_restore();
            let coord = Arc::new(HvfCoordinator::new(vcpu_count, lifecycle, offset));
            if let Ok(mut st) = coord.state.lock() {
                for cpu in &vmstate.vcpus {
                    if let Some(slot) = st.cpu_powered_on.get_mut(usize::from(cpu.id)) {
                        *slot = cpu.powered_on;
                    }
                }
            }
            let vcpu_inits = vmstate
                .vcpus
                .into_iter()
                .map(VcpuInitMode::Restored)
                .collect();

            let mut vm = Self {
                gic,
                mem,
                memory_mib,
                vcpu_count,
                bus: Arc::new(bus),
                coord,
                vcpu_threads: Vec::new(),
            };
            vm.prepare_vcpus(vcpu_inits, Some(&vmstate.gic_state))?;
            Ok(vm)
        }

        /// Maps the final guest RAM, creates every vCPU on its own thread, restores saved GIC state once all
        /// affinities are set, loads registers, and leaves the vCPUs parked for
        /// [`Self::run`].
        fn prepare_vcpus(
            &mut self,
            inits: Vec<VcpuInitMode>,
            gic_state: Option<&[u8]>,
        ) -> Result<()> {
            Self::map_guest_ram(&self.mem)?;
            for (id, init) in (0u8..).zip(inits) {
                let gic = Arc::clone(&self.gic);
                let bus = Arc::clone(&self.bus);
                let coord = Arc::clone(&self.coord);
                let handle = std::thread::Builder::new()
                    .name(format!("kumoba-hvf-vcpu-{id}"))
                    .spawn(move || run_hvf_vcpu_thread(id, init, &gic, &bus, &coord))
                    .map_err(VmmError::Io)?;
                self.vcpu_threads.push(handle);
                // HVF saves and restores redistributors in vCPU creation order, not
                // by affinity. Create vCPUs one by one in ID order, or a restore can
                // give a vCPU the pending and active interrupts of another one.
                if !self.coord.wait_stage_done(self.vcpu_threads.len()) {
                    return Err(self.setup_error());
                }
            }
            if let Some(state) = gic_state {
                self.gic.restore_state(state)?;
            }
            self.coord.enter_stage(SetupStage::LoadRegisters);
            if !self.coord.wait_stage_done(self.coord.vcpu_count) {
                return Err(self.setup_error());
            }
            Ok(())
        }

        fn setup_error(&mut self) -> VmmError {
            self.coord.signal_shutdown();
            self.join_vcpus()
                .err()
                .unwrap_or_else(|| VmmError::Hypervisor("HVF vCPU setup stopped".into()))
        }

        /// Waits for every vCPU thread and returns the first failure.
        fn join_vcpus(&mut self) -> Result<()> {
            let mut result = Ok(());
            for thread in self.vcpu_threads.drain(..) {
                let outcome = thread.join().unwrap_or_else(|_| {
                    Err(VmmError::Hypervisor("HVF vCPU thread panicked".into()))
                });
                result = result.and(outcome);
            }
            result
        }

        /// Transitions a parked restored HVF VM into `CheckOnlyValidated`.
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
                .map_err(|_| VmmError::Hypervisor("HVF coordinator poisoned".into()))?;
            if !st.lifecycle.complete_check_restore() {
                return Err(VmmError::Hypervisor(format!(
                    "cannot complete HVF check-restore in phase {:?}",
                    st.lifecycle.phase()
                )));
            }
            Ok(())
        }

        /// Commits a parked restored HVF VM and activates restored virtio queues.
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
                    .map_err(|_| VmmError::Hypervisor("HVF coordinator poisoned".into()))?;
                if !st.lifecycle.commit_restore() {
                    return Err(VmmError::Hypervisor(format!(
                        "cannot commit HVF restore in phase {:?}",
                        st.lifecycle.phase()
                    )));
                }
            }
            self.bus.commit_restore_all()
        }

        /// Returns a thread-safe synchronous control handle.
        #[must_use]
        pub fn handle(&self) -> HvfVmHandle {
            HvfVmHandle {
                gic: Arc::clone(&self.gic),
                mem: Arc::clone(&self.mem),
                memory_mib: self.memory_mib,
                vcpu_count: self.vcpu_count,
                bus: Arc::clone(&self.bus),
                coord: Arc::clone(&self.coord),
            }
        }

        /// Releases all parked HVF vCPUs to run until shutdown or error.
        ///
        /// # Errors
        ///
        /// Returns an error if the VM lifecycle forbids execution or any vCPU thread fails.
        pub fn run(mut self) -> Result<()> {
            {
                let st = self
                    .coord
                    .state
                    .lock()
                    .map_err(|_| VmmError::Hypervisor("HVF coordinator poisoned".into()))?;
                if !st.lifecycle.vcpus_may_run() {
                    return Err(VmmError::Hypervisor(format!(
                        "refusing to run HVF vCPUs in phase {:?}",
                        st.lifecycle.phase()
                    )));
                }
            }
            self.coord.enter_stage(SetupStage::Run);
            self.join_vcpus()
        }
    }

    fn advance_pc(vcpu: hv_vcpu_t) -> Result<()> {
        let mut pc = 0u64;
        // SAFETY: Valid vCPU handle on owning thread.
        unsafe {
            hv_check(
                "hv_vcpu_get_reg(PC)",
                hv_vcpu_get_reg(vcpu, HV_REG_PC, &raw mut pc),
            )?;
            hv_check(
                "hv_vcpu_set_reg(PC)",
                hv_vcpu_set_reg(vcpu, HV_REG_PC, pc.wrapping_add(4)),
            )
        }
    }

    fn run_hvf_vcpu_thread(
        id: u8,
        init: VcpuInitMode,
        gic: &HvfGicApi,
        bus: &Arm64MmioBus,
        coord: &HvfCoordinator,
    ) -> Result<()> {
        // A vCPU that fails or panics must release the peers that wait for it.
        let _stop = ShutdownOnExit(coord);
        run_hvf_vcpu(id, init, gic, bus, coord)
    }

    /// Shuts the VM down when a vCPU thread ends for any reason.
    struct ShutdownOnExit<'a>(&'a HvfCoordinator);

    impl Drop for ShutdownOnExit<'_> {
        fn drop(&mut self) {
            self.0.signal_shutdown();
        }
    }

    #[allow(clippy::too_many_lines)]
    fn run_hvf_vcpu(
        id: u8,
        init: VcpuInitMode,
        gic: &HvfGicApi,
        bus: &Arm64MmioBus,
        coord: &HvfCoordinator,
    ) -> Result<()> {
        let mut vcpu: hv_vcpu_t = 0;
        let mut exit_ptr: *mut hv_vcpu_exit_t = std::ptr::null_mut();
        // SAFETY: HVF requires `hv_vcpu_create` on the thread that runs the vCPU.
        unsafe {
            hv_check(
                "hv_vcpu_create",
                hv_vcpu_create(&raw mut vcpu, &raw mut exit_ptr, std::ptr::null_mut()),
            )?;
        }

        if let Ok(mut st) = coord.state.lock() {
            st.vcpu_handles[usize::from(id)] = Some(vcpu);
            coord.cv.notify_all();
        }

        let initial_offset = coord.state.lock().map_or(0, |s| s.active_vtimer_offset);
        // SAFETY: Valid `hv_vcpu_t` on its owning thread, before any vCPU runs.
        let affinity_res = unsafe {
            hv_check(
                "hv_vcpu_set_sys_reg(MPIDR_EL1)",
                hv_vcpu_set_sys_reg(vcpu, HV_SYS_REG_MPIDR_EL1, vcpu_mpidr(id)),
            )
        };
        let init_res = affinity_res.and_then(|()| {
            if !coord.finish_stage(SetupStage::LoadRegisters) {
                return Ok(());
            }
            match init {
                VcpuInitMode::ColdBoot {
                    fdt_addr,
                    entry_addr,
                } => {
                    if id == 0 {
                        // SAFETY: Configure BSP entry state on owning thread.
                        unsafe {
                            hv_check(
                                "set CPSR",
                                hv_vcpu_set_reg(vcpu, HV_REG_CPSR, PSR_EL1H_DAIF),
                            )
                            .and_then(|()| {
                                hv_check("set X0", hv_vcpu_set_reg(vcpu, HV_REG_X0, fdt_addr))
                            })
                            .and_then(|()| {
                                hv_check("set PC", hv_vcpu_set_reg(vcpu, HV_REG_PC, entry_addr))
                            })
                            .and_then(|()| {
                                hv_check("set vtimer_offset", hv_vcpu_set_vtimer_offset(vcpu, 0))
                            })
                        }
                    } else {
                        Ok(())
                    }
                }
                VcpuInitMode::Restored(saved) => {
                    restore_hvf_vcpu(vcpu, &saved, initial_offset, gic)
                }
            }
        });

        let loop_res = init_res.and_then(|()| {
            if !coord.finish_stage(SetupStage::Run) {
                return Ok(());
            }
            let mut applied_offset = initial_offset;
            while !coord.shutdown_flag.load(Ordering::Acquire) {
                // Wait while paused or powered off (PSCI secondary CPU waiting for CPU_ON).
                let should_exit = {
                    let Ok(mut st) = coord.state.lock() else {
                        break;
                    };
                    let mut counted_paused = false;
                    let mut seen_epoch = st.capture_epoch;
                    loop {
                        if st.shutdown {
                            break true;
                        }
                        if st.pause_requested {
                            if !counted_paused {
                                st.paused_count += 1;
                                counted_paused = true;
                                coord.cv.notify_all();
                            }
                            if st.capture_epoch != seen_epoch {
                                seen_epoch = st.capture_epoch;
                                let powered = st.cpu_powered_on[usize::from(id)];
                                drop(st);
                                let cap = capture_hvf_vcpu(id, vcpu, powered, gic);
                                let Ok(mut re_st) = coord.state.lock() else {
                                    break true;
                                };
                                re_st.captured_vcpus.push(cap);
                                coord.cv.notify_all();
                                st = re_st;
                                continue;
                            }
                            let Ok(next_st) = coord.cv.wait(st) else {
                                break true;
                            };
                            st = next_st;
                            continue;
                        }
                        if counted_paused {
                            st.paused_count = st.paused_count.saturating_sub(1);
                            counted_paused = false;
                            coord.cv.notify_all();
                        }
                        if let Some(req) = st.cpu_start_req[usize::from(id)].take() {
                            st.cpu_powered_on[usize::from(id)] = true;
                            let off = st.active_vtimer_offset;
                            drop(st);
                            // SAFETY: Configure newly powered-on secondary vCPU via PSCI CPU_ON.
                            unsafe {
                                hv_check(
                                    "set CPSR",
                                    hv_vcpu_set_reg(vcpu, HV_REG_CPSR, PSR_EL1H_DAIF),
                                )?;
                                hv_check(
                                    "set X0",
                                    hv_vcpu_set_reg(vcpu, HV_REG_X0, req.context_id),
                                )?;
                                hv_check("set PC", hv_vcpu_set_reg(vcpu, HV_REG_PC, req.entry_pc))?;
                                hv_check(
                                    "set vtimer_offset",
                                    hv_vcpu_set_vtimer_offset(vcpu, off),
                                )?;
                            }
                            applied_offset = off;
                            break false;
                        }
                        if !st.cpu_powered_on[usize::from(id)] {
                            let Ok(next_st) = coord.cv.wait(st) else {
                                break true;
                            };
                            st = next_st;
                            continue;
                        }
                        if st.active_vtimer_offset != applied_offset {
                            applied_offset = st.active_vtimer_offset;
                            // SAFETY: Apply updated VM-wide vtimer_offset after resume.
                            unsafe {
                                hv_check(
                                    "set vtimer_offset",
                                    hv_vcpu_set_vtimer_offset(vcpu, applied_offset),
                                )?;
                            }
                        }
                        break false;
                    }
                };
                if should_exit {
                    break;
                }

                // SAFETY: Valid `hv_vcpu_t` and `exit_ptr` on owning thread.
                let rc = unsafe { hv_vcpu_run(vcpu) };
                hv_check("hv_vcpu_run", rc)?;
                // SAFETY: `exit_ptr` is populated by `hv_vcpu_run`.
                let exit = unsafe { *exit_ptr };
                match exit.reason {
                    HV_EXIT_REASON_CANCELED => {}
                    HV_EXIT_REASON_VTIMER_ACTIVATED => {
                        // SAFETY: Unmask vtimer so next virtual timer interrupt fires.
                        unsafe {
                            let _ = hv_vcpu_set_vtimer_mask(vcpu, false);
                        }
                    }
                    HV_EXIT_REASON_EXCEPTION => {
                        let esr = exit.exception.syndrome;
                        match decode_esr_ec(esr) {
                            EC_DATA_ABORT_LOWER => {
                                if let Some(info) = decode_data_abort_isv(esr) {
                                    let len = usize::from(info.access_size);
                                    let ipa = exit.exception.physical_address;
                                    if info.is_write {
                                        let mut reg_val = 0u64;
                                        if info.srt < 31 {
                                            // SAFETY: Valid general register 0..=30.
                                            unsafe {
                                                hv_check(
                                                    "hv_vcpu_get_reg",
                                                    hv_vcpu_get_reg(
                                                        vcpu,
                                                        HV_REG_X0 + u32::from(info.srt),
                                                        &raw mut reg_val,
                                                    ),
                                                )?;
                                            }
                                        }
                                        let bytes = reg_val.to_le_bytes();
                                        bus.write(ipa, &bytes[..len]);
                                    } else {
                                        let mut buf = [0u8; 8];
                                        bus.read(ipa, &mut buf[..len]);
                                        let raw = u64::from_le_bytes(buf);
                                        let val = finalize_mmio_read(
                                            raw,
                                            info.access_size,
                                            info.sign_extend,
                                            info.sixty_four_bit,
                                        );
                                        if info.srt < 31 {
                                            // SAFETY: Valid general register 0..=30.
                                            unsafe {
                                                hv_check(
                                                    "hv_vcpu_set_reg",
                                                    hv_vcpu_set_reg(
                                                        vcpu,
                                                        HV_REG_X0 + u32::from(info.srt),
                                                        val,
                                                    ),
                                                )?;
                                            }
                                        }
                                    }
                                    advance_pc(vcpu)?;
                                } else {
                                    return Err(VmmError::Hypervisor(format!(
                                        "HVF data abort without ISV at IPA {:#x}, ESR {esr:#x}",
                                        exit.exception.physical_address
                                    )));
                                }
                            }
                            EC_HVC64 => {
                                let mut x0 = 0u64;
                                let mut x1 = 0u64;
                                let mut x2 = 0u64;
                                let mut x3 = 0u64;
                                // SAFETY: Read PSCI arguments from X0..X3.
                                unsafe {
                                    hv_check(
                                        "get X0",
                                        hv_vcpu_get_reg(vcpu, HV_REG_X0, &raw mut x0),
                                    )?;
                                    hv_check(
                                        "get X1",
                                        hv_vcpu_get_reg(vcpu, HV_REG_X0 + 1, &raw mut x1),
                                    )?;
                                    hv_check(
                                        "get X2",
                                        hv_vcpu_get_reg(vcpu, HV_REG_X0 + 2, &raw mut x2),
                                    )?;
                                    hv_check(
                                        "get X3",
                                        hv_vcpu_get_reg(vcpu, HV_REG_X0 + 3, &raw mut x3),
                                    )?;
                                }
                                let ret = match decode_psci_function(x0) {
                                    PsciCall::Version => PSCI_VERSION_1_0,
                                    PsciCall::Features => match decode_psci_function(x1) {
                                        PsciCall::Version
                                        | PsciCall::CpuOn
                                        | PsciCall::CpuOff
                                        | PsciCall::AffinityInfo
                                        | PsciCall::SystemOff
                                        | PsciCall::SystemReset => PSCI_RET_SUCCESS,
                                        _ => PSCI_RET_NOT_SUPPORTED,
                                    },
                                    PsciCall::CpuOn => {
                                        let target =
                                            usize::try_from(x1 & 0xff).unwrap_or(usize::MAX);
                                        if let Ok(mut st) = coord.state.lock() {
                                            if target >= coord.vcpu_count {
                                                PSCI_RET_INVALID_PARAMS
                                            } else if st.cpu_powered_on[target] {
                                                PSCI_RET_ALREADY_ON
                                            } else {
                                                st.cpu_start_req[target] = Some(CpuStartRequest {
                                                    entry_pc: x2,
                                                    context_id: x3,
                                                });
                                                coord.cv.notify_all();
                                                PSCI_RET_SUCCESS
                                            }
                                        } else {
                                            PSCI_RET_INVALID_PARAMS
                                        }
                                    }
                                    PsciCall::CpuOff => {
                                        if let Ok(mut st) = coord.state.lock() {
                                            st.cpu_powered_on[usize::from(id)] = false;
                                        }
                                        PSCI_RET_SUCCESS
                                    }
                                    PsciCall::AffinityInfo => {
                                        let target =
                                            usize::try_from(x1 & 0xff).unwrap_or(usize::MAX);
                                        coord
                                            .state
                                            .lock()
                                            .ok()
                                            .and_then(|st| st.cpu_powered_on.get(target).copied())
                                            .map_or(PSCI_RET_INVALID_PARAMS, |on| u64::from(!on))
                                    }
                                    PsciCall::SystemOff => {
                                        coord.signal_shutdown();
                                        break;
                                    }
                                    // The guest powers off to stop. It resets only on a
                                    // kernel panic or an explicit reboot, which this VMM
                                    // cannot perform, so do not report a clean exit.
                                    PsciCall::SystemReset => {
                                        coord.signal_shutdown();
                                        return Err(VmmError::Hypervisor(
                                            "guest requested a system reset (kernel panic or reboot); see the guest console log".into(),
                                        ));
                                    }
                                    PsciCall::CpuSuspend => PSCI_RET_SUCCESS,
                                    PsciCall::Unknown(_) => PSCI_RET_NOT_SUPPORTED,
                                };
                                // SAFETY: Write PSCI return value in X0.
                                unsafe {
                                    hv_check("set X0", hv_vcpu_set_reg(vcpu, HV_REG_X0, ret))?;
                                }
                            }
                            EC_WFX => {
                                advance_pc(vcpu)?;
                                std::thread::yield_now();
                            }
                            _ => {
                                advance_pc(vcpu)?;
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        });

        // SAFETY: Destroy HVF vCPU on its owning thread before exiting.
        unsafe {
            let _ = hv_vcpu_destroy(vcpu);
        }
        if let Ok(mut st) = coord.state.lock() {
            st.vcpu_handles[usize::from(id)] = None;
            st.exited_count += 1;
            coord.cv.notify_all();
        }
        let _ = hv_vcpu_get_vtimer_offset;
        loop_res
    }

    fn build_sandbox_devices(
        config: &VmmConfig,
    ) -> Result<(ConsoleSink, Vec<Box<dyn VirtioDevice>>)> {
        if !config.mounts.is_empty() {
            return Err(VmmError::Unsupported(
                "host folder mounts on macOS HVF are not enabled yet".into(),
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

    /// Boots or restores a macOS Apple Silicon HVF sandbox VM with restore-barrier
    /// and synchronous control callbacks.
    ///
    /// # Errors
    ///
    /// Returns an error if configuring devices, building/restoring the VM,
    /// `on_restore_ready`, or running the vCPU loop fails.
    pub fn run_hvf_controlled<FReady, FControl>(
        config: &VmmConfig,
        on_restore_ready: FReady,
        on_running: FControl,
    ) -> Result<bool>
    where
        FReady: FnOnce() -> Result<HvfRestoreDecision>,
        FControl: FnOnce(HvfVmHandle),
    {
        let (console_sink, extra_devices) = build_sandbox_devices(config)?;
        let vm = if let Some(snapshot_dir) = &config.restore {
            let mut restored = HvfMicroVm::build_restore(
                snapshot_dir,
                config.memory_mib,
                config.vcpus,
                console_sink,
                extra_devices,
            )?;
            match on_restore_ready()? {
                HvfRestoreDecision::CheckOnly => {
                    restored.complete_check_restore()?;
                    return Ok(true);
                }
                HvfRestoreDecision::Commit => {
                    restored.commit_restore()?;
                    restored
                }
            }
        } else {
            let kernel = KernelPayload::from_libkrunfw(&config.kernel)?;
            HvfMicroVm::build(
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

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::atomic::AtomicUsize;

        #[test]
        fn vcpu_affinity_is_unique_and_matches_the_psci_target() {
            for id in 0..ARM64_MAX_VCPUS {
                let mpidr = vcpu_mpidr(id);
                // The FDT `reg` and PSCI CPU_ON both use Aff0 only.
                assert_eq!(mpidr, u64::from(id));
                // SGIs address at most 16 CPUs in one Aff0 cluster.
                assert!(mpidr < 16);
            }
        }

        #[test]
        fn no_vcpu_passes_a_stage_before_all_vcpus_finished_the_previous_one() {
            const VCPUS: u8 = 4;
            let coord = HvfCoordinator::new(VCPUS, VmLifecycle::new_cold_boot(), 0);
            let (created, loaded) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let gic_restored = AtomicBool::new(false);
            std::thread::scope(|scope| {
                for id in 0..VCPUS {
                    let (coord, created, loaded, gic_restored) =
                        (&coord, &created, &loaded, &gic_restored);
                    scope.spawn(move || {
                        std::thread::sleep(Duration::from_millis(u64::from(id) * 5));
                        created.fetch_add(1, Ordering::SeqCst);
                        assert!(coord.finish_stage(SetupStage::LoadRegisters));
                        assert!(gic_restored.load(Ordering::SeqCst));
                        loaded.fetch_add(1, Ordering::SeqCst);
                        assert!(coord.finish_stage(SetupStage::Run));
                        assert_eq!(loaded.load(Ordering::SeqCst), usize::from(VCPUS));
                    });
                }
                assert!(coord.wait_stage_done(usize::from(VCPUS)));
                assert_eq!(created.load(Ordering::SeqCst), usize::from(VCPUS));
                assert_eq!(loaded.load(Ordering::SeqCst), 0);
                gic_restored.store(true, Ordering::SeqCst);
                coord.enter_stage(SetupStage::LoadRegisters);
                assert!(coord.wait_stage_done(usize::from(VCPUS)));
                coord.enter_stage(SetupStage::Run);
            });
        }

        #[test]
        fn a_failed_vcpu_releases_the_builder_and_its_peers() {
            let coord = HvfCoordinator::new(2, VmLifecycle::new_cold_boot(), 0);
            std::thread::scope(|scope| {
                let peer = scope.spawn(|| coord.finish_stage(SetupStage::LoadRegisters));
                scope.spawn(|| drop(ShutdownOnExit(&coord)));
                assert!(!coord.wait_stage_done(2));
                assert!(!peer.join().unwrap());
            });
        }

        #[test]
        fn snapshots_without_pointer_authentication_keys_are_refused() {
            let mut saved: Vec<(u16, u64)> = SAVED_SYS_REGS.iter().map(|&reg| (reg, 0)).collect();
            assert_eq!(missing_sys_reg(&saved), None);
            saved.retain(|&(reg, _)| reg != 0xc108);
            assert_eq!(missing_sys_reg(&saved), Some(0xc108));
        }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use runtime::{HvfMicroVm, HvfRestoreDecision, HvfVmHandle, run_hvf_controlled};
