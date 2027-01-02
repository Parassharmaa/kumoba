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
            printf 'fake-memory-image-bytes-0123456789' > "$target/memory.img"
            printf '{{"vcpus":[],"devices":[]}}\n' > "$target/vmstate.json"
            printf '{{"manifest_version":4,"vmm":"kumoba-vmm"}}\n' > "$target/manifest.json"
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
    reopened.get(s1_id).await.unwrap().delete().await.unwrap();
    reopened.get(s2_id).await.unwrap().delete().await.unwrap();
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

    // Export from r1 and import into r2.
    let mut export = r1.export_checkpoint("from-hib").await.unwrap();
    let expected_len = export.len();
    let mut bytes = Vec::new();
    while let Some(chunk) = export.next().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(bytes.len() as u64, expected_len);

    let imported = r2
        .import_checkpoint(bytes.as_slice(), 1 << 30)
        .await
        .unwrap();
    assert_eq!(imported.id, ckpt.id);
    assert_eq!(imported.name, ckpt.name);
    assert_eq!(imported.disk_sha256, ckpt.disk_sha256);
    assert_eq!(imported.memory_sha256, ckpt.memory_sha256);

    // Boot a sandbox on r2 from the imported checkpoint.
    let mut cloned = r2
        .create_from_checkpoint("from-hib", SandboxConfig::new(harness.image()))
        .await
        .unwrap();
    cloned.start().await.unwrap();
    assert_eq!(cloned.state().unwrap(), State::Running);
    cloned.delete().await.unwrap();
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
