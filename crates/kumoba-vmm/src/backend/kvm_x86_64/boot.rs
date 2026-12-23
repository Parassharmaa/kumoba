//! Linux `x86_64` 64-bit boot protocol setup (E820 map, zero-page `boot_params`,
//! GDT, 64-bit identity page tables, KVM sregs/regs, CPUID, and base MSRs).

use crate::{
    Result, VmmError,
    layout::{
        X86_CMDLINE_ADDR, X86_EBDA_START, X86_GDT_ADDR, X86_HIMEM_START, X86_PDE_ADDR,
        X86_PDPTE_ADDR, X86_PML4_ADDR, X86_RSDP_ADDR, X86_ZERO_PAGE_ADDR, X86RamLayout,
    },
};
use kvm_bindings::{
    KVM_MAX_CPUID_ENTRIES, Msrs, kvm_fpu, kvm_msr_entry, kvm_regs, kvm_segment, kvm_sregs,
};
use kvm_ioctls::{Kvm, VcpuFd};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

// E820 memory types from Linux `arch/x86/include/uapi/asm/e820.h`.
const E820_RAM: u32 = 1;
const E820_RESERVED: u32 = 2;

// Offsets inside Linux `struct boot_params` (zero page, 4096 bytes).
const BP_ACPI_RSDP_ADDR: usize = 0x070;
const BP_E820_ENTRIES: usize = 0x1e8;
const BP_BOOT_FLAG: usize = 0x1fe;
const BP_HEADER_MAGIC: usize = 0x202;
const BP_VERSION: usize = 0x206;
const BP_TYPE_OF_LOADER: usize = 0x210;
const BP_LOADFLAGS: usize = 0x211;
const BP_CMD_LINE_PTR: usize = 0x228;
const BP_KERNEL_ALIGNMENT: usize = 0x230;
const BP_CMDLINE_SIZE: usize = 0x238;
const BP_E820_TABLE: usize = 0x2d0;

const HDR_MAGIC: u32 = 0x5372_6448; // "HdrS"
const BOOT_PROTOCOL_VERSION: u16 = 0x020f; // Linux boot protocol 2.15 (acpi_rsdp_addr)
const BOOT_FLAG: u16 = 0xaa55;
const LOADED_HIGH: u8 = 1 << 0;
const KEEP_SEGMENTS: u8 = 1 << 6;
const KERNEL_MIN_ALIGNMENT_BYTES: u32 = 0x0100_0000;
const BOOT_IDT_ADDR: u64 = 0x0000_0520;
const BOOT_STACK_POINTER: u64 = 0x0000_8ff0;

// x86_64 control register & EFER bits.
const CR0_PE: u64 = 1 << 0;
const CR0_ET: u64 = 1 << 4;
const CR0_NE: u64 = 1 << 5;
const CR0_PG: u64 = 1 << 31;
const CR4_PAE: u64 = 1 << 5;
const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;

// Page table entry flags (Present | Writable | Page Size 2 MiB).
const PTE_PRESENT: u64 = 1 << 0;
const PTE_WRITABLE: u64 = 1 << 1;
const PTE_PS_2M: u64 = 1 << 7;

// Standard x86 MSRs.
const MSR_IA32_SYSENTER_CS: u32 = 0x174;
const MSR_IA32_SYSENTER_ESP: u32 = 0x175;
const MSR_IA32_SYSENTER_EIP: u32 = 0x176;
const MSR_IA32_MISC_ENABLE: u32 = 0x1a0;
const MSR_IA32_PAT: u32 = 0x277;
const MSR_STAR: u32 = 0xc000_0081;
const MSR_LSTAR: u32 = 0xc000_0082;
const MSR_CSTAR: u32 = 0xc000_0083;
const MSR_SYSCALL_MASK: u32 = 0xc000_0084;
const MSR_KERNEL_GS_BASE: u32 = 0xc000_0102;
const MSR_IA32_MISC_ENABLE_FAST_STRING: u64 = 1;
const DEFAULT_IA32_PAT: u64 = 0x0007_0406_0007_0406;

