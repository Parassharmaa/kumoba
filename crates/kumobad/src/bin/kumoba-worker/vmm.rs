//! Native `kumoba-vmm` worker backend selected via `KUMOBAD_VMM=kumoba`.

use super::Failure;
use kumoba_protocol::WorkerConfig;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn run(config: &WorkerConfig) -> Result<(), Failure> {
    use kumoba_vmm::{
        ControlCommand, VmmError,
        backend::kvm_x86_64::{RestoreDecision, run_x86_64_controlled},
    };
    use std::io::{BufRead, Write};
    use std::path::PathBuf;

    if !config.mounts.is_empty() {
        super::confinement::apply(config)?;
    }

    let vmm_config = kumoba_vmm::VmmConfig {
        kernel: config.firmware.clone(),
        disk: config.disk.clone(),
        disk_format: config.disk_format.clone(),
        agent_socket: config.socket.clone(),
        egress_socket: config.egress_socket.clone(),
        console: config.console.clone(),
        vcpus: config.vcpus,
        memory_mib: config.memory_mib,
        mounts: config.mounts.clone(),
        mount_ids: config.mount_ids.clone(),
        restore: config.restore.clone(),
    };

    let check_only = run_x86_64_controlled(
        &vmm_config,
        || {
            writeln!(std::io::stdout(), "{}", kumoba_protocol::RESTORE_READY)?;
            std::io::stdout().flush()?;
            let mut command = String::new();
            std::io::stdin().lock().read_line(&mut command)?;
            match command.as_str() {
                kumoba_protocol::CHECK_RESTORE => Ok(RestoreDecision::CheckOnly),
                kumoba_protocol::COMMIT_RESTORE => Ok(RestoreDecision::Commit),
                _ => Err(VmmError::InvalidConfig(
                    "restore cancelled before VM start".into(),
                )),
            }
        },
        |handle| {
            std::thread::spawn(move || {
                super::serve(move |line| {
                    let cmd = match line.split_once(' ') {
                        None if line == "pause" => ControlCommand::Pause,
                        None if line == "resume" => ControlCommand::Resume,
                        Some(("snapshot", dir)) if !dir.is_empty() => {
                            ControlCommand::Snapshot(PathBuf::from(dir))
                        }
                        _ => return Err(format!("unknown command {line:?}")),
                    };
                    handle.handle_command(cmd).map_err(|e| e.to_string())
                })
            });
        },
    )?;

    if check_only {
        writeln!(std::io::stdout(), "{}", kumoba_protocol::RESTORE_VALID)?;
        std::io::stdout().flush()?;
        std::process::exit(0);
    }
    Ok(())
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub fn run(_config: &WorkerConfig) -> Result<(), Failure> {
    Err("KUMOBAD_VMM=kumoba is currently implemented for Linux x86_64; ARM64/HVF land in Phases 3–4".into())
}
