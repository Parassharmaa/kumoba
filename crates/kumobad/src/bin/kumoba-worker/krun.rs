//! libkrun 2.0 and libkrun_init 0.1, from include/libkrun{,_init}.h.
//! The VMM takes ownership of attached devices. Its overlay borrows the init
//! config until process exit, so the one-shot worker retains both libraries.
use super::{Failure, serve};
use kumoba_protocol::{AGENT_PORT, DiskFormat, EGRESS_PORT, WorkerConfig};
use libloading::Library;
use std::{
    ffi::c_void,
    fs::OpenOptions,
    io::{BufRead, Write},
    os::{fd::AsRawFd, unix::ffi::OsStrExt},
    path::Path,
    ptr,
};

type Handle = *mut c_void;
type ErrorOut = *mut Handle;
type Status = u64;

// KrunStr, KrunBytes and Unix KrunPath have the same pointer/length ABI.
// A null pointer denotes None, distinct from a present zero-length value.
#[derive(Clone, Copy)]
#[repr(C)]
struct Slice {
    data: *const u8,
    len: usize,
}
impl Slice {
    const NONE: Self = Self {
        data: ptr::null(),
        len: 0,
    };
    fn bytes(value: &[u8]) -> Self {
        Self {
            data: value.as_ptr(),
            len: value.len(),
        }
    }
    fn path(path: &Path) -> Self {
        Self::bytes(path.as_os_str().as_bytes())
    }
}

// Keep all signatures together so a missing symbol fails before VM creation.
macro_rules! bindings {
    ($name:ident { $($symbol:ident($($arg:ty),*) $(-> $ret:ty)?;)* }) => {
        struct $name { $($symbol: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)* }
        impl $name {
            fn load(lib: &Library) -> Result<Self, Failure> {
                Ok(Self { $($symbol: unsafe { *lib.get(stringify!($symbol).as_bytes())? },)* })
            }
        }
    };
}
bindings!(Init {
    krun_init_config_builder() -> Handle;
    krun_init_builder_arg(Handle, Slice);
    krun_init_builder_env_var(Handle, Slice);
    krun_init_builder_workdir(Handle, Slice);
    krun_init_builder_root_disk_remount(Handle, Slice, Slice, Slice);
    krun_init_builder_build(Handle) -> Handle;
    krun_init_config_apply(Handle, Handle, Handle, ErrorOut) -> Status;
    krun_init_error_destroy(Handle);
});
bindings!(Krun {
    krun_init_log(i32, u32, u32, u32, ErrorOut) -> Status;
    krun_error_destroy(Handle);
    krun_error_result(Handle) -> Status;
    krun_payload_load_krunfw(ErrorOut) -> Handle;
    krun_fs_overlay_new() -> Handle;
    krun_fs_overlay_add_dir(Handle, Slice, u32, ErrorOut) -> Status;
    krun_fs_device_new_null(Slice, ErrorOut) -> Handle;
    krun_fs_device_set_overlay(Handle, Handle);
    krun_fs_device_new(Slice, Slice, ErrorOut) -> Handle;
    krun_fs_device_new_read_only(Slice, Slice, ErrorOut) -> Handle;
    krun_mmio_device_manager_new() -> Handle;
    krun_device_manager_add(Handle, Handle);
    krun_block_device_new(Slice, Slice, u32, ErrorOut) -> Handle;
    krun_block_device_set_sync_mode(Handle, u32);
    krun_console_device_builder() -> Handle;
    krun_console_builder_add_default_console(Handle, i32, i32, i32, ErrorOut) -> Status;
    krun_console_builder_build(Handle, ErrorOut) -> Handle;
    krun_balloon_device_new(ErrorOut) -> Handle;
    krun_rng_device_new(ErrorOut) -> Handle;
    krun_vsock_device_new(u64, u32, ErrorOut) -> Handle;
    krun_vsock_device_add_unix_port(Handle, u32, Slice, bool);
    krun_vmm_builder_new() -> Handle;
    krun_vmm_builder_vcpus(Handle, u8, ErrorOut) -> Status;
    krun_vmm_builder_acpi(Handle, bool, ErrorOut) -> Status;
    krun_vmm_builder_ram_mib(Handle, u32, ErrorOut) -> Status;
    krun_vmm_builder_payload(Handle, Handle);
    krun_vmm_builder_devices(Handle, Handle);
    krun_vmm_builder_build(Handle, ErrorOut) -> Handle;
    krun_vmm_handle(Handle, ErrorOut) -> Handle;
    krun_vmm_run_and_exit(Handle, ErrorOut) -> Status;
});
bindings!(Shares {
    krun_fs_device_confine(Handle, u64, u64, u64, u32, ErrorOut) -> Status;
    krun_vmm_builder_restore_barrier(Handle);
});
bindings!(Control {
    krun_vmm_builder_restore_from(Handle, Slice);
    krun_vmm_handle_pause_sync(Handle, ErrorOut) -> Status;
    krun_vmm_handle_resume_sync(Handle, ErrorOut) -> Status;
    krun_vmm_handle_snapshot(Handle, Slice, ErrorOut) -> Status;
    krun_error_destroy(Handle);
});

