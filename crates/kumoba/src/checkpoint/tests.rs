use super::*;
use crate::{DiskMode, RuntimeConfig};
use kumoba_protocol::{Request, Response, VERSION, receive, send};
use std::os::unix::fs::PermissionsExt;
use tokio::io::AsyncReadExt;

fn checkpoint_worker(root: &Path) -> String {
    let boots = root.join("boots");
    let control_log = root.join("control.log");
    format!(
        r#"#!/bin/sh
IFS= read -r config
case "$config" in
    "prepare-restore "*)
        echo restore-ready
        IFS= read -r command
        [ "$command" = restore ] || exit 125
        ;;
esac
dir=${{config#*\"socket\":\"}}
dir=${{dir%%/agent.sock\"*}}
vcpus=$(printf '%s' "$config" | sed -n 's/.*"vcpus":\([0-9]*\).*/\1/p')
mem=$(printf '%s' "$config" | sed -n 's/.*"memory_mib":\([0-9]*\).*/\1/p')
[ -n "$vcpus" ] || vcpus=1
[ -n "$mem" ] || mem=512
bytes=$((mem * 1048576))
case "$(uname -m)" in x86_64|amd64) arch_id=1;; *) arch_id=2;; esac
vcpu_list=""
i=0
while [ "$i" -lt "$vcpus" ]; do
    [ -n "$vcpu_list" ] && vcpu_list="${{vcpu_list}},"
    vcpu_list="${{vcpu_list}}{{\"id\":$i}}"
    i=$((i + 1))
done
printf '%s\n' "$dir" >> '{}'
while IFS= read -r line; do
    printf '%s\n' "$line" >> '{}'
    case "$line" in
        pause|resume)
            echo ok
            ;;
        snapshot\ *|snapshot-nosync\ *)
            target=${{line#* }}
            mkdir -p "$target"
            dd if=/dev/zero of="$target/memory.img" bs=1048576 count=0 seek="$mem" 2>/dev/null
            printf 'fake-memory-image-bytes-0123456789' | dd of="$target/memory.img" bs=1 conv=notrunc 2>/dev/null
            printf '{{"vcpus":[%s],"devices":[{{"device_id":2}},{{"device_id":19}}]}}\n' "$vcpu_list" > "$target/vmstate.json"
            printf '{{"manifest_version":4,"vmm":"kumoba-vmm","arch_id":%s,"vcpus":%s,"memory_mib":%s,"device_ids":[2,19],"has_vmgenid":true,"memory_bytes":%s}}\n' "$arch_id" "$vcpus" "$mem" "$bytes" > "$target/manifest.json"
            echo ok
            ;;
        *)
            echo "error unknown $line"
            ;;
    esac
done
"#,
        boots.display(),
        control_log.display()
    )
}

async fn serve_fake_guest(dir: PathBuf, identities: Arc<Mutex<Vec<String>>>) {
    let Ok(listener) = tokio::net::UnixListener::bind(dir.join("agent.sock")) else {
        return;
    };
    while let Ok((mut stream, _)) = listener.accept().await {
        let identities = identities.clone();
        tokio::spawn(async move {
            while let Ok(request) = receive::<_, Request>(&mut stream).await {
                let response = match request {
                    Request::Hello => Response::Hello {
                        version: VERSION,
                        arch: std::env::consts::ARCH.into(),
                        desktop: false,
                        desktop_startup_timeout: false,
                        shell: false,
                        os: "linux".into(),
                        clock: true,
                        upload: false,
                    },
                    Request::SetClock { .. } | Request::Shutdown => Response::Ok,
                    Request::NewIdentity { entropy } => {
                        identities.lock().unwrap().push(entropy);
                        Response::Ok
                    }
                    _ => Response::Error("unsupported".into()),
                };
                if send(&mut stream, &response).await.is_err() || stream.read_u8().await.is_err() {
                    return;
                }
            }
        });
    }
}

struct Harness {
    root: tempfile::TempDir,
    identities: Arc<Mutex<Vec<String>>>,
}