fn write_e820_entry(zero_page: &mut [u8; 4096], index: usize, addr: u64, size: u64, kind: u32) {
    let base = BP_E820_TABLE + index * 20;
    zero_page[base..base + 8].copy_from_slice(&addr.to_le_bytes());
    zero_page[base + 8..base + 16].copy_from_slice(&size.to_le_bytes());
    zero_page[base + 16..base + 20].copy_from_slice(&kind.to_le_bytes());
}

/// Writes Linux `boot_params` ("zero page"), GDT, 64-bit identity page tables
/// (0..4 GiB via 2 MiB pages), and kernel command line into guest memory.
///
/// # Errors
/// Returns [`VmmError::InvalidConfig`] if command-line parameters overflow
/// 32-bit boot protocol fields, or [`VmmError::Hypervisor`] if writing into
/// guest memory fails.
pub fn write_boot_structures(
    mem: &GuestMemoryMmap,
    ram: X86RamLayout,
    cmdline: &[u8],
) -> Result<()> {
    // 1. Write command line at X86_CMDLINE_ADDR.
    mem.write_slice(cmdline, GuestAddress(X86_CMDLINE_ADDR))
        .map_err(|e| VmmError::Hypervisor(format!("write cmdline: {e}")))?;

    // 2. Build Linux x86_64 zero page at X86_ZERO_PAGE_ADDR.
    let mut zp = [0u8; 4096];
    zp[BP_ACPI_RSDP_ADDR..BP_ACPI_RSDP_ADDR + 8].copy_from_slice(&X86_RSDP_ADDR.to_le_bytes());
    zp[BP_BOOT_FLAG..BP_BOOT_FLAG + 2].copy_from_slice(&BOOT_FLAG.to_le_bytes());
    zp[BP_HEADER_MAGIC..BP_HEADER_MAGIC + 4].copy_from_slice(&HDR_MAGIC.to_le_bytes());
    zp[BP_VERSION..BP_VERSION + 2].copy_from_slice(&BOOT_PROTOCOL_VERSION.to_le_bytes());
    zp[BP_TYPE_OF_LOADER] = 0xff;
    zp[BP_LOADFLAGS] = LOADED_HIGH | KEEP_SEGMENTS;
    let cmd_ptr = u32::try_from(X86_CMDLINE_ADDR)
        .map_err(|_| VmmError::InvalidConfig("cmdline GPA exceeds u32".into()))?;
    let cmd_len = u32::try_from(cmdline.len())
        .map_err(|_| VmmError::InvalidConfig("cmdline length exceeds u32".into()))?;
    zp[BP_CMD_LINE_PTR..BP_CMD_LINE_PTR + 4].copy_from_slice(&cmd_ptr.to_le_bytes());
    zp[BP_KERNEL_ALIGNMENT..BP_KERNEL_ALIGNMENT + 4]
        .copy_from_slice(&KERNEL_MIN_ALIGNMENT_BYTES.to_le_bytes());
    zp[BP_CMDLINE_SIZE..BP_CMDLINE_SIZE + 4].copy_from_slice(&cmd_len.to_le_bytes());

    let mut count: usize = 0;
    // [0 .. X86_EBDA_START): usable low memory
    write_e820_entry(&mut zp, count, 0, X86_EBDA_START, E820_RAM);
    count += 1;
    // [X86_EBDA_START .. X86_HIMEM_START): reserved (includes VMGenID at 0xdf000 & ACPI at 0xe0000)
    write_e820_entry(
        &mut zp,
        count,
        X86_EBDA_START,
        X86_HIMEM_START - X86_EBDA_START,
        E820_RESERVED,
    );
    count += 1;
    // [X86_HIMEM_START .. low_end): usable main RAM
    write_e820_entry(
        &mut zp,
        count,
        X86_HIMEM_START,
        ram.low.size - X86_HIMEM_START,
        E820_RAM,
    );
    count += 1;
    if let Some(high) = ram.high {
        write_e820_entry(&mut zp, count, high.base, high.size, E820_RAM);
        count += 1;
    }
    zp[BP_E820_ENTRIES] = u8::try_from(count).unwrap_or(0);

    mem.write_slice(&zp, GuestAddress(X86_ZERO_PAGE_ADDR))
        .map_err(|e| VmmError::Hypervisor(format!("write zero page: {e}")))?;

    // 3. Write minimal 64-bit GDT at X86_GDT_ADDR and null IDT at BOOT_IDT_ADDR.
    let gdt: [u64; 4] = [
        0x0000_0000_0000_0000, // 0x00: null
        0x00af_9b00_0000_ffff, // 0x08: 64-bit code
        0x00cf_9300_0000_ffff, // 0x10: 64-bit data
        0x008f_8b00_0000_ffff, // 0x18: 64-bit busy TSS
    ];
    let mut gdt_bytes = [0u8; 32];
    for (i, entry) in gdt.iter().enumerate() {
        gdt_bytes[i * 8..(i + 1) * 8].copy_from_slice(&entry.to_le_bytes());
    }
    mem.write_slice(&gdt_bytes, GuestAddress(X86_GDT_ADDR))
        .map_err(|e| VmmError::Hypervisor(format!("write GDT: {e}")))?;
    mem.write_slice(&0u64.to_le_bytes(), GuestAddress(BOOT_IDT_ADDR))
        .map_err(|e| VmmError::Hypervisor(format!("write IDT: {e}")))?;

    // 4. Write 64-bit identity page tables covering 0..4 GiB (four 1 GiB PDPTEs -> four 2 MiB PDs).
    let mut pml4 = [0u8; 4096];
    let pml4e = X86_PDPTE_ADDR | PTE_PRESENT | PTE_WRITABLE;
    pml4[0..8].copy_from_slice(&pml4e.to_le_bytes());
    mem.write_slice(&pml4, GuestAddress(X86_PML4_ADDR))
        .map_err(|e| VmmError::Hypervisor(format!("write PML4: {e}")))?;

    let mut pdpt = [0u8; 4096];
    for gb in 0..4u64 {
        let pd_addr = X86_PDE_ADDR + gb * 4096;
        let pdpte = pd_addr | PTE_PRESENT | PTE_WRITABLE;
        let off = usize::try_from(gb * 8).unwrap_or(0);
        pdpt[off..off + 8].copy_from_slice(&pdpte.to_le_bytes());

        let mut pd = [0u8; 4096];
        for idx in 0..512u64 {
            let phys = (gb << 30) + (idx << 21);
            let pde = phys | PTE_PRESENT | PTE_WRITABLE | PTE_PS_2M;
            let p_off = usize::try_from(idx * 8).unwrap_or(0);
            pd[p_off..p_off + 8].copy_from_slice(&pde.to_le_bytes());
        }
        mem.write_slice(&pd, GuestAddress(pd_addr))
            .map_err(|e| VmmError::Hypervisor(format!("write PD {gb}: {e}")))?;
    }
    mem.write_slice(&pdpt, GuestAddress(X86_PDPTE_ADDR))
        .map_err(|e| VmmError::Hypervisor(format!("write PDPT: {e}")))?;

    Ok(())
}