fn status(
    call: &str,
    result: Status,
    error: Handle,
    destroy: unsafe extern "C" fn(Handle),
) -> Result<(), String> {
    if !error.is_null() {
        unsafe { destroy(error) };
    }
    if result == 0 && error.is_null() {
        Ok(())
    } else {
        Err(format!("{call}: libkrun result {result:#x}"))
    }
}

impl Control {
    fn run(&self, handle: Handle, line: &str) -> Result<(), String> {
        let mut error = ptr::null_mut();
        let result = unsafe {
            match line.split_once(' ') {
                None if line == "pause" => {
                    (self.krun_vmm_handle_pause_sync)(handle, &raw mut error)
                }
                None if line == "resume" => {
                    (self.krun_vmm_handle_resume_sync)(handle, &raw mut error)
                }
                Some(("snapshot", dir)) => (self.krun_vmm_handle_snapshot)(
                    handle,
                    Slice::bytes(dir.as_bytes()),
                    &raw mut error,
                ),
                _ => return Err(format!("unknown command {line:?}")),
            }
        };
        status(line, result, error, self.krun_error_destroy)
    }
}

#[cfg(target_arch = "aarch64")]
fn commit_restore() -> Result<(), Failure> {
    writeln!(std::io::stdout(), "{}", kumoba_protocol::RESTORE_READY)?;
    std::io::stdout().flush()?;
    let mut command = String::new();
    std::io::stdin().lock().read_line(&mut command)?;
    if command != kumoba_protocol::COMMIT_RESTORE {
        return Err("restore cancelled before VM start".into());
    }
    Ok(())
}