impl Harness {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let worker = root.path().join("worker");
        fs::write(&worker, checkpoint_worker(root.path())).unwrap();
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.path().join("default.raw"), vec![0x5a_u8; 65_536]).unwrap();
        let identities = Arc::new(Mutex::new(Vec::new()));
        let boots = root.path().join("boots");
        let ids = identities.clone();
        tokio::spawn(async move {
            let mut served = 0usize;
            loop {
                let dirs: Vec<PathBuf> = fs::read_to_string(&boots)
                    .unwrap_or_default()
                    .lines()
                    .map(PathBuf::from)
                    .collect();
                for dir in dirs.into_iter().skip(served) {
                    served += 1;
                    tokio::spawn(serve_fake_guest(dir, ids.clone()));
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        Self { root, identities }
    }

    async fn open(&self, state_subdir: &str, max_running: usize) -> Runtime {
        let worker = self.root.path().join("worker");
        let mut config = RuntimeConfig::new(&worker, &worker, self.root.path().join(state_subdir));
        config.max_running = max_running;
        config.stop_timeout = Duration::from_millis(50);
        config.disk_mode = Some(DiskMode::Layer);
        Runtime::open(config).await.unwrap()
    }

    fn image(&self) -> PathBuf {
        self.root.path().join("default.raw")
    }
}

async fn reopen_sandbox(runtime: &Runtime, id: SandboxId) -> Sandbox {
    // Parallel worker tests can briefly inherit an open flock fd until exec.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match runtime.get(id).await {
                Err(Error::InUse) => tokio::time::sleep(Duration::from_millis(10)).await,
                result => return result.unwrap(),
            }
        }
    })
    .await
    .expect("sandbox stayed locked after dropping its owner")
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn checkpoint_lifecycle_isolation_refcount_and_restart_safety() {
    let harness = Harness::new();
    let runtime = harness.open("state", 4).await;

    let mut source = runtime
        .create(SandboxConfig::new(harness.image()))
        .await
        .unwrap();
    // Stopped non-hibernated sandbox cannot be checkpointed.
    assert!(matches!(
        runtime
            .create_checkpoint(
                &mut source,
                Some("bad".into()),
                BTreeMap::new(),
                serde_json::Map::new()
            )
            .await,
        Err(Error::InvalidInput(_))
    ));

    source.start().await.unwrap();
    let mut host = serde_json::Map::new();
    host.insert("image".into(), serde_json::Value::String("default".into()));
    let ckpt = runtime
        .create_checkpoint(
            &mut source,
            Some("warm-env".into()),
            BTreeMap::from([("env".into(), "rl".into())]),
            host,
        )
        .await
        .unwrap();
    assert_eq!(ckpt.name.as_deref(), Some("warm-env"));
    assert_eq!(ckpt.active_refs, 0);
    assert_eq!(ckpt.active_mmaps, 0);
    assert!(ckpt.has_memory);

    // Verify all persisted checkpoint files are read-only (0400).
    let ckpt_dir = harness
        .root
        .path()
        .join("state")
        .join(CHECKPOINT_DIR)
        .join(ckpt.id.to_string());
    for rel in [
        "root.raw",
        "checkpoint.json",
        "memory/memory.img",
        "memory/vmstate.json",
        "memory/manifest.json",
    ] {
        let mode = fs::metadata(ckpt_dir.join(rel))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o400, "{rel} should be 0400");
    }

    // Stop source sandbox; idle checkpoint holds zero running slots.
    source.stop().await.unwrap();
    assert_eq!(runtime.capacity().running, 0);

    // Boot two sandboxes concurrently from the same checkpoint.
    let mut s1 = runtime
        .create_from_checkpoint("warm-env", SandboxConfig::new(harness.image()))
        .await
        .unwrap();
    let mut s2 = runtime
        .create_from_checkpoint(&ckpt.id.to_string(), SandboxConfig::new(harness.image()))
        .await
        .unwrap();
    let (r1, r2) = tokio::join!(s1.start(), s2.start());
    r1.unwrap();
    r2.unwrap();

    // Both sandboxes received distinct fresh entropy via NewIdentity.
    let ids = harness.identities.lock().unwrap().clone();
    assert!(ids.len() >= 2, "expected NewIdentity calls for both boots");
    assert_ne!(ids[0], ids[1]);

    // Checkpoints report active mmaps and refs, and refuse deletion.
    let live_info = runtime.get_checkpoint("warm-env").unwrap();
    assert_eq!(live_info.active_refs, 2);
    assert_eq!(live_info.active_mmaps, 2);
    assert!(matches!(
        runtime.delete_checkpoint("warm-env").await,
        Err(Error::CheckpointInUse {
            active_mmaps: 2,
            active_refs: 2
        })
    ));

    // Mutating s1's writable layer does not touch the checkpoint or s2.
    let s1_layer = harness
        .root
        .path()
        .join("state")
        .join("sandboxes")
        .join(s1.id().to_string())
        .join(layer::LAYER_FILE);
    let s2_layer = harness
        .root
        .path()
        .join("state")
        .join("sandboxes")
        .join(s2.id().to_string())
        .join(layer::LAYER_FILE);
    let s2_before = fs::read(&s2_layer).unwrap();
    let mut s1_bytes = fs::read(&s1_layer).unwrap();
    s1_bytes.extend_from_slice(&[0xff; 64]);
    fs::write(&s1_layer, &s1_bytes).unwrap();
    assert_eq!(fs::read(&s2_layer).unwrap(), s2_before);
    assert_eq!(
        hash_file(&ckpt_dir.join("root.raw")).unwrap(),
        ckpt.disk_sha256
    );
    assert_eq!(
        hash_file(&ckpt_dir.join("memory/memory.img")).unwrap(),
        ckpt.memory_sha256
    );

    // Stop both sandboxes: mmaps drop to 0, but sandbox base links still block deletion.
    s1.force_stop().await.unwrap();
    s2.force_stop().await.unwrap();
    let stopped_info = runtime.get_checkpoint("warm-env").unwrap();
    assert_eq!(stopped_info.active_mmaps, 0);
    assert_eq!(stopped_info.active_refs, 2);
    assert!(matches!(
        runtime.delete_checkpoint("warm-env").await,
        Err(Error::CheckpointInUse {
            active_mmaps: 0,
            active_refs: 2
        })
    ));

    // Reopen runtime to verify persistent ref-counts survive restart.
    let s1_id = s1.id();
    let s2_id = s2.id();
    drop((source, s1, s2, runtime));
    let reopened = harness.open("state", 4).await;
    assert_eq!(reopened.get_checkpoint("warm-env").unwrap().active_refs, 2);
    assert!(matches!(
        reopened.delete_checkpoint("warm-env").await,
        Err(Error::CheckpointInUse {
            active_mmaps: 0,
            active_refs: 2
        })
    ));

    // Deleting all referencing sandboxes allows checkpoint deletion.
    reopen_sandbox(&reopened, s1_id)
        .await
        .delete()
        .await
        .unwrap();
    reopen_sandbox(&reopened, s2_id)
        .await
        .delete()
        .await
        .unwrap();
    assert_eq!(reopened.get_checkpoint("warm-env").unwrap().active_refs, 0);
    reopened.delete_checkpoint("warm-env").await.unwrap();
    assert!(matches!(
        reopened.get_checkpoint("warm-env"),
        Err(Error::CheckpointNotFound(_))
    ));
}

