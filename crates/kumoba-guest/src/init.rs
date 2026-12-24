//! Minimal PID 1 bootstrap for Linux guests booted directly on `/dev/vda`
//! without `libkrun_init`.
//!
//! When booted under `libkrun`, `libkrun_init` already occupies PID 1 and runs
//! `kumoba-guest` as a child process, so `maybe_bootstrap_pid1` is a no-op.
//! When booted directly by `kumoba-vmm` (`init=/usr/local/bin/kumoba-guest`),
//! PID 1 mounts pseudo-filesystems, brings up loopback (`lo`), reads optional
//! boot flags from `/proc/cmdline`, forks the agent process (PID 2) while
//! single-threaded, reaps orphaned descendants, and powers off cleanly once the
//! agent exits.

use std::{
    ffi::CString,
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::Path,
};

/// Must be called from `main()` while strictly single-threaded, before creating
/// any Tokio runtime.
///
/// - If the current process is not PID 1, returns immediately.
/// - If the current process is PID 1, sets up the guest environment, forks the
///   agent child, and supervises it in PID 1 until poweroff (never returning in
///   the parent). Returns `Ok(())` in the forked agent child.
pub(crate) fn maybe_bootstrap_pid1() -> io::Result<()> {
    if std::process::id() != 1 {
        return Ok(());
    }
    setup_mounts()?;
    setup_loopback()?;
    apply_boot_environment();

    // SAFETY: Called before starting the Tokio runtime, while this process has
    // only a single thread.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        return Ok(());
    }
    supervise_and_poweroff(pid)
}

fn setup_mounts() -> io::Result<()> {
    let mounts: &[(&str, &str, &str, libc::c_ulong, Option<&str>)] = &[
        (
            "proc",
            "/proc",
            "proc",
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            None,
        ),
        (
            "sysfs",
            "/sys",
            "sysfs",
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            None,
        ),
        ("devtmpfs", "/dev", "devtmpfs", libc::MS_NOSUID, None),
        (
            "devpts",
            "/dev/pts",
            "devpts",
            libc::MS_NOSUID | libc::MS_NOEXEC,
            Some("gid=5,mode=620,ptmxmode=0666"),
        ),
        (
            "tmpfs",
            "/dev/shm",
            "tmpfs",
            libc::MS_NOSUID | libc::MS_NODEV,
            None,
        ),
        (
            "tmpfs",
            "/run",
            "tmpfs",
            libc::MS_NOSUID | libc::MS_NODEV,
            Some("mode=0755"),
        ),
    ];
    for &(source, target, fstype, flags, data) in mounts {
        mount_if_needed(source, target, fstype, flags, data)?;
    }
    Ok(())
}

fn mount_if_needed(
    source: &str,
    target: &str,
    fstype: &str,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> io::Result<()> {
    let path = Path::new(target);
    if !path.exists() {
        std::fs::create_dir_all(path)?;
    }
    if is_mountpoint(path)? {
        return Ok(());
    }
    let c_source = CString::new(source).map_err(io::Error::other)?;
    let c_target = CString::new(target).map_err(io::Error::other)?;
    let c_fstype = CString::new(fstype).map_err(io::Error::other)?;
    let c_data = data
        .map(CString::new)
        .transpose()
        .map_err(io::Error::other)?;
    let data_ptr = c_data
        .as_ref()
        .map_or(std::ptr::null(), |s| s.as_ptr().cast::<libc::c_void>());
    // SAFETY: All CString pointers remain valid for the duration of `mount`.
    let rc = unsafe {
        libc::mount(
            c_source.as_ptr(),
            c_target.as_ptr(),
            c_fstype.as_ptr(),
            flags,
            data_ptr,
        )
    };
    if rc < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EBUSY) {
            return Ok(());
        }
        return Err(io::Error::new(
            error.kind(),
            format!("mount {fstype} on {target}: {error}"),
        ));
    }
    Ok(())
}

fn is_mountpoint(path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let Some(parent) = path.parent() else {
        return Ok(true);
    };
    let target_meta = std::fs::metadata(path)?;
    let parent_meta = std::fs::metadata(parent)?;
    Ok(target_meta.dev() != parent_meta.dev() || target_meta.ino() == parent_meta.ino())
}

