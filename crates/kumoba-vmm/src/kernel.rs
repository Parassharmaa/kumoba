//! Kernel payload loader (`libkrunfw` ABI 6 and raw uncompressed images) with
//! Verus-verified guest physical placement checks.

use crate::{Result, VmmError};
use libloading::Library;
use std::path::Path;

/// Expected `libkrunfw` ABI version returned by `krunfw_get_version()`.
pub const LIBKRUNFW_ABI_VERSION: i32 = 6;

/// Verus-verified guest physical placement checks for kernel image and cmdline.
pub mod placement {
    use vstd::prelude::*;

    verus! {

    /// Minimum page alignment for guest kernel placement (4 KiB).
    pub const PAGE_SIZE: u64 = 4096;

    /// Validated placement of a kernel image and its command-line buffer inside
    /// a contiguous guest RAM region `[ram_base, ram_base + ram_size)`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct KernelPlacement {
        /// Base guest physical address of the RAM region containing the kernel.
        pub ram_base: u64,
        /// Size in bytes of the RAM region.
        pub ram_size: u64,
        /// Guest physical address where the kernel image is loaded.
        pub load_addr: u64,
        /// Kernel image size in bytes.
        pub size: u64,
        /// Guest physical entry point address.
        pub entry_addr: u64,
        /// Guest physical address of the NUL-terminated kernel command line.
        pub cmdline_addr: u64,
        /// Length in bytes of the NUL-terminated kernel command line.
        pub cmdline_len: u64,
    }

    /// Mathematical specification of a safe, non-overlapping, overflow-free
    /// kernel and command-line placement in guest RAM.
    pub open spec fn valid_placement_spec(
        ram_base: u64,
        ram_size: u64,
        load_addr: u64,
        size: u64,
        entry_addr: u64,
        cmdline_addr: u64,
        cmdline_len: u64,
    ) -> bool {
        let ram_end = ram_base as int + ram_size as int;
        let kernel_end = load_addr as int + size as int;
        let cmdline_end = cmdline_addr as int + cmdline_len as int;

        ram_size > 0
            && ram_end <= u64::MAX as int
            && size > 0
            && cmdline_len > 0
            && (load_addr as int) % (PAGE_SIZE as int) == 0
            && ram_base as int <= load_addr as int
            && kernel_end <= ram_end
            && load_addr as int <= entry_addr as int
            && (entry_addr as int) < kernel_end
            && ram_base as int <= cmdline_addr as int
            && cmdline_end <= ram_end
            && (kernel_end <= cmdline_addr as int || cmdline_end <= load_addr as int)
    }

    /// Validates kernel and command-line placement inside `[ram_base, ram_base + ram_size)`.
    ///
    /// Formally verified to return `Some(placement)` if and only if
    /// `valid_placement_spec` holds, guaranteeing no `u64` overflows, page
    /// alignment of `load_addr`, containment of both regions and `entry_addr`
    /// within guest RAM, and strict disjointness of kernel and command line.
    #[must_use]
    pub fn validate_kernel_placement(
        ram_base: u64,
        ram_size: u64,
        load_addr: u64,
        size: u64,
        entry_addr: u64,
        cmdline_addr: u64,
        cmdline_len: u64,
    ) -> (res: Option<KernelPlacement>)
        ensures
            match res {
                Some(p) => {
                    valid_placement_spec(
                        ram_base,
                        ram_size,
                        load_addr,
                        size,
                        entry_addr,
                        cmdline_addr,
                        cmdline_len,
                    )
                        && p.ram_base == ram_base
                        && p.ram_size == ram_size
                        && p.load_addr == load_addr
                        && p.size == size
                        && p.entry_addr == entry_addr
                        && p.cmdline_addr == cmdline_addr
                        && p.cmdline_len == cmdline_len
                }
                None => !valid_placement_spec(
                    ram_base,
                    ram_size,
                    load_addr,
                    size,
                    entry_addr,
                    cmdline_addr,
                    cmdline_len,
                ),
            },
    {
        if ram_size == 0 || size == 0 || cmdline_len == 0 {
            return None;
        }
        if ram_base > u64::MAX - ram_size {
            return None;
        }
        let ram_end = ram_base + ram_size;
        if !load_addr.is_multiple_of(PAGE_SIZE) {
            return None;
        }
        if load_addr > u64::MAX - size {
            return None;
        }
        let kernel_end = load_addr + size;
        if load_addr < ram_base || kernel_end > ram_end {
            return None;
        }
        if entry_addr < load_addr || entry_addr >= kernel_end {
            return None;
        }
        if cmdline_addr > u64::MAX - cmdline_len {
            return None;
        }
        let cmdline_end = cmdline_addr + cmdline_len;
        if cmdline_addr < ram_base || cmdline_end > ram_end {
            return None;
        }
        if kernel_end > cmdline_addr && cmdline_end > load_addr {
            return None;
        }
        Some(KernelPlacement {
            ram_base,
            ram_size,
            load_addr,
            size,
            entry_addr,
            cmdline_addr,
            cmdline_len,
        })
    }

    } // verus!
}

