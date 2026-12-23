//! Self-contained Flattened Device Tree (DTB v17) builder for ARM64 Linux guests
//! (shared across Linux ARM64 KVM and macOS Apple Silicon HVF).

use crate::{
    Result, VmmError,
    layout::{
        ARM64_FDT_MAX_SIZE, ARM64_GICD_BASE, ARM64_GICD_SIZE, ARM64_GICR_BASE, ARM64_GICR_STRIDE,
        ARM64_PL011_BASE, ARM64_PL011_SPI, ARM64_PL031_BASE, ARM64_PL031_SPI, Arm64RamLayout,
        MmioSlot, PAGE_SIZE,
    },
};

const FDT_MAGIC: u32 = 0xd00d_feed;
const FDT_VERSION: u32 = 17;
const FDT_LAST_COMP_VERSION: u32 = 16;
const FDT_HEADER_SIZE: usize = 40;

const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_END: u32 = 9;

const GIC_PHANDLE: u32 = 1;
const CLK_PHANDLE: u32 = 2;

const GIC_FDT_IRQ_TYPE_SPI: u32 = 0;
const GIC_FDT_IRQ_TYPE_PPI: u32 = 1;
const IRQ_TYPE_EDGE_RISING: u32 = 1;
const IRQ_TYPE_LEVEL_HIGH: u32 = 4;
const IRQ_TYPE_LEVEL_LOW: u32 = 8;

struct FdtWriter {
    struct_block: Vec<u8>,
    strings_block: Vec<u8>,
    string_offsets: std::collections::HashMap<String, u32>,
}

impl FdtWriter {
    fn new() -> Self {
        Self {
            struct_block: Vec::with_capacity(4096),
            strings_block: Vec::with_capacity(512),
            string_offsets: std::collections::HashMap::new(),
        }
    }

    fn align4(buf: &mut Vec<u8>) {
        while !buf.len().is_multiple_of(4) {
            buf.push(0);
        }
    }

    fn push_u32(buf: &mut Vec<u8>, v: u32) {
        buf.extend_from_slice(&v.to_be_bytes());
    }

    fn intern_string(&mut self, name: &str) -> u32 {
        if let Some(&off) = self.string_offsets.get(name) {
            return off;
        }
        let off = u32::try_from(self.strings_block.len()).unwrap_or(0);
        self.strings_block.extend_from_slice(name.as_bytes());
        self.strings_block.push(0);
        self.string_offsets.insert(name.to_string(), off);
        off
    }

    fn begin_node(&mut self, name: &str) {
        Self::push_u32(&mut self.struct_block, FDT_BEGIN_NODE);
        self.struct_block.extend_from_slice(name.as_bytes());
        self.struct_block.push(0);
        Self::align4(&mut self.struct_block);
    }

    fn end_node(&mut self) {
        Self::push_u32(&mut self.struct_block, FDT_END_NODE);
    }

    fn prop_raw(&mut self, name: &str, value: &[u8]) {
        let name_off = self.intern_string(name);
        let len = u32::try_from(value.len()).unwrap_or(0);
        Self::push_u32(&mut self.struct_block, FDT_PROP);
        Self::push_u32(&mut self.struct_block, len);
        Self::push_u32(&mut self.struct_block, name_off);
        self.struct_block.extend_from_slice(value);
        Self::align4(&mut self.struct_block);
    }

    fn prop_empty(&mut self, name: &str) {
        self.prop_raw(name, &[]);
    }

    fn prop_u32(&mut self, name: &str, v: u32) {
        self.prop_raw(name, &v.to_be_bytes());
    }

    fn prop_u32_list(&mut self, name: &str, vals: &[u32]) {
        let mut raw = Vec::with_capacity(vals.len() * 4);
        for &v in vals {
            raw.extend_from_slice(&v.to_be_bytes());
        }
        self.prop_raw(name, &raw);
    }

    fn prop_u64_list(&mut self, name: &str, vals: &[u64]) {
        let mut raw = Vec::with_capacity(vals.len() * 8);
        for &v in vals {
            raw.extend_from_slice(&v.to_be_bytes());
        }
        self.prop_raw(name, &raw);
    }

    fn prop_str(&mut self, name: &str, s: &str) {
        let mut raw = s.as_bytes().to_vec();
        raw.push(0);
        self.prop_raw(name, &raw);
    }

    fn prop_str_list(&mut self, name: &str, list: &[&str]) {
        let mut raw = Vec::new();
        for s in list {
            raw.extend_from_slice(s.as_bytes());
            raw.push(0);
        }
        self.prop_raw(name, &raw);
    }