#[tokio::test]
async fn checkpoint_capture_from_hibernated_sandbox_and_export_import() {
    let harness = Harness::new();
    let r1 = harness.open("state-1", 4).await;
    let r2 = harness.open("state-2", 4).await;

    let mut sbx = r1
        .create(SandboxConfig::new(harness.image()))
        .await
        .unwrap();
    sbx.start().await.unwrap();
    sbx.hibernate().await.unwrap();
    assert!(sbx.is_hibernated());

    let ckpt = r1
        .create_checkpoint(
            &mut sbx,
            Some("from-hib".into()),
            BTreeMap::new(),
            serde_json::Map::new(),
        )
        .await
        .unwrap();
    // Source sandbox stays hibernated and untouched.
    assert!(sbx.is_hibernated());

    // Export from r1.
    let mut export = r1.export_checkpoint("from-hib").await.unwrap();
    let expected_len = export.len();
    let mut bytes = Vec::new();
    while let Some(chunk) = export.next().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(bytes.len() as u64, expected_len);

    // On non-x86_64-Linux hosts, public import_checkpoint MUST fail closed (no host profile /
    // missing origin).
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        assert!(
            matches!(
                r2.import_checkpoint(bytes.as_slice(), 1 << 30).await,
                Err(Error::InvalidInput(_))
            ),
            "import_checkpoint must fail closed without a verified host profile"
        );
    }

    // Build a synthetic host profile + origin matching this archive and test verified import,
    // missing-origin rejection, mismatched-profile rejection, and forged-header size rejection.
    let profile: transfer::Profile = serde_json::from_value(serde_json::json!({
        "arch": std::env::consts::ARCH,
        "cpu": "test-cpu",
        "protocol": VERSION,
        "worker": "worker-sha",
        "firmware": "firmware-sha"
    }))
    .unwrap();
    let wrong_profile: transfer::Profile = serde_json::from_value(serde_json::json!({
        "arch": std::env::consts::ARCH,
        "cpu": "different-cpu",
        "protocol": VERSION,
        "worker": "worker-sha",
        "firmware": "firmware-sha"
    }))
    .unwrap();

    // Missing origin must always be rejected even with a supplied profile.
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        assert!(matches!(
            r2.import_checkpoint_with_profile(bytes.as_slice(), 1 << 30, profile.clone())
                .await,
            Err(Error::InvalidInput(_))
        ));
    }

    // Inject a valid Origin for `profile` into the archive header and verify import succeeds,
    // while wrong_profile fails closed.
    let header_len = u32::from_be_bytes(bytes[16..20].try_into().unwrap()) as usize;
    let mut header: ArchiveHeader = serde_json::from_slice(&bytes[20..20 + header_len]).unwrap();
    let mem_dir = r1.inner.checkpoints.memory_dir(ckpt.id);
    header.manifest.origin = Some(transfer::Origin::capture(profile.clone(), &mem_dir).unwrap());
    let new_header_bytes = serde_json::to_vec(&header).unwrap();
    let mut verified_archive = ARCHIVE_MAGIC.to_vec();
    verified_archive
        .extend_from_slice(&u32::try_from(new_header_bytes.len()).unwrap().to_be_bytes());
    verified_archive.extend_from_slice(&new_header_bytes);
    verified_archive.extend_from_slice(&bytes[20 + header_len..]);

    // Mismatched profile must fail closed before installing anything.
    assert!(matches!(
        r2.import_checkpoint_with_profile(verified_archive.as_slice(), 1 << 30, wrong_profile)
            .await,
        Err(Error::InvalidInput(_))
    ));

    // Inflated memory_bytes in header must fail closed.
    let mut inflated_header = header;
    inflated_header.manifest.memory_bytes = (u64::from(ckpt.memory_mib) << 20) + 4096;
    let inflated_bytes = serde_json::to_vec(&inflated_header).unwrap();
    let mut inflated_archive = ARCHIVE_MAGIC.to_vec();
    inflated_archive.extend_from_slice(&u32::try_from(inflated_bytes.len()).unwrap().to_be_bytes());
    inflated_archive.extend_from_slice(&inflated_bytes);
    inflated_archive.extend_from_slice(&bytes[20 + header_len..]);
    assert!(matches!(
        r2.import_checkpoint_with_profile(inflated_archive.as_slice(), 1 << 30, profile.clone())
            .await,
        Err(Error::InvalidInput(_))
    ));

    // Matching profile succeeds and installs the checkpoint atomically.
    let imported = r2
        .import_checkpoint_with_profile(verified_archive.as_slice(), 1 << 30, profile)
        .await
        .unwrap();
    assert_eq!(imported.id, ckpt.id);
    assert_eq!(imported.name, ckpt.name);
    assert_eq!(imported.disk_sha256, ckpt.disk_sha256);
    assert_eq!(imported.memory_sha256, ckpt.memory_sha256);

    // Booting on r2 verifies origin on local restore (will only boot on x86_64 Linux with real
    // profile matching the synthetic profile; here we verify it is registered and deletable).
    assert_eq!(r2.get_checkpoint("from-hib").unwrap().id, ckpt.id);
    r2.delete_checkpoint("from-hib").await.unwrap();
}