pub use placement::{KernelPlacement, PAGE_SIZE, validate_kernel_placement};

/// Provenance/format of a loaded kernel payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelFormat {
    /// Uncompressed kernel bundle extracted from `libkrunfw.so.6` / `libkrunfw.6.dylib`.
    Libkrunfw {
        /// ABI version reported by `krunfw_get_version()`.
        abi_version: i32,
    },
    /// Raw uncompressed kernel image loaded directly from a file on disk.
    RawImage,
}

enum Backing {
    Owned(Vec<u8>),
    Libkrunfw {
        /// Keeps the loaded shared object mapped while `ptr` is borrowed.
        _library: Library,
        ptr: *const u8,
        len: usize,
    },
}

// SAFETY: `Backing::Libkrunfw` points to an immutable static kernel image in
// the shared library's read-only data segment, kept alive by `_library`.
unsafe impl Send for Backing {}
// SAFETY: Shared immutable access to read-only kernel bytes is thread-safe.
unsafe impl Sync for Backing {}

/// Loaded uncompressed Linux kernel image ready to copy into guest RAM.
pub struct KernelPayload {
    backing: Backing,
    load_addr: u64,
    entry_addr: u64,
    format: KernelFormat,
}

impl std::fmt::Debug for KernelPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KernelPayload")
            .field("format", &self.format)
            .field("load_addr", &format_args!("{:#x}", self.load_addr))
            .field("entry_addr", &format_args!("{:#x}", self.entry_addr))
            .field("size", &self.bytes().len())
            .finish_non_exhaustive()
    }
}

impl KernelPayload {
    /// Loads a kernel image from a `libkrunfw` ABI 6 shared library
    /// (`libkrunfw.so.6` on Linux or `libkrunfw.6.dylib` on macOS).
    ///
    /// # Errors
    /// Returns [`VmmError::Library`] if loading or symbol lookup fails, or
    /// [`VmmError::InvalidConfig`] if the ABI version, kernel pointer, or
    /// addresses are invalid.
    pub fn from_libkrunfw(path: &Path) -> Result<Self> {
        type GetVersion = unsafe extern "C" fn() -> libc::c_int;
        type GetKernel = unsafe extern "C" fn(*mut usize, *mut usize, *mut usize) -> *const u8;

        // SAFETY: Caller supplies a trusted `libkrunfw` shared library path.
        let library = unsafe { Library::new(path)? };
        // SAFETY: `krunfw_get_version` takes no arguments and returns an `int`.
        let abi_version = unsafe {
            let get_version: libloading::Symbol<'_, GetVersion> =
                library.get(b"krunfw_get_version\0")?;
            get_version()
        };
        if abi_version != LIBKRUNFW_ABI_VERSION {
            return Err(VmmError::InvalidConfig(format!(
                "expected libkrunfw ABI {LIBKRUNFW_ABI_VERSION}, found {abi_version}"
            )));
        }

        let mut load_addr: usize = 0;
        let mut entry_addr: usize = 0;
        let mut size: usize = 0;
        // SAFETY: `krunfw_get_kernel` writes valid `size_t` outputs and returns
        // a pointer to a static buffer of length `size` inside `library`.
        let ptr = unsafe {
            let get_kernel: libloading::Symbol<'_, GetKernel> =
                library.get(b"krunfw_get_kernel\0")?;
            get_kernel(&raw mut load_addr, &raw mut entry_addr, &raw mut size)
        };
        if ptr.is_null() || size == 0 {
            return Err(VmmError::InvalidConfig(
                "libkrunfw returned an empty or null kernel image".into(),
            ));
        }

        let load_addr = u64::try_from(load_addr)
            .map_err(|_| VmmError::InvalidConfig("kernel load address does not fit u64".into()))?;
        let entry_addr = u64::try_from(entry_addr)
            .map_err(|_| VmmError::InvalidConfig("kernel entry address does not fit u64".into()))?;

        Ok(Self {
            backing: Backing::Libkrunfw {
                _library: library,
                ptr,
                len: size,
            },
            load_addr,
            entry_addr,
            format: KernelFormat::Libkrunfw { abi_version },
        })
    }

