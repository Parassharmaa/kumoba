//! Host filesystem confinement for `virtio-fs`:
//! - Linux `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV`
//! - `statx` identity pinning (`dev`, `ino`, `born`, `nanos`)
//! - Per-share thread Landlock ABI 3 confinement (`PR_SET_NO_NEW_PRIVS` +
//!   `landlock_create_ruleset` + `landlock_add_rule` + `landlock_restrict_self`)
//! - Refusal to serve host mounts when running as `euid == 0`.

use crate::{Result, VmmError};
use kumoba_protocol::MountIdentity;
use serde::{Deserialize, Serialize};
use std::{
    ffi::{CStr, CString},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::Path,
};

/// Pinned filesystem identity for a host directory or regular file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIdentity {
    /// Device number (`makedev(major, minor)`).
    pub dev: u64,
    /// Inode number.
    pub ino: u64,
    /// Birth time seconds since Unix epoch (0 if filesystem lacks `STATX_BTIME`).
    pub born: u64,
    /// Birth time nanoseconds.
    pub nanos: u32,
}

impl FileIdentity {
    /// Converts a `kumoba_protocol::MountIdentity` into [`FileIdentity`].
    #[must_use]
    pub fn from_mount_identity(id: &MountIdentity) -> Self {
        Self {
            dev: id.dev,
            ino: id.ino,
            born: id.born,
            nanos: id.nanos,
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{
        AsRawFd, CStr, CString, FileIdentity, FromRawFd, MountIdentity, OwnedFd, Path, RawFd,
        Result, VmmError,
    };
    use std::os::unix::ffi::OsStrExt;

    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }

    const RESOLVE_NO_XDEV: u64 = 0x01;
    const RESOLVE_NO_SYMLINKS: u64 = 0x04;
    const RESOLVE_BENEATH: u64 = 0x08;
    const CONFINE_RESOLVE: u64 = RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV;

    // Landlock ABI 3 constants (Linux UAPI <linux/landlock.h>).
    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
    const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
    const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
    const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
    const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
    const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
    const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
    const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
    const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
    const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
    const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
    const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
    const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
    const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
    const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;
    const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;

    const LANDLOCK_RO_RIGHTS: u64 =
        LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;
    const LANDLOCK_RW_RIGHTS: u64 = LANDLOCK_RO_RIGHTS
        | LANDLOCK_ACCESS_FS_WRITE_FILE
        | LANDLOCK_ACCESS_FS_REMOVE_DIR
        | LANDLOCK_ACCESS_FS_REMOVE_FILE
        | LANDLOCK_ACCESS_FS_MAKE_DIR
        | LANDLOCK_ACCESS_FS_MAKE_REG
        | LANDLOCK_ACCESS_FS_MAKE_SYM
        | LANDLOCK_ACCESS_FS_REFER
        | LANDLOCK_ACCESS_FS_TRUNCATE;
    const LANDLOCK_ALL_HANDLED_ABI3: u64 = LANDLOCK_RW_RIGHTS
        | LANDLOCK_ACCESS_FS_MAKE_CHAR
        | LANDLOCK_ACCESS_FS_MAKE_SOCK
        | LANDLOCK_ACCESS_FS_MAKE_FIFO
        | LANDLOCK_ACCESS_FS_MAKE_BLOCK;

    #[repr(C)]
    struct LandlockRulesetAttr {
        handled_access_fs: u64,
    }

    #[repr(C, packed)]
    struct LandlockPathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    /// Queries full `statx` metadata (including `STATX_BTIME`) for `fd`.
    ///
    /// # Errors
    /// Returns an OS I/O error if the `statx` syscall fails.
    pub fn statx_fd(fd: RawFd) -> std::io::Result<libc::statx> {
        // SAFETY: `libc::statx` is a plain C struct zero-initialized before syscall.
        let mut stx: libc::statx = unsafe { std::mem::zeroed() };
        let empty = c"";
        // SAFETY: Valid `fd` and NUL-terminated empty path with `AT_EMPTY_PATH`.
        let rc = unsafe {
            libc::statx(
                fd,
                empty.as_ptr(),
                libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
                libc::STATX_BASIC_STATS | libc::STATX_BTIME,
                &raw mut stx,
            )
        };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(stx)
    }

    /// Extracts [`FileIdentity`] directly from an already-fetched `libc::statx`.
    #[must_use]
    pub fn file_identity_from_statx(stx: &libc::statx) -> FileIdentity {
        let dev = libc::makedev(stx.stx_dev_major, stx.stx_dev_minor);
        let (born, nanos) = if (stx.stx_mask & libc::STATX_BTIME) != 0 && stx.stx_btime.tv_sec >= 0
        {
            (
                u64::try_from(stx.stx_btime.tv_sec).unwrap_or(0),
                stx.stx_btime.tv_nsec,
            )
        } else {
            (0, 0)
        };
        FileIdentity {
            dev,
            ino: stx.stx_ino,
            born,
            nanos,
        }
    }

    /// Extracts [`FileIdentity`] from an open file descriptor via `statx`.
    ///
    /// # Errors
    /// Propagates any error from [`statx_fd`].
    pub fn file_identity(fd: RawFd) -> std::io::Result<FileIdentity> {
        let stx = statx_fd(fd)?;
        Ok(file_identity_from_statx(&stx))
    }

    /// Opens `rel_path` strictly beneath `dir_fd` using `openat2` with
    /// `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV`.
    ///
    /// # Errors
    /// Returns an OS I/O error if `openat2` rejects or fails to open `rel_path`.
    pub fn openat2_beneath(
        dir_fd: RawFd,
        rel_path: &CStr,
        flags: u64,
        mode: u64,
    ) -> std::io::Result<OwnedFd> {
        let how = OpenHow {
            flags: flags | u64::try_from(libc::O_CLOEXEC).unwrap_or(0),
            mode,
            resolve: CONFINE_RESOLVE,
        };
        // SAFETY: Standard Linux `SYS_openat2` invocation with valid `OpenHow` struct.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                dir_fd,
                rel_path.as_ptr(),
                &raw const how,
                size_of::<OpenHow>(),
            )
        };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let raw = RawFd::try_from(rc)
            .map_err(|_| std::io::Error::other("openat2 returned out-of-range fd"))?;
        // SAFETY: `raw` is a freshly opened valid file descriptor.
        Ok(unsafe { OwnedFd::from_raw_fd(raw) })
    }

    /// Opens the host mount root directory (refusing `euid == 0` and verifying
    /// exact `MountIdentity` via `statx`).
    ///
    /// # Errors
    /// Returns [`VmmError::InvalidConfig`] if running as root, if `path`
    /// contains NUL bytes, or if the pinned identity does not match; returns
    /// [`VmmError::Io`] if opening or statting the directory fails.
    pub fn open_pinned_root(path: &Path, expected: &MountIdentity) -> Result<OwnedFd> {
        // SAFETY: `geteuid()` has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return Err(VmmError::InvalidConfig(
                "refusing to expose host folder mounts as root (euid == 0)".into(),
            ));
        }
        let cpath = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| VmmError::InvalidConfig("host mount path contains interior NUL".into()))?;
        // Open without following the final component symlink.
        // SAFETY: Valid NUL-terminated path with O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC.
        let fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(VmmError::Io(std::io::Error::last_os_error()));
        }
        // SAFETY: `fd` is a freshly opened directory descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let actual = file_identity(owned.as_raw_fd())?;
        let exp = FileIdentity::from_mount_identity(expected);
        if actual != exp {
            return Err(VmmError::InvalidConfig(format!(
                "host folder identity changed for {} (expected {exp:?}, found {actual:?})",
                path.display()
            )));
        }
        Ok(owned)
    }

    /// Confines the **current thread** with Landlock ABI 3 so it may access ONLY
    /// `root_fd` (read-only rights if `read_only`, read-write rights otherwise).
    ///
    /// # Errors
    /// Returns [`VmmError::Io`] if `prctl(PR_SET_NO_NEW_PRIVS)` fails, or
    /// [`VmmError::Hypervisor`] if any Landlock syscall fails.
    pub fn restrict_thread_landlock_abi3(root_fd: RawFd, read_only: bool) -> Result<()> {
        // SAFETY: `prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)` applies to the current thread.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(VmmError::Io(std::io::Error::last_os_error()));
        }
        let attr = LandlockRulesetAttr {
            handled_access_fs: LANDLOCK_ALL_HANDLED_ABI3,
        };
        // SAFETY: Valid `LandlockRulesetAttr` passed to `SYS_landlock_create_ruleset`.
        let ruleset_rc = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &raw const attr,
                size_of::<LandlockRulesetAttr>(),
                0u32,
            )
        };
        if ruleset_rc < 0 {
            return Err(VmmError::Hypervisor(format!(
                "landlock_create_ruleset (ABI 3 required): {}",
                std::io::Error::last_os_error()
            )));
        }
        let ruleset_fd = RawFd::try_from(ruleset_rc)
            .map_err(|_| VmmError::Hypervisor("landlock ruleset fd out of range".into()))?;
        // SAFETY: `ruleset_fd` is a freshly created Landlock ruleset fd.
        let ruleset = unsafe { OwnedFd::from_raw_fd(ruleset_fd) };

        let path_rule = LandlockPathBeneathAttr {
            allowed_access: if read_only {
                LANDLOCK_RO_RIGHTS
            } else {
                LANDLOCK_RW_RIGHTS
            },
            parent_fd: root_fd,
        };
        // SAFETY: Valid `LandlockPathBeneathAttr` passed to `SYS_landlock_add_rule`.
        let add_rc = unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset.as_raw_fd(),
                LANDLOCK_RULE_PATH_BENEATH,
                &raw const path_rule,
                0u32,
            )
        };
        if add_rc < 0 {
            return Err(VmmError::Hypervisor(format!(
                "landlock_add_rule: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: Applies the validated Landlock ruleset to the current thread only.
        let restrict_rc =
            unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0u32) };
        if restrict_rc < 0 {
            return Err(VmmError::Hypervisor(format!(
                "landlock_restrict_self: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub use linux::{
    file_identity, file_identity_from_statx, open_pinned_root, openat2_beneath,
    restrict_thread_landlock_abi3, statx_fd,
};

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};

    #[test]
    fn openat2_beneath_blocks_symlink_and_parent_escape() {
        let raw_dir =
            std::env::temp_dir().join(format!("kumoba-fs-confine-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&raw_dir);
        std::fs::create_dir_all(&raw_dir).unwrap();
        let root = std::fs::canonicalize(&raw_dir).unwrap();
        let share = root.join("share");
        std::fs::create_dir(&share).unwrap();
        std::fs::write(share.join("ok.txt"), b"hello").unwrap();
        std::fs::write(root.join("secret.txt"), b"secret").unwrap();
        symlink(root.join("secret.txt"), share.join("escape")).unwrap();

        let meta = std::fs::symlink_metadata(&share).unwrap();
        let created = meta
            .created()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let id = MountIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
            born: created.as_secs(),
            nanos: created.subsec_nanos(),
        };
        let root_fd = open_pinned_root(&share, &id).unwrap();

        // Legitimate file inside share succeeds.
        let ok = openat2_beneath(root_fd.as_raw_fd(), c"ok.txt", libc::O_RDONLY as u64, 0);
        assert!(ok.is_ok());

        // Symlink escape and `..` traversal are both rejected by the kernel.
        assert!(openat2_beneath(root_fd.as_raw_fd(), c"escape", libc::O_RDONLY as u64, 0).is_err());
        assert!(
            openat2_beneath(
                root_fd.as_raw_fd(),
                c"../secret.txt",
                libc::O_RDONLY as u64,
                0
            )
            .is_err()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