/// Configures CPUID, base MSRs, FPU, and (for BSP `vcpu_id == 0`) 64-bit
/// long-mode segment registers and entry point for an `x86_64` KVM vCPU.
///
/// # Errors
/// Returns [`VmmError::Hypervisor`] if any KVM ioctl for CPUID, MSR, FPU, or
/// register configuration fails.
pub fn configure_vcpu(
    kvm: &Kvm,
    vcpu: &VcpuFd,
    vcpu_id: u8,
    vcpu_count: u8,
    entry_addr: u64,
) -> Result<()> {
    configure_cpuid(kvm, vcpu, vcpu_id, vcpu_count)?;
    configure_msrs(vcpu)?;
    configure_fpu(vcpu)?;
    if vcpu_id == 0 {
        configure_bsp_sregs(vcpu)?;
        configure_bsp_regs(vcpu, entry_addr)?;
    }
    Ok(())
}

fn configure_fpu(vcpu: &VcpuFd) -> Result<()> {
    let fpu = kvm_fpu {
        fcw: 0x37f,
        mxcsr: 0x1f80,
        ..Default::default()
    };
    vcpu.set_fpu(&fpu)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_FPU: {e}")))?;
    Ok(())
}

/// Configures host-supported CPUID leaves (including hypervisor bit, TSC-deadline,
/// and per-vCPU APIC/x2APIC topology) for an `x86_64` KVM vCPU.
///
/// # Errors
/// Returns [`VmmError::Hypervisor`] if querying host CPUID or calling
/// `KVM_SET_CPUID2` fails.
pub fn configure_cpuid(kvm: &Kvm, vcpu: &VcpuFd, vcpu_id: u8, vcpu_count: u8) -> Result<()> {
    let mut cpuid = kvm
        .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_SUPPORTED_CPUID: {e}")))?;
    for entry in cpuid.as_mut_slice() {
        match entry.function {
            0x1 => {
                // Advertise hypervisor present (ECX bit 31), TSC-deadline (ECX bit 24),
                // and set initial APIC ID + logical CPU count in EBX.
                entry.ecx |= (1 << 31) | (1 << 24);
                entry.ebx = (entry.ebx & 0x0000_ffff)
                    | (u32::from(vcpu_count) << 16)
                    | (u32::from(vcpu_id) << 24);
            }
            0xb | 0x1f => {
                // Extended topology leaf: x2APIC ID in EDX.
                entry.edx = u32::from(vcpu_id);
            }
            0x8000_0007 => {
                // Advertise invariant TSC (EDX bit 8) so Linux trusts kvm-clock / TSC.
                entry.edx |= 1 << 8;
            }
            _ => {}
        }
    }
    vcpu.set_cpuid2(&cpuid)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_CPUID2: {e}")))?;
    Ok(())
}

