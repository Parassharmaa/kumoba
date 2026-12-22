//! Native `kumoba-vmm` worker backend selected via `KUMOBAD_VMM=kumoba`.

use super::Failure;
use kumoba_protocol::WorkerConfig;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn run(config: &WorkerConfig) -> Result<(), Failure> {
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
    kumoba_vmm::backend::kvm_x86_64::run_x86_64(&vmm_config)?;
    Ok(())
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub fn run(_config: &WorkerConfig) -> Result<(), Failure> {
    Err("KUMOBAD_VMM=kumoba is currently implemented for Linux x86_64; ARM64/HVF land in Phases 3–4".into())
}
