//! In-tree `kumoba-vmm` worker backend.

use super::Failure;
use kumoba_protocol::WorkerConfig;

#[cfg(any(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "macos", target_arch = "aarch64")
))]
fn parse_control_command(line: &str) -> Result<kumoba_vmm::ControlCommand, String> {
    use kumoba_vmm::ControlCommand;
    use std::path::PathBuf;
    match line.split_once(' ') {
        None if line == "pause" => Ok(ControlCommand::Pause),
        None if line == "resume" => Ok(ControlCommand::Resume),
        Some(("snapshot", dir)) if !dir.is_empty() => {
            Ok(ControlCommand::Snapshot(PathBuf::from(dir)))
        }
        Some(("snapshot-nosync", dir)) if !dir.is_empty() => {
            Ok(ControlCommand::SnapshotEphemeral(PathBuf::from(dir)))
        }
        Some(("balloon", mib)) => mib
            .parse::<u32>()
            .map(ControlCommand::Balloon)
            .map_err(|_| format!("invalid balloon target {mib:?}")),
        _ => Err(format!("unknown command {line:?}")),
    }
}

#[cfg(any(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "macos", target_arch = "aarch64")
))]
fn build_vmm_config(config: &WorkerConfig) -> kumoba_vmm::VmmConfig {
    kumoba_vmm::VmmConfig {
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
    }
}

#[cfg(any(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "macos", target_arch = "aarch64")
))]
fn wait_restore_command() -> Result<String, kumoba_vmm::VmmError> {
    use std::io::{BufRead, Write};
    writeln!(std::io::stdout(), "{}", kumoba_protocol::RESTORE_READY)?;
    std::io::stdout().flush()?;
    let mut command = String::new();
    std::io::stdin().lock().read_line(&mut command)?;
    Ok(command)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn run(config: &WorkerConfig) -> Result<(), Failure> {
    use kumoba_vmm::{
        VmmError,
        backend::kvm_x86_64::{RestoreDecision, run_x86_64_controlled},
    };
    use std::io::Write;

    if !config.mounts.is_empty() {
        super::confinement::apply(config)?;
    }

    let vmm_config = build_vmm_config(config);
    let check_only = run_x86_64_controlled(
        &vmm_config,
        || match wait_restore_command()?.as_str() {
            kumoba_protocol::CHECK_RESTORE => Ok(RestoreDecision::CheckOnly),
            kumoba_protocol::COMMIT_RESTORE => Ok(RestoreDecision::Commit),
            _ => Err(VmmError::InvalidConfig(
                "restore cancelled before VM start".into(),
            )),
        },
        |handle| {
            std::thread::spawn(move || {
                super::serve(move |line| {
                    let cmd = parse_control_command(line)?;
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

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub fn run(config: &WorkerConfig) -> Result<(), Failure> {
    use kumoba_vmm::{
        VmmError,
        backend::kvm_aarch64::{Arm64RestoreDecision, run_aarch64_controlled},
    };
    use std::io::Write;

    let vmm_config = build_vmm_config(config);
    let check_only = run_aarch64_controlled(
        &vmm_config,
        || match wait_restore_command()?.as_str() {
            kumoba_protocol::CHECK_RESTORE => Ok(Arm64RestoreDecision::CheckOnly),
            kumoba_protocol::COMMIT_RESTORE => Ok(Arm64RestoreDecision::Commit),
            _ => Err(VmmError::InvalidConfig(
                "restore cancelled before VM start".into(),
            )),
        },
        |handle| {
            std::thread::spawn(move || {
                super::serve(move |line| {
                    let cmd = parse_control_command(line)?;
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

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn run(config: &WorkerConfig) -> Result<(), Failure> {
    use kumoba_vmm::{
        VmmError,
        backend::hvf_aarch64::{HvfRestoreDecision, run_hvf_controlled},
    };
    use std::io::Write;

    if !config.mounts.is_empty() {
        super::confinement::apply(config)?;
    }

    let vmm_config = build_vmm_config(config);
    let check_only = run_hvf_controlled(
        &vmm_config,
        || match wait_restore_command()?.as_str() {
            kumoba_protocol::CHECK_RESTORE => Ok(HvfRestoreDecision::CheckOnly),
            kumoba_protocol::COMMIT_RESTORE => Ok(HvfRestoreDecision::Commit),
            _ => Err(VmmError::InvalidConfig(
                "restore cancelled before VM start".into(),
            )),
        },
        |handle| {
            std::thread::spawn(move || {
                super::serve(move |line| {
                    let cmd = parse_control_command(line)?;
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

#[cfg(not(any(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "macos", target_arch = "aarch64")
)))]
pub fn run(_config: &WorkerConfig) -> Result<(), Failure> {
    Err("kumoba-vmm is not supported on this host architecture".into())
}
