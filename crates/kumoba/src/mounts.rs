use crate::{Error, GuestPath, HostMount, Result};

/// Validates host mount configurations for safety, canonical paths, and non-overlap.
///
/// # Errors
///
/// Returns an error if host mounts are unsupported on this host, exceed the mount limit,
/// target invalid paths, reference non-canonical or disallowed host directories, or overlap.
pub fn validate_host_mounts(mounts: &[HostMount]) -> Result<()> {
    if mounts.is_empty() {
        return Ok(());
    }
    if !cfg!(any(
        target_os = "macos",
        all(target_os = "linux", target_arch = "x86_64")
    )) {
        return Err(Error::InvalidInput(
            "host folder mounts require macOS or x86_64 Linux confinement".into(),
        ));
    }
    if mounts.len() > 8 {
        return Err(Error::InvalidInput(
            "at most 8 host mounts are supported".into(),
        ));
    }
    for (index, mount) in mounts.iter().enumerate() {
        GuestPath::new(&mount.target)?;
        if !mount.target.starts_with("/workspace/")
            || mount.target.contains("//")
            || mount.target.ends_with('/')
            || mount.target.split('/').any(|p| p == ".")
        {
            return Err(Error::InvalidInput(
                "host mounts must target a directory below /workspace".into(),
            ));
        }
        let source = std::fs::canonicalize(&mount.source)?;
        if source.as_os_str() != mount.source.as_os_str()
            || source
                .to_str()
                .is_none_or(|p| p.chars().any(char::is_control))
            || cfg!(target_os = "linux")
                && ["/proc", "/sys", "/dev", "/run"]
                    .iter()
                    .any(|p| source.starts_with(p))
            || !source.is_dir()
            || source.parent().is_none()
            || source.as_os_str().as_encoded_bytes().len() > 4096
        {
            return Err(Error::InvalidInput(
                "mount source must be a canonical host directory other than root".into(),
            ));
        }
        for other in &mounts[..index] {
            if std::path::Path::new(&mount.target).starts_with(&other.target)
                || std::path::Path::new(&other.target).starts_with(&mount.target)
                || source.starts_with(&other.source)
                || other.source.starts_with(&source)
            {
                return Err(Error::InvalidInput(
                    "mount sources and targets must not overlap".into(),
                ));
            }
        }
    }
    Ok(())
}

/// Pin the explicit grants when they are configured. A later start (including
/// a cold start) must never silently adopt a replacement directory.
pub(crate) fn identities(
    config: &crate::SandboxConfig,
    runtime: &crate::RuntimeConfig,
) -> Result<Vec<kumoba_protocol::MountIdentity>> {
    use std::os::unix::fs::MetadataExt;
    if !cfg!(target_os = "linux") || config.mounts.is_empty() {
        return Ok(Vec::new());
    }
    let image = std::fs::canonicalize(&config.image).ok();
    config
        .mounts
        .iter()
        .map(|mount| {
            let source = &mount.source;
            if source.starts_with(&runtime.state_dir)
                || [&runtime.state_dir, &runtime.worker, &runtime.firmware]
                    .into_iter()
                    .chain(image.as_ref())
                    .any(|path| path.starts_with(source))
            {
                return Err(Error::InvalidInput(
                    "a host folder must be separate from the runtime, state store and image".into(),
                ));
            }
            let meta = std::fs::symlink_metadata(source)?;
            if !meta.is_dir() {
                return Err(Error::InvalidInput("host folder changed".into()));
            }
            let time = meta
                .created()?
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| Error::InvalidInput("unusable host folder birth time".into()))?;
            Ok(kumoba_protocol::MountIdentity {
                dev: meta.dev(),
                ino: meta.ino(),
                born: time.as_secs(),
                nanos: time.subsec_nanos(),
            })
        })
        .collect()
}

#[cfg(all(
    test,
    any(target_os = "macos", all(target_os = "linux", target_arch = "x86_64"))
))]
mod tests {
    use super::*;

    #[test]
    fn reject_redirected_overlapping_and_unsafe_grants() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let source = root.join("share");
        std::fs::create_dir_all(source.join("sub")).unwrap();
        std::os::unix::fs::symlink(&source, root.join("redirect")).unwrap();
        let mount = HostMount {
            source: source.clone(),
            target: "/workspace/a".into(),
            read_only: true,
        };
        validate_host_mounts(std::slice::from_ref(&mount)).unwrap();
        for path in [
            "/".into(),
            root.join("redirect"),
            root.join("absent"),
            root.join("share/../share"),
        ] {
            assert!(
                validate_host_mounts(&[HostMount {
                    source: path,
                    ..mount.clone()
                }])
                .is_err()
            );
        }
        for path in ["/workspace/", "/workspace//a", "/workspace/../a", "/etc"] {
            assert!(
                validate_host_mounts(&[HostMount {
                    target: path.into(),
                    ..mount.clone()
                }])
                .is_err()
            );
        }
        assert!(
            validate_host_mounts(&[
                mount,
                HostMount {
                    source: source.join("sub"),
                    target: "/workspace/b".into(),
                    read_only: false
                }
            ])
            .is_err()
        );
    }
}