#[tokio::test]
async fn reset_preserves_running_slot_under_contention_and_rotates_identity() {
    let harness = Harness::new();
    let runtime = harness.open("state-reset", 1).await;

    let mut source = runtime
        .create(SandboxConfig::new(harness.image()))
        .await
        .unwrap();
    source.start().await.unwrap();
    let ckpt = runtime
        .create_checkpoint(
            &mut source,
            Some("ep0".into()),
            BTreeMap::new(),
            serde_json::Map::new(),
        )
        .await
        .unwrap();
    source.stop().await.unwrap();

    // Boot sandbox from checkpoint, taking the ONLY running slot (max_running = 1).
    let mut worker = runtime
        .create_from_checkpoint("ep0", SandboxConfig::new(harness.image()))
        .await
        .unwrap();
    worker.start().await.unwrap();
    assert_eq!(runtime.capacity().running, 1);

    // Queue a competing reservation waiter that will steal the slot if reset ever releases it.
    let competing = {
        let rt = runtime.clone();
        let cfg = SandboxConfig::new(harness.image());
        tokio::spawn(async move { rt.reserve(&cfg, Duration::from_secs(10)).await })
    };
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!competing.is_finished());

    let before_identities = harness.identities.lock().unwrap().len();
    let layer_path = harness
        .root
        .path()
        .join("state-reset")
        .join("sandboxes")
        .join(worker.id().to_string())
        .join(layer::LAYER_FILE);
    let clean_len = fs::metadata(&layer_path).unwrap().len();
    // Simulate episode writes bloating root.qcow2.
    let mut dirty = fs::read(&layer_path).unwrap();
    dirty.extend_from_slice(&[0xaa; 4096]);
    fs::write(&layer_path, &dirty).unwrap();
    assert!(fs::metadata(&layer_path).unwrap().len() > clean_len);

    // Reset in-place while the waiter is queued!
    worker.reset(None, None).await.unwrap();
    assert_eq!(worker.state().unwrap(), State::Running);
    assert_eq!(runtime.capacity().running, 1);
    assert!(
        !competing.is_finished(),
        "reset must hold its running slot and never yield it to queued waiters"
    );
    assert_eq!(
        fs::metadata(&layer_path).unwrap().len(),
        clean_len,
        "reset must re-initialize root.qcow2 cleanly"
    );
    let after_identities = harness.identities.lock().unwrap().len();
    assert_eq!(
        after_identities,
        before_identities + 1,
        "reset must rotate guest identity via NewIdentity"
    );
    assert_eq!(worker.checkpoint_id(), Some(ckpt.id));

    competing.abort();
    let _ = competing.await;
    worker.delete().await.unwrap();
    runtime.delete_checkpoint("ep0").await.unwrap();
}