pub fn run(config: &WorkerConfig, library: Library) -> Result<(), Failure> {
    let init_path = config
        .library
        .with_file_name(kumoba_protocol::KRUN_INIT_LIBRARY);
    let init_library = unsafe { Library::new(&init_path) }
        .map_err(|e| format!("libkrun 2 requires {}: {e}", init_path.display()))?;
    let init = Init::load(&init_library)?;
    let k = Krun::load(&library)?;
    let control = Control::load(&library).ok();
    // Older libraries also export the four control symbols on ARM, but
    // cannot restore a parked VM. They remain usable for ordinary boots.
    #[cfg(target_arch = "aarch64")]
    let control = control.filter(|_| unsafe {
        library
            .get::<unsafe extern "C" fn()>(b"krun_kumoba_arm_parked_restore_v2")
            .is_ok()
    });
    if !config.mounts.is_empty() {
        super::confinement::apply(config)?;
    }
    let shares = if cfg!(target_os = "linux") && !config.mounts.is_empty() {
        Some(Shares::load(&library)?)
    } else {
        None
    };
    let console = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&config.console)?;
    let fd = console.as_raw_fd();
    macro_rules! create {
        ($name:ident $(, $value:expr)*) => {{
            let mut error = ptr::null_mut();
            let handle = (k.$name)($($value,)* &raw mut error);
            if !error.is_null() {
                status(stringify!($name), (k.krun_error_result)(error), error, k.krun_error_destroy)?;
            }
            if handle.is_null() {
                return Err(format!("{} returned a null handle", stringify!($name)).into());
            }
            handle
        }};
    }
    macro_rules! check {
        ($name:ident $(, $value:expr)*) => {{
            let mut error = ptr::null_mut();
            let code = (k.$name)($($value,)* &raw mut error);
            status(stringify!($name), code, error, k.krun_error_destroy)?;
        }};
    }
    unsafe {
        check!(krun_init_log, -1, 1, 2, 1);
        let payload = create!(krun_payload_load_krunfw);
        let overlay = (k.krun_fs_overlay_new)();
        for dir in ["dev", "proc", "sys", "newroot"] {
            check!(
                krun_fs_overlay_add_dir,
                overlay,
                Slice::bytes(dir.as_bytes()),
                0o040755
            );
        }
        let builder = (init.krun_init_config_builder)();
        (init.krun_init_builder_arg)(builder, Slice::bytes(b"/usr/local/bin/kumoba-guest"));
        (init.krun_init_builder_env_var)(
            builder,
            Slice::bytes(b"PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"),
        );
        if config.egress_socket.is_some() {
            (init.krun_init_builder_env_var)(builder, Slice::bytes(b"KUMOBA_EGRESS=1"));
        }
        (init.krun_init_builder_workdir)(builder, Slice::bytes(b"/"));
        (init.krun_init_builder_root_disk_remount)(
            builder,
            Slice::bytes(b"/dev/vda"),
            Slice::bytes(b"ext4"),
            Slice::NONE,
        );
        let guest = (init.krun_init_builder_build)(builder);
        let mut error = ptr::null_mut();
        let result = (init.krun_init_config_apply)(guest, overlay, payload, &raw mut error);
        status("apply init", result, error, init.krun_init_error_destroy)?;

        let devices = (k.krun_mmio_device_manager_new)();
        let add = k.krun_device_manager_add;
        let root = create!(krun_fs_device_new_null, Slice::bytes(b"/dev/root"));
        (k.krun_fs_device_set_overlay)(root, overlay);
        add(devices, root);
        let cb = (k.krun_console_device_builder)();
        // The worker owns stdin/stdout for synchronous VM control.
        check!(krun_console_builder_add_default_console, cb, -1, fd, fd);
        add(devices, create!(krun_console_builder_build, cb));
        add(devices, create!(krun_balloon_device_new));
        add(devices, create!(krun_rng_device_new));
        let format = match config.disk_format {
            DiskFormat::Raw => 0,
            DiskFormat::Qcow2 { .. } => 1,
        };
        let disk = create!(
            krun_block_device_new,
            Slice::bytes(b"root"),
            Slice::path(&config.disk),
            format
        );
        (k.krun_block_device_set_sync_mode)(disk, 2); // KRUN_SYNC_MODE_FULL
        add(devices, disk);
        for (index, share) in config.mounts.iter().enumerate() {
            let tag = format!("kumoba-{index}");
            let tag = Slice::bytes(tag.as_bytes());
            let path = Slice::path(&share.source);
            let fs = if share.read_only {
                create!(krun_fs_device_new_read_only, tag, path)
            } else {
                create!(krun_fs_device_new, tag, path)
            };
            if let Some(shares) = &shares {
                let id = &config.mount_ids[index];
                let mut error = ptr::null_mut();
                let result = (shares.krun_fs_device_confine)(
                    fs,
                    id.dev,
                    id.ino,
                    id.born,
                    id.nanos,
                    &raw mut error,
                );
                status("confine host folder", result, error, k.krun_error_destroy)?;
            }
            add(devices, fs);
        }
        // Guest CID 3. No TSI flags, NIC or implicit host networking.
        let vsock = create!(krun_vsock_device_new, 3, 0);
        (k.krun_vsock_device_add_unix_port)(vsock, AGENT_PORT, Slice::path(&config.socket), true);
        if let Some(path) = &config.egress_socket {
            (k.krun_vsock_device_add_unix_port)(vsock, EGRESS_PORT, Slice::path(path), false);
        }
        add(devices, vsock);

        let vm = (k.krun_vmm_builder_new)();
        check!(krun_vmm_builder_vcpus, vm, config.vcpus);
        // VMGenID needs ACPI from the first boot, including mounted guests.
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            check!(krun_vmm_builder_acpi, vm, true);
        }
        check!(krun_vmm_builder_ram_mib, vm, config.memory_mib);
        (k.krun_vmm_builder_payload)(vm, payload);
        (k.krun_vmm_builder_devices)(vm, devices);
        let mut check_only = false;
        if let Some(directory) = &config.restore {
            let c = control
                .as_ref()
                .ok_or("restore requires Kumoba's patched libkrun")?;
            if cfg!(target_arch = "aarch64") {
                // ARM commits only after construction of the parked VM.
                if !config.mounts.is_empty() {
                    return Err("ARM cannot restore host folders".into());
                }
            } else if let Some(shares) = &shares {
                // Defer the same handshake until all host handles are pinned,
                // before the VMM resumes any device queue or starts a vCPU.
                (shares.krun_vmm_builder_restore_barrier)(vm);
            } else {
                // Until the host durably consumes its snapshot, no VM may use the disk.
                writeln!(std::io::stdout(), "{}", kumoba_protocol::RESTORE_READY)?;
                std::io::stdout().flush()?;
                let mut command = String::new();
                std::io::stdin().lock().read_line(&mut command)?;
                match command.as_str() {
                    kumoba_protocol::CHECK_RESTORE => {
                        // Resolve before entering build: older libraries must never
                        // accidentally execute the checkpoint during validation.
                        let check =
                            library.get::<unsafe extern "C" fn()>(b"kumoba_check_restore_v2")?;
                        check();
                        check_only = true;
                    }
                    kumoba_protocol::COMMIT_RESTORE => {}
                    _ => return Err("restore cancelled before VM start".into()),
                }
            }
            (c.krun_vmm_builder_restore_from)(vm, Slice::path(directory));
        }
        let vmm = create!(krun_vmm_builder_build, vm);
        if check_only {
            writeln!(std::io::stdout(), "{}", kumoba_protocol::RESTORE_VALID)?;
            std::io::stdout().flush()?;
            std::process::exit(0);
        }
        // VmmHandle is Send. Transfer its opaque address to the sole control thread.
        let handle = create!(krun_vmm_handle, vmm) as usize;
        // ARM validates the kernel GIC, registers, timer and devices while
        // parked. A rejected snapshot remains available to retry.
        #[cfg(target_arch = "aarch64")]
        if config.restore.is_some() {
            commit_restore()?;
        }
        std::thread::spawn(move || {
            let _library = library;
            serve(|line| {
                control
                    .as_ref()
                    .ok_or("memory operations require Kumoba's patched libkrun")?
                    .run(handle as Handle, line)
            })
        });
        check!(krun_vmm_run_and_exit, vmm);
    }
    Err("libkrun returned without running a guest".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn success(_: Handle, _: ErrorOut) -> Status {
        0
    }
    unsafe extern "C" fn fail(_: Handle, _: ErrorOut) -> Status {
        1 << 32
    }
    unsafe extern "C" fn snapshot(_: Handle, dir: Slice, _: ErrorOut) -> Status {
        let bytes = unsafe { std::slice::from_raw_parts(dir.data, dir.len) };
        u64::from(bytes != b"/a path/memory")
    }
    unsafe extern "C" fn restore(_: Handle, _: Slice) {}
    unsafe extern "C" fn destroy(_: Handle) {}

    #[test]
    fn control_waits_for_the_result_and_preserves_the_snapshot_path() {
        let control = Control {
            krun_vmm_builder_restore_from: restore,
            krun_vmm_handle_pause_sync: success,
            krun_vmm_handle_resume_sync: fail,
            krun_vmm_handle_snapshot: snapshot,
            krun_error_destroy: destroy,
        };
        let handle = ptr::null_mut();
        control.run(handle, "pause").unwrap();
        control.run(handle, "snapshot /a path/memory").unwrap();
        assert!(
            control
                .run(handle, "resume")
                .unwrap_err()
                .contains("0x100000000")
        );
        assert!(control.run(handle, "snapshot").is_err());
    }
}