    fn finish(mut self) -> Vec<u8> {
        Self::push_u32(&mut self.struct_block, FDT_END);

        // 16-byte empty mem_rsvmap terminator (`{0u64, 0u64}`).
        let off_mem_rsvmap = FDT_HEADER_SIZE.div_ceil(8) * 8;
        let off_dt_struct = off_mem_rsvmap + 16;
        let size_dt_struct = self.struct_block.len();
        let off_dt_strings = off_dt_struct + size_dt_struct;
        let size_dt_strings = self.strings_block.len();
        let total_size = off_dt_strings + size_dt_strings;

        let mut out = Vec::with_capacity(total_size);
        Self::push_u32(&mut out, FDT_MAGIC);
        Self::push_u32(&mut out, u32::try_from(total_size).unwrap_or(0));
        Self::push_u32(&mut out, u32::try_from(off_dt_struct).unwrap_or(0));
        Self::push_u32(&mut out, u32::try_from(off_dt_strings).unwrap_or(0));
        Self::push_u32(&mut out, u32::try_from(off_mem_rsvmap).unwrap_or(0));
        Self::push_u32(&mut out, FDT_VERSION);
        Self::push_u32(&mut out, FDT_LAST_COMP_VERSION);
        Self::push_u32(&mut out, 0); // boot_cpuid_phys
        Self::push_u32(&mut out, u32::try_from(size_dt_strings).unwrap_or(0));
        Self::push_u32(&mut out, u32::try_from(size_dt_struct).unwrap_or(0));
        out.resize(off_mem_rsvmap, 0);
        out.extend_from_slice(&[0u8; 16]); // empty mem_rsvmap
        out.extend_from_slice(&self.struct_block);
        out.extend_from_slice(&self.strings_block);
        out
    }
    fn write_peripherals(&mut self, vcpus: u8, mmio_slots: &[MmioSlot]) {
        // /apb-pclk (24 MHz reference clock for PL011 / PL031)
        self.begin_node("apb-pclk");
        self.prop_str("compatible", "fixed-clock");
        self.prop_u32("#clock-cells", 0);
        self.prop_u32("clock-frequency", 24_000_000);
        self.prop_str("clock-output-names", "clk24mhz");
        self.prop_u32("phandle", CLK_PHANDLE);
        self.end_node();

        // /intc (GICv3)
        let gicr_size = u64::from(vcpus) * ARM64_GICR_STRIDE;
        self.begin_node(&format!("intc@{ARM64_GICD_BASE:x}"));
        self.prop_str("compatible", "arm,gic-v3");
        self.prop_empty("interrupt-controller");
        self.prop_u32("#interrupt-cells", 3);
        self.prop_u32("#address-cells", 2);
        self.prop_u32("#size-cells", 2);
        self.prop_u32("phandle", GIC_PHANDLE);
        self.prop_u64_list(
            "reg",
            &[ARM64_GICD_BASE, ARM64_GICD_SIZE, ARM64_GICR_BASE, gicr_size],
        );
        self.end_node();

        // /timer (ARMv8 generic arch timer PPIs: 13=sec, 14=non-sec, 11=virt, 10=hyp)
        self.begin_node("timer");
        self.prop_str("compatible", "arm,armv8-timer");
        self.prop_empty("always-on");
        self.prop_u32_list(
            "interrupts",
            &[
                GIC_FDT_IRQ_TYPE_PPI,
                13,
                IRQ_TYPE_LEVEL_LOW,
                GIC_FDT_IRQ_TYPE_PPI,
                14,
                IRQ_TYPE_LEVEL_LOW,
                GIC_FDT_IRQ_TYPE_PPI,
                11,
                IRQ_TYPE_LEVEL_LOW,
                GIC_FDT_IRQ_TYPE_PPI,
                10,
                IRQ_TYPE_LEVEL_LOW,
            ],
        );
        self.end_node();

        // /pl011 (PrimeCell UART)
        self.begin_node(&format!("pl011@{ARM64_PL011_BASE:x}"));
        self.prop_str_list("compatible", &["arm,pl011", "arm,primecell"]);
        self.prop_u64_list("reg", &[ARM64_PL011_BASE, PAGE_SIZE]);
        self.prop_u32_list(
            "interrupts",
            &[GIC_FDT_IRQ_TYPE_SPI, ARM64_PL011_SPI, IRQ_TYPE_LEVEL_HIGH],
        );
        self.prop_u32_list("clocks", &[CLK_PHANDLE, CLK_PHANDLE]);
        self.prop_str_list("clock-names", &["uartclk", "apb_pclk"]);
        self.end_node();

        // /pl031 (PrimeCell RTC)
        self.begin_node(&format!("pl031@{ARM64_PL031_BASE:x}"));
        self.prop_str_list("compatible", &["arm,pl031", "arm,primecell"]);
        self.prop_u64_list("reg", &[ARM64_PL031_BASE, PAGE_SIZE]);
        self.prop_u32_list(
            "interrupts",
            &[GIC_FDT_IRQ_TYPE_SPI, ARM64_PL031_SPI, IRQ_TYPE_LEVEL_HIGH],
        );
        self.prop_u32("clocks", CLK_PHANDLE);
        self.prop_str("clock-names", "apb_pclk");
        self.end_node();

        // /virtio_mmio@... nodes
        for slot in mmio_slots {
            self.begin_node(&format!("virtio_mmio@{:x}", slot.addr));
            self.prop_str("compatible", "virtio,mmio");
            self.prop_u64_list("reg", &[slot.addr, slot.size]);
            self.prop_u32_list(
                "interrupts",
                &[GIC_FDT_IRQ_TYPE_SPI, slot.gsi, IRQ_TYPE_EDGE_RISING],
            );
            self.prop_empty("dma-coherent");
            self.end_node();
        }
    }
}