#[tokio::test]
async fn reset_preserves_hibernated_memory_on_failure_and_recovers_crash_intent() {
    let harness = Harness::new();
    let runtime = harness.open("state-crash", 4).await;

    // 1. Hibernated sandbox whose source image disappears must fail reset WITHOUT deleting memory/.
    let temp_img = harness.root.path().join("ephemeral-base.raw");
    fs::write(&temp_img, vec![0x33_u8; 65_536]).unwrap();
    let mut hib = runtime.create(SandboxConfig::new(&temp_img)).await.unwrap();
    hib.start().await.unwrap();
    hib.hibernate().await.unwrap();
    assert!(hib.is_hibernated());
    let mem_dir = harness
        .root
        .path()
        .join("state-crash")
        .join("sandboxes")
        .join(hib.id().to_string())
        .join(MEMORY_DIR);
    assert!(mem_dir.is_dir());
    fs::remove_file(&temp_img).unwrap();
    assert!(matches!(
        hib.reset(None, None).await,
        Err(Error::InvalidInput(_))
    ));
    assert!(hib.is_hibernated(), "hibernated flag must stay intact");
    assert!(
        mem_dir.join("memory.img").is_file(),
        "hibernated memory/ must not be deleted on failed reset"
    );
    hib.delete().await.unwrap();

    // 2. Crash recovery: simulate crash after reset-intent.json is persisted and base.raw renamed,
    // before root.qcow2 rename and manifest save.
    let mut src = runtime
        .create(SandboxConfig::new(harness.image()))
        .await
        .unwrap();
    src.start().await.unwrap();
    let ckpt = runtime
        .create_checkpoint(
            &mut src,
            Some("crash-ckpt".into()),
            BTreeMap::new(),
            serde_json::Map::new(),
        )
        .await
        .unwrap();
    src.stop().await.unwrap();

    let target = runtime
        .create(SandboxConfig::new(harness.image()))
        .await
        .unwrap();
    let target_id = target.id();
    let sb_dir = harness
        .root
        .path()
        .join("state-crash")
        .join("sandboxes")
        .join(target_id.to_string());
    let stage_name = ".reset-stage-crash";
    let stage_dir = sb_dir.join(stage_name);
    fs::create_dir(&stage_dir).unwrap();
    let ckpt_disk = runtime.inner.checkpoints.disk_path(ckpt.id);
    fs::hard_link(&ckpt_disk, stage_dir.join(layer::BASE_FILE)).unwrap();
    layer::create(&stage_dir.join(layer::LAYER_FILE), ckpt.disk_bytes).unwrap();
    let mut next_manifest = target.manifest.clone();
    next_manifest.checkpoint_id = Some(ckpt.id);
    next_manifest.memory = Some(SavedMemory {
        directory: runtime.inner.checkpoints.memory_dir(ckpt.id),
        fork: true,
        origin: None,
        transferred: false,
        checkpoint_id: Some(ckpt.id),
    });
    let intent = crate::runtime::ResetIntent {
        staging_dir: stage_name.into(),
        disk: Disk::Layer,
        has_base: true,
        next_manifest,
    };
    crate::runtime::save_reset_intent(&sb_dir, &intent).unwrap();
    // Simulate partial swap: base already moved, layer still in staging, manifest still old.
    fs::rename(
        stage_dir.join(layer::BASE_FILE),
        sb_dir.join(layer::BASE_FILE),
    )
    .unwrap();
    drop((hib, src, target, runtime));

    // Reopen runtime: CheckpointStore::open recovers reset-intent.json and accounts for the ref!
    let reopened = harness.open("state-crash", 4).await;
    assert_eq!(
        reopened.get_checkpoint("crash-ckpt").unwrap().active_refs,
        1
    );
    assert!(!sb_dir.join(crate::runtime::RESET_INTENT_FILE).exists());
    assert!(!stage_dir.exists());
    let mut recovered = reopen_sandbox(&reopened, target_id).await;
    assert_eq!(recovered.checkpoint_id(), Some(ckpt.id));
    recovered.start().await.unwrap();
    assert_eq!(recovered.state().unwrap(), State::Running);
    recovered.delete().await.unwrap();
    reopened.delete_checkpoint("crash-ckpt").await.unwrap();
}

