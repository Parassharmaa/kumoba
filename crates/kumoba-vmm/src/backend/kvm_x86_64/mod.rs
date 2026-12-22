//! Linux `x86_64` KVM backend, MMIO bus, minimal COM1/i8042/ACPI I/O port
//! handling, and multi-vCPU execution loop.

pub mod acpi;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod boot;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod runtime {
    use super::acpi::{
        ACPI_RESET_PORT, ACPI_RESET_VALUE, ACPI_SLEEP_CTRL_PORT, ACPI_SLEEP_STATUS_PORT,
        publish_vmgenid, write_acpi_tables,
    };
    use super::boot::{configure_vcpu, write_boot_structures};
    use crate::{
        GuestArch, Result, VmmError,
        backend::{GuestMemoryRegion, Hypervisor, IrqController, VcpuBackend, VcpuExit, VmBackend},
        cmdline::build_linux_cmdline,
        kernel::KernelPayload,
        layout::{MmioSlot, X86_CMDLINE_ADDR, X86MmioAllocator, X86RamLayout, plan_x86_64_ram},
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
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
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
        pub fn slots(&self) -> Vec<MmioSlot> {
            self.devices.iter().map(|(slot, _)| *slot).collect()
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
        pub fn fd(&self) -> &Arc<VmFd> {
            &self.vm
        }

        /// Accesses the underlying `kvm_ioctls::Kvm`.
        pub fn kvm(&self) -> &Arc<Kvm> {
            &self.kvm
        }

        /// Returns a cloned `Arc<dyn IrqController>` for virtio devices.
        pub fn irq_arc(&self) -> Arc<dyn IrqController> {
            Arc::clone(&self.irq) as Arc<dyn IrqController>
        }

        /// Returns configured vCPU count.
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
                    Ok(KvmExit::Hlt | KvmExit::Shutdown) => return Ok(VcpuExit::Shutdown),
                    Ok(KvmExit::SystemEvent(_, _)) => return Ok(VcpuExit::Shutdown),
                    Ok(_) => continue,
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

    /// Assembled Linux `x86_64` KVM microVM ready to execute its vCPU loop.
    pub struct X86MicroVm {
        vm: Arc<KvmX86Vm>,
        mem: Arc<GuestMemoryMmap>,
        ram_layout: X86RamLayout,
        bus: Arc<MmioBus>,
        serial: Arc<Mutex<SerialCom1>>,
        vcpus: Vec<KvmX86Vcpu>,
        shutdown: Arc<AtomicBool>,
    }

    impl X86MicroVm {
        /// Builds a cold-boot `x86_64` KVM microVM with `virtio-console`,
        /// `virtio-rng`, `virtio-balloon`, plus any additional `extra_devices`.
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
            let mem = Arc::new(
                GuestMemoryMmap::from_ranges(&ranges)
                    .map_err(|e| VmmError::Hypervisor(format!("allocate guest RAM: {e}")))?,
            );

            let hypervisor = KvmHypervisor::open()?;
            let vm = Arc::new(hypervisor.create_vm(vcpu_count)?);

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

            // Copy uncompressed kernel into guest RAM.
            mem.write_slice(kernel.bytes(), GuestAddress(kernel.load_addr()))
                .map_err(|e| VmmError::Hypervisor(format!("copy kernel to RAM: {e}")))?;

            // Write Linux zero page, GDT, 64-bit page tables, and cmdline.
            write_boot_structures(&mem, ram_layout, &cmdline)?;

            // Attach base MMIO devices + any caller-supplied devices (blk, vsock, fs).
            let mut allocator = X86MmioAllocator::new();
            let mut bus = MmioBus::new();
            let mut devices: Vec<Box<dyn VirtioDevice>> = vec![
                Box::new(VirtioConsole::with_shared_sink(Arc::clone(&console_sink))),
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
                    Arc::clone(&mem),
                    ram_layout,
                    vm.irq_arc(),
                    slot.gsi,
                )));
                bus.register(slot, transport);
            }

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

