use crate::{Error, Result, RuntimeConfig};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostPlatform {
    MacOsArm64,
    LinuxArm64,
    LinuxX86_64,
}
impl HostPlatform {
    pub fn current() -> Result<Self> {
        match (std::env::consts::OS,std::env::consts::ARCH) {
            ("macos","aarch64") => Ok(Self::MacOsArm64),
            ("linux","aarch64") => Ok(Self::LinuxArm64),
            ("linux","x86_64") => Ok(Self::LinuxX86_64),
            _ => Err(Error::InvalidInput("supported hosts are macOS/ARM64 and Linux/ARM64 or x86_64; Windows requires the experimental WSL2 Linux route".into())),
        }
    }
    pub fn image_arch(self) -> &'static str {
        match self {
            Self::MacOsArm64 | Self::LinuxArm64 => "arm64",
            Self::LinuxX86_64 => "x86_64",
        }
    }
    pub fn guest_target(self) -> &'static str {
        match self {
            Self::MacOsArm64 | Self::LinuxArm64 => "aarch64-unknown-linux-musl",
            Self::LinuxX86_64 => "x86_64-unknown-linux-musl",
        }
    }
    fn libraries(self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        match self {
            Self::MacOsArm64 => (
                vec![
                    "/opt/homebrew/opt/libkrun/lib/libkrun.2.dylib".into(),
                    "/opt/homebrew/opt/libkrun/lib/libkrun.1.dylib".into(),
                    "/opt/homebrew/opt/libkrun/lib/libkrun.dylib".into(),
                ],
                vec![
                    "/opt/homebrew/opt/libkrunfw/lib/libkrunfw.6.dylib".into(),
                    "/opt/homebrew/opt/libkrunfw/lib/libkrunfw.5.dylib".into(),
                ],
            ),
            Self::LinuxArm64 | Self::LinuxX86_64 => {
                let arch = if self == Self::LinuxArm64 {
                    "aarch64"
                } else {
                    "x86_64"
                };
                let dirs = [
                    "/usr/local/lib64".to_owned(),
                    "/usr/local/lib".to_owned(),
                    "/usr/lib64".to_owned(),
                    format!("/usr/local/lib/{arch}-linux-gnu"),
                    format!("/usr/lib/{arch}-linux-gnu"),
                    "/usr/lib".to_owned(),
                ];
                (
                    dirs.iter()
                        .map(|d| Path::new(d).join("libkrun.so.2"))
                        .collect(),
                    dirs.iter()
                        .map(|d| Path::new(d).join("libkrunfw.so.6"))
                        .collect(),
                )
            }
        }
    }
}
fn find_library(variable: &str, candidates: Vec<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = std::env::var_os(variable) {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        return Err(Error::InvalidInput(format!(
            "{variable} must name an existing trusted library file"
        )));
    }
    candidates.into_iter().find(|p| p.is_file()).ok_or_else(|| {
        Error::InvalidInput(format!(
            "required host library not found; install libkrun 2.0 with libkrun_init and libkrunfw 6 or set {variable}"
        ))
    })
}
fn beside_executable(mut candidates: Vec<PathBuf>, names: &[&str]) -> Vec<PathBuf> {
    let bundled = std::env::current_exe().ok().and_then(|exe| {
        exe.parent()
            .and_then(Path::parent)
            .map(|dir| dir.join("lib"))
    });
    if let Some(dir) = bundled {
        let mut first: Vec<PathBuf> = names.iter().map(|name| dir.join(name)).collect();
        first.append(&mut candidates);
        candidates = first;
    }
    candidates
}
fn mac_firmware_name(library: &Path) -> &'static str {
    if library
        .file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"libkrun.1."))
    {
        "libkrunfw.5.dylib"
    } else {
        "libkrunfw.6.dylib"
    }
}
impl RuntimeConfig {
    // Only the worker loads the library. Reject known legacy paths here as
    // well, even when an unrelated libkrun_init is installed beside them.
    #[cfg(target_os = "macos")]
    pub(crate) fn uses_legacy_krun(&self) -> bool {
        fn legacy_name(path: &Path) -> bool {
            path.file_name().is_some_and(|name| {
                let name = name.as_encoded_bytes();
                name.starts_with(b"libkrun.1.") || name.starts_with(b"libkrunfw.5.")
            })
        }
        [&self.library, &self.firmware].into_iter().any(|path| {
            legacy_name(path)
                || path
                    .canonicalize()
                    .is_ok_and(|resolved| legacy_name(&resolved))
        })
    }

    pub fn for_host(worker: impl Into<PathBuf>, state_dir: impl Into<PathBuf>) -> Result<Self> {
        let platform = HostPlatform::current()?;
        let (libraries, firmware) = platform.libraries();
        let (libraries, firmware) = match platform {
            HostPlatform::MacOsArm64 => (
                beside_executable(libraries, &["libkrun.2.dylib", "libkrun.1.dylib"]),
                beside_executable(firmware, &["libkrunfw.6.dylib", "libkrunfw.5.dylib"]),
            ),
            HostPlatform::LinuxArm64 | HostPlatform::LinuxX86_64 => (
                beside_executable(libraries, &["libkrun.so.2"]),
                beside_executable(firmware, &["libkrunfw.so.6"]),
            ),
        };
        let library = find_library("KUMOBAD_LIBKRUN", libraries)?;
        let mut firmware = firmware;
        if platform == HostPlatform::MacOsArm64 {
            let resolved = library.canonicalize()?;
            let name = mac_firmware_name(&resolved);
            firmware.retain(|path| path.ends_with(name));
        }
        Ok(Self::new(
            worker,
            library,
            find_library("KUMOBAD_LIBKRUNFW", firmware)?,
            state_dir,
        ))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn macos_pairs_each_library_with_its_firmware_abi() {
        for name in ["libkrun.1.dylib", "libkrun.1.19.6.dylib"] {
            assert_eq!(mac_firmware_name(Path::new(name)), "libkrunfw.5.dylib");
        }
        for name in ["libkrun.2.dylib", "libkrun.2.0.0.dylib"] {
            assert_eq!(mac_firmware_name(Path::new(name)), "libkrunfw.6.dylib");
        }
    }
    #[test]
    fn guest_architecture_and_host_library_names() {
        assert_eq!(
            HostPlatform::LinuxX86_64.guest_target(),
            "x86_64-unknown-linux-musl"
        );
        assert_eq!(
            HostPlatform::LinuxArm64.image_arch(),
            HostPlatform::MacOsArm64.image_arch()
        );
        for p in [HostPlatform::LinuxArm64, HostPlatform::LinuxX86_64] {
            let (lib, fw) = p.libraries();
            assert!(lib.iter().all(|p| p.ends_with("libkrun.so.2")));
            assert!(fw.iter().all(|p| p.ends_with("libkrunfw.so.6")));
        }
    }
}