fn setup_loopback() -> io::Result<()> {
    // SAFETY: Standard AF_INET/SOCK_DGRAM socket for interface ioctls.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a valid newly opened socket descriptor.
    let sock = unsafe { OwnedFd::from_raw_fd(fd) };

    // SAFETY: `libc::ifreq` is a C union/struct of plain byte and integer fields where all-zero bytes are valid.
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    ifr.ifr_name[0] = libc::c_char::try_from(b'l').map_err(io::Error::other)?;
    ifr.ifr_name[1] = libc::c_char::try_from(b'o').map_err(io::Error::other)?;
    let af_inet = libc::sa_family_t::try_from(libc::AF_INET).map_err(io::Error::other)?;

    // Assign 127.0.0.1
    // SAFETY: `libc::sockaddr_in` is a C struct of integer fields where all-zero bytes are valid.
    let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    addr.sin_family = af_inet;
    addr.sin_addr = libc::in_addr {
        s_addr: u32::from_be_bytes([127, 0, 0, 1]).to_be(),
    };
    // SAFETY: `sockaddr_in` fits inside `ifr.ifr_ifru.ifru_addr` (`sockaddr`).
    unsafe {
        std::ptr::copy_nonoverlapping(
            std::ptr::from_ref(&addr).cast::<u8>(),
            std::ptr::from_mut(&mut ifr.ifr_ifru.ifru_addr).cast::<u8>(),
            size_of::<libc::sockaddr_in>(),
        );
    }
    let set_addr_req = ioctl_request(libc::SIOCSIFADDR)?;
    let set_mask_req = ioctl_request(libc::SIOCSIFNETMASK)?;
    let get_flags_req = ioctl_request(libc::SIOCGIFFLAGS)?;
    let set_flags_req = ioctl_request(libc::SIOCSIFFLAGS)?;

    // Ignore EEXIST if the kernel already configured 127.0.0.1 on lo.
    // SAFETY: Valid ioctl on AF_INET socket with initialized `ifreq`.
    if unsafe { libc::ioctl(sock.as_raw_fd(), set_addr_req, &ifr) } < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EEXIST) {
            return Err(io::Error::new(
                error.kind(),
                format!("configure lo address: {error}"),
            ));
        }
    }

    // Assign 255.0.0.0 netmask
    // SAFETY: `libc::sockaddr_in` is a C struct of integer fields where all-zero bytes are valid.
    let mut mask: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    mask.sin_family = af_inet;
    mask.sin_addr = libc::in_addr {
        s_addr: u32::from_be_bytes([255, 0, 0, 0]).to_be(),
    };
    // SAFETY: `sockaddr_in` fits inside `ifr.ifr_ifru.ifru_netmask`.
    unsafe {
        std::ptr::copy_nonoverlapping(
            std::ptr::from_ref(&mask).cast::<u8>(),
            std::ptr::from_mut(&mut ifr.ifr_ifru.ifru_netmask).cast::<u8>(),
            size_of::<libc::sockaddr_in>(),
        );
    }
    // SAFETY: Valid ioctl on AF_INET socket with initialized `ifreq`.
    if unsafe { libc::ioctl(sock.as_raw_fd(), set_mask_req, &ifr) } < 0 {
        return Err(io::Error::last_os_error());
    }

    // Bring lo UP
    // SAFETY: Valid ioctl on AF_INET socket.
    if unsafe { libc::ioctl(sock.as_raw_fd(), get_flags_req, &mut ifr) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let up_flags =
        libc::c_short::try_from(libc::IFF_UP | libc::IFF_RUNNING).map_err(io::Error::other)?;
    // SAFETY: `ifru_flags` is active after `SIOCGIFFLAGS`.
    unsafe {
        ifr.ifr_ifru.ifru_flags |= up_flags;
        if libc::ioctl(sock.as_raw_fd(), set_flags_req, &ifr) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn apply_boot_environment() {
    let image_env = crate::image_env::load();
    if std::env::var_os("PATH").is_none_or(|v| v.is_empty()) {
        let path = image_env
            .get("PATH")
            .map_or(crate::image_env::DEFAULT_PATH, String::as_str);
        // SAFETY: Called while PID 1 is strictly single-threaded before fork.
        unsafe {
            std::env::set_var("PATH", path);
        }
    }
    if std::env::var_os("KUMOBA_EGRESS").is_none()
        && let Ok(cmdline) = std::fs::read("/proc/cmdline")
        && crate::cmdline::has_egress_flag(&cmdline)
    {
        // SAFETY: Called while PID 1 is strictly single-threaded before fork.
        unsafe {
            std::env::set_var("KUMOBA_EGRESS", "1");
        }
    }
}

fn supervise_and_poweroff(agent_pid: libc::pid_t) -> ! {
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: Blocking waitpid for any child/reparented orphan process.
        let reaped = unsafe { libc::waitpid(-1, &raw mut status, 0) };
        if reaped == agent_pid {
            break;
        }
        if reaped < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if err.raw_os_error() == Some(libc::ECHILD) {
                break;
            }
        }
    }
    // SAFETY: Flush filesystems and power off the VM cleanly as PID 1.
    unsafe {
        libc::sync();
        libc::reboot(libc::LINUX_REBOOT_CMD_POWER_OFF);
        libc::_exit(0);
    }
}

#[cfg(target_env = "musl")]
fn ioctl_request(request: libc::c_ulong) -> io::Result<libc::Ioctl> {
    libc::Ioctl::try_from(request).map_err(io::Error::other)
}

#[cfg(not(target_env = "musl"))]
#[allow(clippy::unnecessary_wraps)]
fn ioctl_request(request: libc::c_ulong) -> io::Result<libc::Ioctl> {
    Ok(request)
}