#[tokio::test]
async fn reset_of_forked_and_imported_sandboxes_and_incompatible_protocol_load() {
    let harness = Harness::new();
    let runtime = harness.open("state-fork-imp", 4).await;

    let mut src = runtime
        .create(SandboxConfig::new(harness.image()))
        .await
        .unwrap();
    src.start().await.unwrap();
    let ckpt = runtime
        .create_checkpoint(
            &mut src,
            Some("fork-ckpt".into()),
            BTreeMap::new(),
            serde_json::Map::new(),
        )
        .await
        .unwrap();
    src.stop().await.unwrap();

    // Fork a checkpoint-backed sandbox: child must inherit checkpoint_id, hold a ref, and reset!
    let mut parent = runtime
        .create_from_checkpoint("fork-ckpt", SandboxConfig::new(harness.image()))
        .await
        .unwrap();
    parent.start().await.unwrap();
    let mut children = runtime.fork(&mut parent, 1).await.unwrap();
    let mut child = children.pop().unwrap();
    assert_eq!(child.checkpoint_id(), Some(ckpt.id));
    assert_eq!(
        runtime.get_checkpoint("fork-ckpt").unwrap().active_refs,
        2,
        "parent and fork child must both hold references on the checkpoint"
    );
    // Delete parent, verify fork child still blocks checkpoint deletion and can reset cleanly!
    parent.delete().await.unwrap();
    assert!(matches!(
        runtime.delete_checkpoint("fork-ckpt").await,
        Err(Error::CheckpointInUse { active_refs: 1, .. })
    ));
    child.reset(None, None).await.unwrap();
    assert_eq!(child.state().unwrap(), State::Running);
    assert_eq!(child.checkpoint_id(), Some(ckpt.id));
    child.delete().await.unwrap();
    runtime.delete_checkpoint("fork-ckpt").await.unwrap();

    // Imported sandbox with non-existent `<state>/imported` placeholder must fail reset BEFORE
    // killing the running VM.
    let mut imported_sb = runtime
        .create(SandboxConfig::new(harness.image()))
        .await
        .unwrap();
    imported_sb.start().await.unwrap();
    imported_sb.manifest.config.image = harness.root.path().join("state-fork-imp").join("imported");
    assert!(matches!(
        imported_sb.reset(None, None).await,
        Err(Error::InvalidInput(_))
    ));
    assert_eq!(
        imported_sb.state().unwrap(),
        State::Running,
        "failed reset of imported sandbox must not kill the running VM"
    );
    imported_sb.delete().await.unwrap();

    // Incompatible guest_protocol checkpoint on disk must still load so it can be listed & deleted,
    // while refusing create_from_checkpoint.
    let mut src2 = runtime
        .create(SandboxConfig::new(harness.image()))
        .await
        .unwrap();
    src2.start().await.unwrap();
    let old_ckpt = runtime
        .create_checkpoint(
            &mut src2,
            Some("old-proto".into()),
            BTreeMap::new(),
            serde_json::Map::new(),
        )
        .await
        .unwrap();
    src2.delete().await.unwrap();
    let manifest_path = harness
        .root
        .path()
        .join("state-fork-imp")
        .join(CHECKPOINT_DIR)
        .join(old_ckpt.id.to_string())
        .join(CHECKPOINT_MANIFEST);
    let mut raw_manifest: CheckpointManifest =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    raw_manifest.guest_protocol = VERSION.saturating_sub(1);
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&manifest_path, serde_json::to_vec(&raw_manifest).unwrap()).unwrap();
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o400)).unwrap();
    drop((src, src2, parent, child, imported_sb, runtime));

    let reopened = harness.open("state-fork-imp", 4).await;
    assert_eq!(reopened.list_checkpoints().len(), 1);
    assert_eq!(
        reopened.get_checkpoint("old-proto").unwrap().guest_protocol,
        VERSION.saturating_sub(1)
    );
    assert!(matches!(
        reopened
            .create_from_checkpoint("old-proto", SandboxConfig::new(harness.image()))
            .await,
        Err(Error::InvalidInput(_))
    ));
    reopened.delete_checkpoint("old-proto").await.unwrap();
    assert_eq!(reopened.list_checkpoints().len(), 0);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn sixty_four_sandboxes_from_one_checkpoint_stay_isolated() {
    let harness = Harness::new();
    let runtime = harness.open("state-64", 64).await;

    let mut source = runtime
        .create(SandboxConfig::new(harness.image()))
        .await
        .unwrap();
    source.start().await.unwrap();
    let ckpt = runtime
        .create_checkpoint(
            &mut source,
            Some("scale-64".into()),
            BTreeMap::new(),
            serde_json::Map::new(),
        )
        .await
        .unwrap();
    source.delete().await.unwrap();
    assert_eq!(runtime.capacity().running, 0);

    let mut sandboxes = Vec::with_capacity(64);
    for _ in 0..64 {
        let sb = runtime
            .create_from_checkpoint("scale-64", SandboxConfig::new(harness.image()))
            .await
            .unwrap();
        sandboxes.push(sb);
    }
    assert_eq!(runtime.get_checkpoint("scale-64").unwrap().active_refs, 64);

    // Boot 8 concurrent sandboxes at a time across all 64 (8 waves x 8 = 64) to exercise
    // MAP_PRIVATE + NewIdentity concurrently, mutating each sandbox's writable qcow2 layer with a
    // unique marker, resetting a wave concurrently, and confirming zero cross-contamination.
    let ckpt_dir = harness
        .root
        .path()
        .join("state-64")
        .join(CHECKPOINT_DIR)
        .join(ckpt.id.to_string());
    let mut layer_paths = Vec::with_capacity(64);
    for wave_idx in 0..8 {
        let wave: Vec<Sandbox> = sandboxes.drain(0..8).collect();
        let mut starts = tokio::task::JoinSet::new();
        for (offset, mut sb) in wave.into_iter().enumerate() {
            starts.spawn(async move {
                sb.start().await.unwrap();
                (offset, sb)
            });
        }
        let mut started = Vec::with_capacity(8);
        while let Some(res) = starts.join_next().await {
            started.push(res.unwrap());
        }
        started.sort_by_key(|(offset, _)| *offset);
        assert_eq!(runtime.get_checkpoint("scale-64").unwrap().active_mmaps, 8);

        let mut stops = tokio::task::JoinSet::new();
        for (offset, mut sb) in started {
            stops.spawn(async move {
                sb.stop().await.unwrap();
                (offset, sb)
            });
        }
        let mut stopped = Vec::with_capacity(8);
        while let Some(res) = stops.join_next().await {
            stopped.push(res.unwrap());
        }
        stopped.sort_by_key(|(offset, _)| *offset);
        assert_eq!(runtime.get_checkpoint("scale-64").unwrap().active_mmaps, 0);

        for (offset, sb) in stopped {
            let idx = wave_idx * 8 + offset;
            let p = harness
                .root
                .path()
                .join("state-64")
                .join("sandboxes")
                .join(sb.id().to_string())
                .join(layer::LAYER_FILE);
            let mut data = fs::read(&p).unwrap();
            data.extend_from_slice(&[u8::try_from(idx + 1).unwrap(); 16]);
            fs::write(&p, &data).unwrap();
            layer_paths.push(p);
            sandboxes.push(sb);
        }
    }
    // Concurrently reset the first wave of 8 sandboxes in place and verify they cleanly restore.
    {
        let wave: Vec<Sandbox> = sandboxes.drain(0..8).collect();
        let mut resets = tokio::task::JoinSet::new();
        for (offset, mut sb) in wave.into_iter().enumerate() {
            resets.spawn(async move {
                sb.reset(None, None).await.unwrap();
                (offset, sb)
            });
        }
        let mut reset_done = Vec::with_capacity(8);
        while let Some(res) = resets.join_next().await {
            reset_done.push(res.unwrap());
        }
        reset_done.sort_by_key(|(offset, _)| *offset);
        assert_eq!(runtime.get_checkpoint("scale-64").unwrap().active_mmaps, 8);

        let mut stops = tokio::task::JoinSet::new();
        for (offset, mut sb) in reset_done {
            stops.spawn(async move {
                sb.stop().await.unwrap();
                (offset, sb)
            });
        }
        let mut stopped = Vec::with_capacity(8);
        while let Some(res) = stops.join_next().await {
            stopped.push(res.unwrap());
        }
        stopped.sort_by_key(|(offset, _)| *offset);
        assert_eq!(runtime.get_checkpoint("scale-64").unwrap().active_mmaps, 0);
        for (_, sb) in stopped {
            sandboxes.push(sb);
        }
    }
    for (idx, p) in layer_paths.iter().enumerate().take(8) {
        let data = fs::read(p).unwrap();
        assert_ne!(
            &data[data.len() - 16..],
            &[u8::try_from(idx + 1).unwrap(); 16],
            "reset sandbox {idx} must have had its dirty layer replaced"
        );
    }
    for (idx, p) in layer_paths.iter().enumerate().skip(8) {
        let data = fs::read(p).unwrap();
        assert_eq!(
            &data[data.len() - 16..],
            &[u8::try_from(idx + 1).unwrap(); 16],
            "sandbox {idx} layer mutated unexpectedly"
        );
    }
    assert_eq!(
        hash_file(&ckpt_dir.join("root.raw")).unwrap(),
        ckpt.disk_sha256
    );
    assert!(matches!(
        runtime.delete_checkpoint("scale-64").await,
        Err(Error::CheckpointInUse {
            active_refs: 64,
            ..
        })
    ));

    for mut sb in sandboxes {
        sb.delete().await.unwrap();
    }
    assert_eq!(runtime.get_checkpoint("scale-64").unwrap().active_refs, 0);
    runtime.delete_checkpoint("scale-64").await.unwrap();
}

