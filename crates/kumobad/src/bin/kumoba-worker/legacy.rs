use super::{Failure, serve};
use kumoba_protocol::{AGENT_PORT, DiskFormat, EGRESS_PORT, WorkerConfig};
use libloading::Library;
use std::{
    ffi::{CString, c_char},
    os::unix::ffi::OsStrExt,
};

const UNSUPPORTED: &str = "memory operations require Kumoba's patched libkrun 2";

fn reject_control(_: &str) -> Result<(), String> {
    Err(UNSUPPORTED.into())
}

fn check(call: &str, result: i32) -> Result<u32, Failure> {
    u32::try_from(result)
        .map_err(|_| format!("{call}: {}", std::io::Error::from_raw_os_error(-result)).into())
}

pub fn run(config: &WorkerConfig, library: Library) -> Result<(), Failure> {
    // Legacy krun_start_enter cannot build a parked VM. Never open the
    // disk, configure a restore path or acknowledge PREPARE_RESTORE here.
    if config.restore.is_some() {
        return Err(UNSUPPORTED.into());
    }
    if !config.mounts.is_empty() {
        super::confinement::apply(config)?;
    }
    let disk = CString::new(config.disk.as_os_str().as_bytes())?;
    let socket = CString::new(config.socket.as_os_str().as_bytes())?;
    let console = CString::new(config.console.as_os_str().as_bytes())?;
    unsafe {
        let log =
            library.get::<unsafe extern "C" fn(i32, u32, u32, u32) -> i32>(b"krun_init_log\0")?;
        check("log", log(-1, 1, 2, 1))?;
        let create = library.get::<unsafe extern "C" fn() -> i32>(b"krun_create_ctx\0")?;
        let ctx = check("create", create())?;
        let vm =
            library.get::<unsafe extern "C" fn(u32, u8, u32) -> i32>(b"krun_set_vm_config\0")?;
        check("resources", vm(ctx, config.vcpus, config.memory_mib))?;
        let disk_fn = library.get::<unsafe extern "C" fn(
            u32,
            *const c_char,
            *const c_char,
            u32,
            bool,
            bool,
            u32,
        ) -> i32>(b"krun_add_disk3\0")?;
        let format = match config.disk_format {
            DiskFormat::Raw => 0,
            DiskFormat::Qcow2 { .. } => 1,
        };
        check(
            "disk",
            disk_fn(
                ctx,
                c"root".as_ptr(),
                disk.as_ptr(),
                format,
                false,
                false,
                2,
            ),
        )?;
        let root = library.get::<unsafe extern "C" fn(
            u32,
            *const c_char,
            *const c_char,
            *const c_char,
        ) -> i32>(b"krun_set_root_disk_remount\0")?;
        check(
            "root",
            root(
                ctx,
                c"/dev/vda".as_ptr(),
                c"ext4".as_ptr(),
                std::ptr::null(),
            ),
        )?;
        if !config.mounts.is_empty() {
            let mount = library.get::<unsafe extern "C" fn(
                u32,
                *const c_char,
                *const c_char,
                u64,
                bool,
            ) -> i32>(b"krun_add_virtiofs3\0")?;
            for (index, share) in config.mounts.iter().enumerate() {
                let tag = CString::new(format!("kumoba-{index}"))?;
                let path = CString::new(share.source.as_os_str().as_bytes())?;
                check(
                    "host mount",
                    mount(ctx, tag.as_ptr(), path.as_ptr(), 0, share.read_only),
                )?;
            }
        }
        let disable =
            library.get::<unsafe extern "C" fn(u32) -> i32>(b"krun_disable_implicit_vsock\0")?;
        check("disable implicit networking", disable(ctx))?;
        let vsock = library.get::<unsafe extern "C" fn(u32, u32) -> i32>(b"krun_add_vsock\0")?;
        check("vsock without TSI", vsock(ctx, 0))?;
        let mapping = library.get::<unsafe extern "C" fn(u32, u32, *const c_char, bool) -> i32>(
            b"krun_add_vsock_port2\0",
        )?;
        check(
            "agent mapping",
            mapping(ctx, AGENT_PORT, socket.as_ptr(), true),
        )?;
        if let Some(path) = &config.egress_socket {
            let path = CString::new(path.as_os_str().as_bytes())?;
            check(
                "egress mapping",
                mapping(ctx, EGRESS_PORT, path.as_ptr(), false),
            )?;
        }
        let output = library
            .get::<unsafe extern "C" fn(u32, *const c_char) -> i32>(b"krun_set_console_output\0")?;
        check("console", output(ctx, console.as_ptr()))?;
        let workdir = library
            .get::<unsafe extern "C" fn(u32, *const c_char) -> i32>(b"krun_set_workdir\0")?;
        check("workdir", workdir(ctx, c"/".as_ptr()))?;
        let exec = library.get::<unsafe extern "C" fn(
            u32,
            *const c_char,
            *const *const c_char,
            *const *const c_char,
        ) -> i32>(b"krun_set_exec\0")?;
        let argv = [std::ptr::null()];
        let mut env = vec![c"PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin".as_ptr()];
        if config.egress_socket.is_some() {
            env.push(c"KUMOBA_EGRESS=1".as_ptr());
        }
        env.push(std::ptr::null());
        check(
            "exec",
            exec(
                ctx,
                c"/usr/local/bin/kumoba-guest".as_ptr(),
                argv.as_ptr(),
                env.as_ptr(),
            ),
        )?;
        let start = library.get::<unsafe extern "C" fn(u32) -> i32>(b"krun_start_enter\0")?;
        std::thread::spawn(|| serve(reject_control));
        check("start", start(ctx))?;
    }
    Err("libkrun returned without running a guest".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_rejects_control_and_restore_before_symbol_lookup() {
        for command in ["pause", "resume", "snapshot /tmp/checkpoint"] {
            assert_eq!(reject_control(command).unwrap_err(), UNSUPPORTED);
        }
        let config: WorkerConfig = serde_json::from_value(serde_json::json!({
            "version": kumoba_protocol::VERSION,
            "library":"renamed.dylib","firmware":"fw","socket":"socket","disk":"disk",
            "console":"console","vcpus":2,"memory_mib":512,"lock_fd":3,"restore":"saved"
        }))
        .unwrap();
        let library = libloading::os::unix::Library::this().into();
        assert_eq!(run(&config, library).unwrap_err().to_string(), UNSUPPORTED);
    }
}
