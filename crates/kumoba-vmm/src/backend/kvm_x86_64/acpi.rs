//! Hardware-reduced ACPI table builder (`RSDP`, `XSDT`, `FADT`, `MADT`, `DSDT`)
//! and VM Generation ID (`VMGENCTR` + `ACPI0013` GED on GSI 23) for `x86_64`.

use crate::{
    Result, VmmError,
    layout::{MmioSlot, X86_HIMEM_START, X86_RSDP_ADDR, X86_VMGENID_ADDR, X86_VMGENID_GSI},
};
use acpi_tables::{
    Aml,
    aml::{
        Device, Interrupt, Memory32Fixed, Method, Name, Notify, Package, Path, ResourceTemplate,
        Scope, ZERO,
    },
    fadt::{FADTBuilder, Flags as FadtFlags, PmProfile},
    gas::{AccessSize, AddressSpace, GAS},
    madt::{EnabledStatus, IoApic, LocalInterruptController, MADT, ProcessorLocalApic},
    rsdp::Rsdp,
    sdt::Sdt,
    xsdt::XSDT,
};
use std::{fs::File, io::Read};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

const OEM_ID: [u8; 6] = *b"KUMOBA";
const OEM_TABLE_ID: [u8; 8] = *b"KUMOBAVM";
const OEM_REVISION: u32 = 1;

const LAPIC_ADDR: u32 = 0xfee0_0000;
const IOAPIC_ADDR: u32 = 0xfec0_0000;

/// I/O port used by hardware-reduced ACPI `SLEEP_CONTROL_REG` (`S5` poweroff).
pub const ACPI_SLEEP_CTRL_PORT: u16 = 0x0600;
/// I/O port used by hardware-reduced ACPI `SLEEP_STATUS_REG` (`WAK_STS`).
pub const ACPI_SLEEP_STATUS_PORT: u16 = 0x0601;
/// I/O port used by ACPI `RESET_REG`.
pub const ACPI_RESET_PORT: u16 = 0x0604;
/// Value written to `ACPI_RESET_PORT` by Linux to request system reset.
pub const ACPI_RESET_VALUE: u8 = 0x01;

fn align_up(addr: u64, align: u64) -> u64 {
    let rem = addr % align;
    if rem == 0 { addr } else { addr + (align - rem) }
}

fn build_dsdt(mmio_slots: &[MmioSlot]) -> Result<Sdt> {
    let mut aml_body: Vec<u8> = Vec::new();

    for slot in mmio_slots {
        let name = format!("VRT{}", slot.index);
        let addr_u32 = u32::try_from(slot.addr).map_err(|_| {
            VmmError::InvalidConfig("MMIO slot address exceeds 32-bit window".into())
        })?;
        let size_u32 = u32::try_from(slot.size)
            .map_err(|_| VmmError::InvalidConfig("MMIO slot size exceeds u32".into()))?;

        let hid = Name::new(Path::new("_HID"), &"LNRO0005");
        let uid = Name::new(Path::new("_UID"), &slot.index);
        let mem = Memory32Fixed::new(true, addr_u32, size_u32);
        let irq = Interrupt::new(true, true, false, false, slot.gsi);
        let crs = Name::new(Path::new("_CRS"), &ResourceTemplate::new(vec![&mem, &irq]));
        Device::new(Path::new(&name), vec![&hid, &uid, &crs]).to_aml_bytes(&mut aml_body);
    }

    // VM Generation ID device (`VMGENCTR`) at `X86_VMGENID_ADDR`.
    let vmgen_lo = u32::try_from(X86_VMGENID_ADDR)
        .map_err(|_| VmmError::InvalidConfig("VMGenID address exceeds u32".into()))?;
    let vgen_hardware_id = Name::new(Path::new("_HID"), &"VMGENCTR");
    let vgen_compat_id = Name::new(Path::new("_CID"), &"VM_Gen_Counter");
    let vgen_addr_pkg = Package::new(vec![&vmgen_lo, &ZERO]);
    let vgen_addr = Name::new(Path::new("ADDR"), &vgen_addr_pkg);
    Device::new(
        Path::new("VGEN"),
        vec![&vgen_hardware_id, &vgen_compat_id, &vgen_addr],
    )
    .to_aml_bytes(&mut aml_body);

    // Hardware-reduced ACPI Generic Event Device (`ACPI0013`) on GSI 23.
    let ged_hid = Name::new(Path::new("_HID"), &"ACPI0013");
    let ged_irq = Interrupt::new(true, true, false, false, X86_VMGENID_GSI);
    let ged_crs = Name::new(Path::new("_CRS"), &ResourceTemplate::new(vec![&ged_irq]));
    let vgen_target = Path::new("\\_SB_.VGEN");
    let notify = Notify::new(&vgen_target, &0x80u8);
    let evt = Method::new(Path::new("_EVT"), 1, false, vec![&notify]);
    Device::new(Path::new("GED0"), vec![&ged_hid, &ged_crs, &evt]).to_aml_bytes(&mut aml_body);

    let scope_bytes = Scope::raw(Path::new("\\_SB_"), aml_body);
    let s5_pkg = Package::new(vec![&0u8, &0u8]);
    let s5 = Name::new(Path::new("\\_S5_"), &s5_pkg);

    let mut dsdt = Sdt::new(*b"DSDT", 36, 2, OEM_ID, OEM_TABLE_ID, OEM_REVISION);
    dsdt.append_slice(&scope_bytes);
    let mut s5_bytes = Vec::new();
    s5.to_aml_bytes(&mut s5_bytes);
    dsdt.append_slice(&s5_bytes);
    dsdt.update_checksum();
    Ok(dsdt)
}