#[tokio::test]
async fn pending_reset_intent_is_settled_before_boot_and_cannot_restore_stale_memory() {
    use std::os::unix::fs::PermissionsExt;

    let harness = Harness::new();
    let runtime = harness.open("state-pending", 8).await;
    let mut sb = runtime
        .create(SandboxConfig::new(harness.image()))
        .await
        .unwrap();
    sb.start().await.unwrap();
    sb.hibernate().await.unwrap();
    assert!(sb.is_hibernated());

    // Simulate an in-process reset that wrote `reset-intent.json` (switching to a clean
    // non-hibernated manifest) and staged the replacement layer, then failed before `save_manifest`.
    let sb_dir = harness
        .root
        .path()
        .join("state-pending")
        .join("sandboxes")
        .join(sb.id().to_string());
    let staging = sb_dir.join(".reset-stage-fault");
    fs::create_dir_all(&staging).unwrap();
    let base_len = fs::metadata(sb_dir.join(layer::BASE_FILE)).unwrap().len();
    layer::create(&staging.join(layer::LAYER_FILE), base_len).unwrap();
    let mut next_manifest = sb.manifest.clone();
    next_manifest.clean = true;
    next_manifest.memory = None;
    let intent = crate::runtime::ResetIntent {
        staging_dir: ".reset-stage-fault".into(),
        disk: Disk::Layer,
        has_base: false,
        next_manifest,
    };
    crate::runtime::save_reset_intent(&sb_dir, &intent).unwrap();

    // `is_hibernated()` must immediately reflect the committed intent (not stale old RAM).
    assert!(!sb.is_hibernated());

    // Make the sandbox directory read-only so `recover_reset_intent` fails: `start()` MUST refuse
    // to boot instead of silently booting old hibernated RAM onto a mismatched disk.
    fs::set_permissions(&sb_dir, fs::Permissions::from_mode(0o500)).unwrap();
    let refused = sb.start().await;
    assert!(
        refused.is_err(),
        "start() must fail when pending reset intent cannot be settled"
    );

    // Restore write permissions: `start()` now finishes settling the intent, removes local
    // `memory/`, updates `sb.manifest`, and boots cleanly without stale memory.
    fs::set_permissions(&sb_dir, fs::Permissions::from_mode(0o700)).unwrap();
    sb.start().await.unwrap();
    assert!(!sb_dir.join(crate::runtime::RESET_INTENT_FILE).exists());
    assert!(!sb_dir.join(MEMORY_DIR).exists());
    assert!(sb.manifest.memory.is_none());
    sb.delete().await.unwrap();
}