    /// Loads a raw uncompressed kernel image from disk (`vmlinux` flat binary or
    /// ARM64 `Image`) with explicit guest physical load and entry addresses.
    ///
    /// # Errors
    /// Returns [`VmmError::Io`] if reading the file fails, or
    /// [`VmmError::InvalidConfig`] if the image is empty.
    pub fn from_raw_image(path: &Path, load_addr: u64, entry_addr: u64) -> Result<Self> {
        let bytes = std::fs::read(path)?;
        if bytes.is_empty() {
            return Err(VmmError::InvalidConfig("raw kernel image is empty".into()));
        }
        Ok(Self {
            backing: Backing::Owned(bytes),
            load_addr,
            entry_addr,
            format: KernelFormat::RawImage,
        })
    }

    /// Returns the uncompressed kernel bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        match &self.backing {
            Backing::Owned(buf) => buf.as_slice(),
            Backing::Libkrunfw { ptr, len, .. } => {
                // SAFETY: `ptr` points to `len` valid immutable bytes inside `_library`,
                // which stays loaded for `&self`.
                unsafe { std::slice::from_raw_parts(*ptr, *len) }
            }
        }
    }

    /// Returns the guest physical load address.
    #[must_use]
    pub fn load_addr(&self) -> u64 {
        self.load_addr
    }

    /// Returns the guest physical entry point address.
    #[must_use]
    pub fn entry_addr(&self) -> u64 {
        self.entry_addr
    }

    /// Returns the payload format metadata.
    #[must_use]
    pub fn format(&self) -> KernelFormat {
        self.format
    }

    /// Validates that this kernel and a command-line buffer at `cmdline_addr`
    /// fit safely and disjointly within `[ram_base, ram_base + ram_size)`.
    ///
    /// # Errors
    /// Returns [`VmmError::InvalidConfig`] if the kernel or command line does
    /// not satisfy [`validate_kernel_placement`].
    pub fn validate_placement(
        &self,
        ram_base: u64,
        ram_size: u64,
        cmdline_addr: u64,
        cmdline_len: usize,
    ) -> Result<KernelPlacement> {
        let size = u64::try_from(self.bytes().len())
            .map_err(|_| VmmError::InvalidConfig("kernel size exceeds u64".into()))?;
        let cmdline_len = u64::try_from(cmdline_len)
            .map_err(|_| VmmError::InvalidConfig("cmdline length exceeds u64".into()))?;
        validate_kernel_placement(
            ram_base,
            ram_size,
            self.load_addr,
            size,
            self.entry_addr,
            cmdline_addr,
            cmdline_len,
        )
        .ok_or_else(|| {
            VmmError::InvalidConfig(format!(
                "kernel [{:#x}..+{:#x}] (entry {:#x}) or cmdline [{:#x}..+{:#x}] does not fit cleanly in RAM [{:#x}..+{:#x}]",
                self.load_addr, size, self.entry_addr, cmdline_addr, cmdline_len, ram_base, ram_size
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn placement_accepts_disjoint_aligned_kernel_and_cmdline() {
        let placement = validate_kernel_placement(
            0,
            512 * 1024 * 1024,
            0x0100_0000,
            16 * 1024 * 1024,
            0x0100_0000,
            0x0002_0000,
            128,
        )
        .expect("valid x86_64 placement");
        assert_eq!(placement.load_addr, 0x0100_0000);
        assert_eq!(placement.entry_addr, 0x0100_0000);
    }

    #[test]
    fn placement_rejects_overlap_misalignment_oob_and_overflow() {
        // Overlapping kernel and cmdline
        assert!(
            validate_kernel_placement(0, 64 << 20, 0x10_0000, 0x10_0000, 0x10_0000, 0x18_0000, 64)
                .is_none()
        );
        // Unaligned load_addr
        assert!(
            validate_kernel_placement(0, 64 << 20, 0x10_0001, 0x10_0000, 0x10_0001, 0x2_0000, 64)
                .is_none()
        );
        // Entry outside kernel
        assert!(
            validate_kernel_placement(0, 64 << 20, 0x10_0000, 0x10_0000, 0x20_0000, 0x2_0000, 64)
                .is_none()
        );
        // Kernel exceeds RAM
        assert!(
            validate_kernel_placement(0, 0x15_0000, 0x10_0000, 0x10_0000, 0x10_0000, 0x2_0000, 64)
                .is_none()
        );
        // u64 overflow in ram_base + ram_size
        assert!(
            validate_kernel_placement(
                u64::MAX - 4095,
                8192,
                u64::MAX - 4095,
                4096,
                u64::MAX - 4095,
                0,
                16
            )
            .is_none()
        );
    }

    #[test]
    fn raw_image_loads_and_validates() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("kumoba-vmm-test-kernel-{}.bin", std::process::id()));
        std::fs::write(&path, vec![0x90u8; 8192]).unwrap();
        let payload = KernelPayload::from_raw_image(&path, 0x100_0000, 0x100_0100).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(payload.format(), KernelFormat::RawImage);
        assert_eq!(payload.bytes().len(), 8192);
        let p = payload
            .validate_placement(0, 64 << 20, 0x2_0000, 64)
            .unwrap();
        assert_eq!(p.entry_addr, 0x100_0100);
    }

    #[test]
    fn loads_pinned_libkrunfw_when_present() {
        let candidate = std::env::var_os("KUMOBAD_LIBKRUNFW")
            .map(PathBuf::from)
            .or_else(|| {
                let arch_dir = match std::env::consts::ARCH {
                    "x86_64" => "x86_64-linux-gnu",
                    "aarch64" => "aarch64-linux-gnu",
                    _ => return None,
                };
                let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../../.local/libkrunfw/lib")
                    .join(arch_dir)
                    .join("libkrunfw.so.6");
                p.is_file().then_some(p)
            });
        let Some(path) = candidate else {
            return;
        };
        let payload = KernelPayload::from_libkrunfw(&path).expect("load libkrunfw");
        assert_eq!(
            payload.format(),
            KernelFormat::Libkrunfw {
                abi_version: LIBKRUNFW_ABI_VERSION
            }
        );
        assert!(payload.bytes().len() > 1024 * 1024);
        assert_eq!(payload.load_addr() % PAGE_SIZE, 0);
        // Validate against a 512 MiB RAM window (x86_64 base 0, arm64 base 0x8000_0000).
        let (ram_base, cmdline_addr) = if cfg!(target_arch = "aarch64") {
            (0x8000_0000u64, 0x9f00_0000u64)
        } else {
            (0u64, 0x2_0000u64)
        };
        let placement = payload
            .validate_placement(ram_base, 512 * 1024 * 1024, cmdline_addr, 256)
            .expect("libkrunfw placement valid");
        assert_eq!(placement.load_addr, payload.load_addr());
        assert_eq!(placement.entry_addr, payload.entry_addr());
    }
}