/// Writes hardware-reduced ACPI tables (`RSDP`, `XSDT`, `FADT`, `MADT`, `DSDT`)
/// into guest RAM starting at [`X86_RSDP_ADDR`] (`0x000e_0000`).
///
/// # Errors
/// Returns [`VmmError::InvalidConfig`] if an MMIO slot exceeds 32-bit bounds or
/// the generated tables overflow the reserved BIOS area, or
/// [`VmmError::Hypervisor`] if writing to guest RAM fails.
pub fn write_acpi_tables(mem: &GuestMemoryMmap, vcpus: u8, mmio_slots: &[MmioSlot]) -> Result<()> {
    let dsdt = build_dsdt(mmio_slots)?;

    let mut madt = MADT::new(
        OEM_ID,
        OEM_TABLE_ID,
        OEM_REVISION,
        LocalInterruptController::Address(LAPIC_ADDR),
    );
    for cpu in 0..vcpus {
        madt.add_structure(ProcessorLocalApic::new(cpu, cpu, EnabledStatus::Enabled));
    }
    madt.add_structure(IoApic::new(0, IOAPIC_ADDR, 0));

    let mut madt_bytes = Vec::new();
    madt.to_aml_bytes(&mut madt_bytes);

    let mut cursor = X86_RSDP_ADDR;
    let rsdp_addr = cursor;
    cursor = align_up(cursor + u64::try_from(Rsdp::len()).unwrap_or(36), 16);

    let dsdt_addr = cursor;
    let dsdt_slice = dsdt.as_slice();
    cursor = align_up(cursor + u64::try_from(dsdt_slice.len()).unwrap_or(0), 16);

    let fadt_addr = cursor;
    let sleep_reg = GAS::new(
        AddressSpace::SystemIo,
        8,
        0,
        AccessSize::ByteAccess,
        u64::from(ACPI_SLEEP_CTRL_PORT),
    );
    let sleep_status_reg = GAS::new(
        AddressSpace::SystemIo,
        8,
        0,
        AccessSize::ByteAccess,
        u64::from(ACPI_SLEEP_STATUS_PORT),
    );
    let reset_reg = GAS::new(
        AddressSpace::SystemIo,
        8,
        0,
        AccessSize::ByteAccess,
        u64::from(ACPI_RESET_PORT),
    );
    let mut fadt_builder = FADTBuilder::new(OEM_ID, OEM_TABLE_ID, OEM_REVISION)
        .dsdt_64(dsdt_addr)
        .preferred_pm_profile(PmProfile::Unspecified)
        .flag(FadtFlags::HwReducedAcpi)
        .flag(FadtFlags::Headless)
        .flag(FadtFlags::PwrButton)
        .flag(FadtFlags::ResetRegSup);
    fadt_builder.sleep_control_reg = sleep_reg;
    fadt_builder.sleep_status_reg = sleep_status_reg;
    fadt_builder.reset_reg = reset_reg;
    fadt_builder.reset_value = ACPI_RESET_VALUE;
    let fadt = fadt_builder.finalize();
    let mut fadt_bytes = Vec::new();
    fadt.to_aml_bytes(&mut fadt_bytes);
    cursor = align_up(cursor + u64::try_from(fadt_bytes.len()).unwrap_or(0), 16);

    let madt_addr = cursor;
    cursor = align_up(cursor + u64::try_from(madt_bytes.len()).unwrap_or(0), 16);

    let xsdt_addr = cursor;
    let mut xsdt = XSDT::new(OEM_ID, OEM_TABLE_ID, OEM_REVISION);
    xsdt.add_entry(fadt_addr);
    xsdt.add_entry(madt_addr);
    let mut xsdt_bytes = Vec::new();
    xsdt.to_aml_bytes(&mut xsdt_bytes);
    let end_addr = cursor + u64::try_from(xsdt_bytes.len()).unwrap_or(0);

    if end_addr > X86_HIMEM_START {
        return Err(VmmError::InvalidConfig(format!(
            "ACPI tables overflow reserved BIOS area ({end_addr:#x} > {X86_HIMEM_START:#x})"
        )));
    }

    let rsdp = Rsdp::new(OEM_ID, xsdt_addr);
    let mut rsdp_bytes = Vec::new();
    rsdp.to_aml_bytes(&mut rsdp_bytes);

    let write = |addr: u64, bytes: &[u8]| -> Result<()> {
        mem.write_slice(bytes, GuestAddress(addr))
            .map_err(|e| VmmError::Hypervisor(format!("write ACPI table at {addr:#x}: {e}")))
    };
    write(rsdp_addr, &rsdp_bytes)?;
    write(dsdt_addr, dsdt_slice)?;
    write(fadt_addr, &fadt_bytes)?;
    write(madt_addr, &madt_bytes)?;
    write(xsdt_addr, &xsdt_bytes)?;
    Ok(())
}

