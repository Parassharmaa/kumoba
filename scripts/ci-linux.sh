#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/host-env.sh
[[ "$host_os" == linux && -e /dev/kvm ]] || { echo 'Linux CI needs /dev/kvm' >&2; exit 2; }
bash scripts/prepare-linux-host.sh
sudo chmod 0666 /dev/kvm
source .local/linux-host.env
cargo test --locked --workspace --lib --bins
# Only the test binary runs as root, so target/ stays owned by the CI user for the steps below.
host_triple=$(rustc -vV | sed -n 's/^host: //p')
runner_variable="CARGO_TARGET_$(tr '[:lower:]-' '[:upper:]_' <<<"$host_triple")_RUNNER"
env "$runner_variable=sudo -E" cargo test --locked -p kumoba-guest --bins -- --ignored
bash scripts/test-vm.sh
if [[ "$image_arch" == x86_64 ]]; then
  KUMOBAD_VMM=kumoba bash scripts/test-vm.sh agent_operations_survive_timeouts_aborts_and_run_concurrently
  KUMOBAD_VMM=kumoba bash scripts/test-vm.sh a_killed_layer_sandbox_boots_again_with_its_synced_writes
  KUMOBAD_VMM=kumoba bash scripts/test-vm.sh a_sandbox_started_blocked_opens_its_network_while_started
  KUMOBAD_VMM=kumoba bash scripts/test-vm.sh paused_hibernated_and_forked_sandboxes_keep_their_memory
  KUMOBAD_VMM=kumoba bash scripts/test-vm.sh mounted_folders_keep_handles_and_access_across_restore_and_fork
fi
bash scripts/smoke-daemon.sh
if [[ "$image_arch" == x86_64 ]]; then python3 -I scripts/fleet-memory.py; fi