/// Builds a complete ARM64 Linux Flattened Device Tree (DTB v17) for a VM with
/// `vcpus` CPUs, `ram_layout`, kernel `cmdline`, and `mmio_slots`.
///
/// # Errors
/// Returns [`VmmError::InvalidConfig`] if `vcpus == 0` or the serialized DTB
/// exceeds [`ARM64_FDT_MAX_SIZE`].
pub fn build_arm64_fdt(
    vcpus: u8,
    ram_layout: Arm64RamLayout,
    cmdline: &str,
    mmio_slots: &[MmioSlot],
) -> Result<Vec<u8>> {
    if vcpus == 0 {
        return Err(VmmError::InvalidConfig("vcpu count must be >= 1".into()));
    }
    let mut fdt = FdtWriter::new();
    fdt.begin_node("");
    fdt.prop_str("compatible", "linux,dummy-virt");
    fdt.prop_u32("#address-cells", 2);
    fdt.prop_u32("#size-cells", 2);
    fdt.prop_u32("interrupt-parent", GIC_PHANDLE);

    // /chosen
    fdt.begin_node("chosen");
    fdt.prop_str("bootargs", cmdline);
    fdt.prop_str("stdout-path", &format!("/pl011@{ARM64_PL011_BASE:x}"));
    fdt.end_node();

    // /memory
    fdt.begin_node(&format!("memory@{:x}", ram_layout.ram.base));
    fdt.prop_str("device_type", "memory");
    fdt.prop_u64_list("reg", &[ram_layout.ram.base, ram_layout.ram.size]);
    fdt.end_node();

    // /cpus
    fdt.begin_node("cpus");
    fdt.prop_u32("#address-cells", 1);
    fdt.prop_u32("#size-cells", 0);
    for cpu in 0..u32::from(vcpus) {
        fdt.begin_node(&format!("cpu@{cpu:x}"));
        fdt.prop_str("device_type", "cpu");
        fdt.prop_str("compatible", "arm,arm-v8");
        fdt.prop_str("enable-method", "psci");
        fdt.prop_u32("reg", cpu);
        fdt.end_node();
    }
    fdt.end_node();

    // /psci
    fdt.begin_node("psci");
    fdt.prop_str_list("compatible", &["arm,psci-0.2", "arm,psci"]);
    fdt.prop_str("method", "hvc");
    fdt.end_node();

    fdt.write_peripherals(vcpus, mmio_slots);

    fdt.end_node();
    let blob = fdt.finish();
    if u64::try_from(blob.len()).unwrap_or(u64::MAX) > ARM64_FDT_MAX_SIZE {
        return Err(VmmError::InvalidConfig(
            "generated ARM64 FDT exceeds 2 MiB window".into(),
        ));
    }
    Ok(blob)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{Arm64MmioAllocator, plan_aarch64_ram};

    #[test]
    fn builds_valid_dtb_v17_header_and_nodes() {
        let layout = plan_aarch64_ram(512).unwrap();
        let mut alloc = Arm64MmioAllocator::new();
        let slots = vec![alloc.alloc().unwrap(), alloc.alloc().unwrap()];
        let dtb = build_arm64_fdt(2, layout, "console=hvc0 root=/dev/vda", &slots).unwrap();

        assert!(dtb.len() >= FDT_HEADER_SIZE);
        let magic = u32::from_be_bytes([dtb[0], dtb[1], dtb[2], dtb[3]]);
        let total_size = u32::from_be_bytes([dtb[4], dtb[5], dtb[6], dtb[7]]);
        let version = u32::from_be_bytes([dtb[20], dtb[21], dtb[22], dtb[23]]);
        assert_eq!(magic, FDT_MAGIC);
        assert_eq!(total_size as usize, dtb.len());
        assert_eq!(version, FDT_VERSION);

        let text = String::from_utf8_lossy(&dtb);
        assert!(text.contains("arm,gic-v3"));
        assert!(text.contains("arm,armv8-timer"));
        assert!(text.contains("virtio,mmio"));
        assert!(text.contains("console=hvc0 root=/dev/vda"));
    }
}