/// Writes a fresh 16-byte cryptographically random VM Generation ID from
/// `/dev/urandom` to [`X86_VMGENID_ADDR`] (`0x000d_f000`).
///
/// When `notify_restore` is true (on snapshot restore or live fork), pulses
/// [`X86_VMGENID_GSI`] (GSI 23) so the guest ACPI GED triggers `Notify(VGEN, 0x80)`.
///
/// # Errors
/// Returns [`VmmError::Io`] if reading `/dev/urandom` fails,
/// [`VmmError::Hypervisor`] if writing to guest RAM fails, or propagates any
/// error from `pulse_irq`.
pub fn publish_vmgenid(
    mem: &GuestMemoryMmap,
    notify_restore: bool,
    mut pulse_irq: impl FnMut(u32) -> Result<()>,
) -> Result<[u8; 16]> {
    let mut id = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut id)?;
    mem.write_slice(&id, GuestAddress(X86_VMGENID_ADDR))
        .map_err(|e| {
            VmmError::Hypervisor(format!("write VMGenID at {X86_VMGENID_ADDR:#x}: {e}"))
        })?;
    if notify_restore {
        pulse_irq(X86_VMGENID_GSI)?;
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::X86MmioAllocator;

    #[test]
    fn builds_valid_acpi_tables_with_rsdp_checksum_and_vmgenid() {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 2 * 1024 * 1024)]).unwrap();
        let mut alloc = X86MmioAllocator::new();
        let slots = vec![alloc.alloc().unwrap(), alloc.alloc().unwrap()];

        write_acpi_tables(&mem, 2, &slots).expect("write ACPI tables");

        // Verify RSDP signature and checksums at 0xe0000.
        let mut rsdp = [0u8; 36];
        mem.read_slice(&mut rsdp, GuestAddress(X86_RSDP_ADDR))
            .unwrap();
        assert_eq!(&rsdp[0..8], b"RSD PTR ");
        assert_eq!(rsdp[..20].iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);
        assert_eq!(rsdp.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);

        // Cold boot writes a non-zero VMGenID without firing GSI 23.
        let id1 = publish_vmgenid(&mem, false, |_| panic!("cold boot must not pulse GED")).unwrap();
        assert_ne!(id1, [0u8; 16]);

        // Restore rotates the ID and pulses GSI 23.
        let mut pulsed = Vec::new();
        let id2 = publish_vmgenid(&mem, true, |gsi| {
            pulsed.push(gsi);
            Ok(())
        })
        .unwrap();
        assert_ne!(id1, id2);
        assert_eq!(pulsed, vec![X86_VMGENID_GSI]);
    }
}