#[tokio::test]
async fn trash_sweep_removes_interrupted_checkpoint_deletions() {
    let harness = Harness::new();
    let runtime = harness.open("state-trash", 8).await;
    drop(runtime);

    let trash_ckpt = harness
        .root
        .path()
        .join("state-trash")
        .join("trash")
        .join(format!("ckpt-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&trash_ckpt).unwrap();
    fs::write(trash_ckpt.join("root.raw"), b"stale").unwrap();
    assert!(trash_ckpt.exists());

    let _runtime = harness.open("state-trash", 8).await;
    assert!(
        !trash_ckpt.exists(),
        "Runtime::open must sweep leftover trash/ckpt-<uuid> directories"
    );
}

#[tokio::test]
async fn pending_reset_is_settled_before_network_update_so_restrictions_are_never_reverted() {
    let harness = Harness::new();
    let runtime = harness.open("state-net-settle", 8).await;
    let mut cfg = SandboxConfig::new(harness.image());
    cfg.network = crate::Network::HttpConnect(
        crate::HttpConnectPolicy::new([crate::EgressEndpoint::new("example.com", 443).unwrap()])
            .unwrap(),
    );
    let mut sb = runtime.create(cfg).await.unwrap();
    sb.start().await.unwrap();
    sb.hibernate().await.unwrap();

    // Inject a pending reset intent whose `next_manifest` still has the old open network.
    let sb_dir = harness
        .root
        .path()
        .join("state-net-settle")
        .join("sandboxes")
        .join(sb.id().to_string());
    let staging = sb_dir.join(".reset-stage-net");
    fs::create_dir_all(&staging).unwrap();
    let base_len = fs::metadata(sb_dir.join(layer::BASE_FILE)).unwrap().len();
    layer::create(&staging.join(layer::LAYER_FILE), base_len).unwrap();
    let mut next_manifest = sb.manifest.clone();
    next_manifest.clean = true;
    next_manifest.memory = None;
    let intent = crate::runtime::ResetIntent {
        staging_dir: ".reset-stage-net".into(),
        disk: Disk::Layer,
        has_base: false,
        next_manifest,
    };
    crate::runtime::save_reset_intent(&sb_dir, &intent).unwrap();

    // Blocking the network MUST settle the pending reset first so a subsequent `start()`
    // cannot replay the old open policy from `reset-intent.json`.
    sb.set_network(crate::Network::Disabled).unwrap();
    assert!(!sb_dir.join(crate::runtime::RESET_INTENT_FILE).exists());
    assert!(matches!(sb.config().network, crate::Network::Disabled));

    sb.start().await.unwrap();
    assert!(
        matches!(sb.config().network, crate::Network::Disabled),
        "start() must keep the restricted network policy"
    );
    sb.delete().await.unwrap();
}