            Ok(Self {
                vm,
                mem,
                ram_layout,
                bus: Arc::new(bus),
                serial: Arc::new(Mutex::new(SerialCom1::new(console_sink))),
                vcpus,
                shutdown: Arc::new(AtomicBool::new(false)),
            })
        }

        /// Returns a reference to guest memory.
        pub fn memory(&self) -> &Arc<GuestMemoryMmap> {
            &self.mem
        }

        /// Returns the planned RAM layout.
        pub fn ram_layout(&self) -> X86RamLayout {
            self.ram_layout
        }

        /// Runs all vCPUs until the guest shuts down or resets.
        pub fn run(mut self) -> Result<()> {
            install_vcpu_kick_handler();
            let _vm_keepalive = Arc::clone(&self.vm);
            let _mem_keepalive = Arc::clone(&self.mem);
            let tids: Arc<Mutex<Vec<libc::pthread_t>>> = Arc::new(Mutex::new(Vec::new()));
            let mut handles = Vec::with_capacity(self.vcpus.len());
            for vcpu in self.vcpus.drain(..) {
                let bus = Arc::clone(&self.bus);
                let serial = Arc::clone(&self.serial);
                let shutdown = Arc::clone(&self.shutdown);
                let tids_ref = Arc::clone(&tids);
                let handle = std::thread::Builder::new()
                    .name(format!("kumoba-vcpu-{}", vcpu.id()))
                    .spawn(move || {
                        // SAFETY: `pthread_self()` is always safe to call on the current thread.
                        let self_tid = unsafe { libc::pthread_self() };
                        if let Ok(mut list) = tids_ref.lock() {
                            list.push(self_tid);
                        }
                        run_vcpu_loop(vcpu, bus, serial, shutdown, tids_ref)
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

    fn kick_all_vcpus(tids: &Mutex<Vec<libc::pthread_t>>) {
        // SAFETY: `pthread_self()` is always safe.
        let me = unsafe { libc::pthread_self() };
        if let Ok(list) = tids.lock() {
            for &tid in list.iter() {
                if tid != me {
                    // SAFETY: `tid` belongs to a live vCPU thread in this process.
                    unsafe {
                        let _ = libc::pthread_kill(tid, libc::SIGUSR1);
                    }
                }
            }
        }
    }

    fn run_vcpu_loop(
        mut vcpu: KvmX86Vcpu,
        bus: Arc<MmioBus>,
        serial: Arc<Mutex<SerialCom1>>,
        shutdown: Arc<AtomicBool>,
        tids: Arc<Mutex<Vec<libc::pthread_t>>>,
    ) -> Result<()> {
        while !shutdown.load(Ordering::Acquire) {
            match vcpu.fd.run() {
                Ok(KvmExit::MmioRead(addr, data)) => {
                    bus.read(addr, data);
                }
                Ok(KvmExit::MmioWrite(addr, data)) => {
                    bus.write(addr, data);
                }
                Ok(KvmExit::IoIn(port, data)) => {
                    if (COM1_BASE..=COM1_END).contains(&port) && data.len() == 1 {
                        data[0] = serial.lock().map(|s| s.read(port - COM1_BASE)).unwrap_or(0);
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
                        shutdown.store(true, Ordering::Release);
                        kick_all_vcpus(&tids);
                        break;
                    }
                }
                Ok(KvmExit::Shutdown | KvmExit::SystemEvent(_, _)) => {
                    shutdown.store(true, Ordering::Release);
                    kick_all_vcpus(&tids);
                    break;
                }
                Ok(_) => {}
                Err(e) if e.errno() == libc::EINTR || e.errno() == libc::EAGAIN => continue,
                Err(e) => {
                    shutdown.store(true, Ordering::Release);
                    kick_all_vcpus(&tids);
                    return Err(VmmError::Hypervisor(format!("KVM_RUN: {e}")));
                }
            }
        }
        Ok(())
    }

    /// Boots and runs a single Linux `x86_64` sandbox VM from [`crate::VmmConfig`]
    /// until the guest shuts down.
    pub fn run_x86_64(config: &crate::VmmConfig) -> Result<()> {
        if config.restore.is_some() {
            return Err(VmmError::Unsupported(
                "snapshot restore in kumoba-vmm lands in Phase 2a (#356)".into(),
            ));
        }
        if !config.mounts.is_empty() {
            return Err(VmmError::Unsupported(
                "host folder mounts in kumoba-vmm land in Phase 2b (#357)".into(),
            ));
        }
        let kernel = KernelPayload::from_libkrunfw(&config.kernel)?;
        let console_file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&config.console)?;
        let console_sink: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(console_file)));

        let blk = crate::virtio::blk::VirtioBlk::open(&config.disk, &config.disk_format)?;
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
        let extra_devices: Vec<Box<dyn VirtioDevice>> = vec![Box::new(blk), Box::new(vsock)];

        let vm = X86MicroVm::build(
            config.memory_mib,
            config.vcpus,
            &kernel,
            config.egress_socket.is_some(),
            b"",
            console_sink,
            extra_devices,
        )?;
        vm.run()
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
            if !std::path::Path::new("/dev/kvm").exists() {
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
    KvmHypervisor, KvmIrqController, KvmX86Vcpu, KvmX86Vm, MmioBus, X86MicroVm, run_x86_64,
};