fn configure_msrs(vcpu: &VcpuFd) -> Result<()> {
    let entries = [
        kvm_msr_entry {
            index: MSR_IA32_SYSENTER_CS,
            data: 0,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_IA32_SYSENTER_ESP,
            data: 0,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_IA32_SYSENTER_EIP,
            data: 0,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_STAR,
            data: 0,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_CSTAR,
            data: 0,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_KERNEL_GS_BASE,
            data: 0,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_SYSCALL_MASK,
            data: 0,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_LSTAR,
            data: 0,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_IA32_MISC_ENABLE,
            data: MSR_IA32_MISC_ENABLE_FAST_STRING,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_IA32_PAT,
            data: DEFAULT_IA32_PAT,
            ..Default::default()
        },
    ];
    let msrs = Msrs::from_entries(&entries)
        .map_err(|e| VmmError::Hypervisor(format!("build KVM MSRs: {e:?}")))?;
    vcpu.set_msrs(&msrs)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_MSRS: {e}")))?;
    Ok(())
}

fn configure_bsp_sregs(vcpu: &VcpuFd) -> Result<()> {
    let mut sregs: kvm_sregs = vcpu
        .get_sregs()
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_SREGS: {e}")))?;

    let code_seg = kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector: 0x08,
        type_: 11, // Execute/Read, accessed
        present: 1,
        dpl: 0,
        db: 0,
        s: 1,
        l: 1,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    };
    let data_seg = kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector: 0x10,
        type_: 3, // Read/Write, accessed
        present: 1,
        dpl: 0,
        db: 1,
        s: 1,
        l: 0,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    };
    let tss_seg = kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector: 0x18,
        type_: 11, // 64-bit busy TSS
        present: 1,
        dpl: 0,
        db: 0,
        s: 0,
        l: 0,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    };

    sregs.cs = code_seg;
    sregs.ds = data_seg;
    sregs.es = data_seg;
    sregs.fs = data_seg;
    sregs.gs = data_seg;
    sregs.ss = data_seg;
    sregs.tr = tss_seg;
    sregs.gdt.base = X86_GDT_ADDR;
    sregs.gdt.limit = 31;
    sregs.idt.base = BOOT_IDT_ADDR;
    sregs.idt.limit = 7;

    sregs.cr3 = X86_PML4_ADDR;
    sregs.cr4 = CR4_PAE;
    sregs.cr0 = CR0_PE | CR0_ET | CR0_NE | CR0_PG;
    sregs.efer = EFER_LME | EFER_LMA;

    vcpu.set_sregs(&sregs)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_SREGS: {e}")))?;
    Ok(())
}

fn configure_bsp_regs(vcpu: &VcpuFd, entry_addr: u64) -> Result<()> {
    let regs = kvm_regs {
        rip: entry_addr,
        rsp: BOOT_STACK_POINTER,
        rbp: BOOT_STACK_POINTER,
        rsi: X86_ZERO_PAGE_ADDR,
        rflags: 0x2,
        ..Default::default()
    };
    vcpu.set_regs(&regs)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_REGS: {e}")))?;
    Ok(())
}
