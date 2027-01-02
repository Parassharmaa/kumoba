use super::*;
use serde_json::json;
use std::os::unix::fs::FileExt;

const RAM: u64 = 256 << 20;
const DISK: u64 = 1 << 20;

fn profile() -> Profile {
    Profile {
        arch: "x86_64".into(),
        cpu: "vendor_id=GenuineIntel;cpu family=6;model=42".into(),
        protocol: kumoba_protocol::VERSION,
        worker: "worker".into(),
        firmware: "kernel".into(),
    }
}

fn manifest() -> serde_json::Value {
    json!({
        "manifest_version": 4,
        "vmm": "kumoba-vmm",
        "arch_id": 1,
        "vcpus": 1,
        "memory_mib": 256,
        "device_ids": [2, 19],
        "has_vmgenid": true,
        "memory_bytes": RAM
    })
}

fn shape(root: &Path) -> SandboxConfig {
    let mut config = SandboxConfig::new(root.join(layer::BASE_FILE));
    config.memory_mib = 256;
    config
}

async fn runtime(root: &Path) -> Runtime {
    let mut config = RuntimeConfig::new("/usr/bin/false", "/usr/bin/false", root.join("target"));
    config.max_running = 1;
    Runtime::open(config).await.unwrap()
}

async fn transfer(root: &Path, disk: Disk, reuse: bool, fork: bool) -> Vec<u8> {
    let memory = root.join(MEMORY_DIR);
    fs::create_dir_all(&memory).unwrap();
    fs::write(memory.join("manifest.json"), manifest().to_string()).unwrap();
    fs::write(
        memory.join("vmstate.json"),
        json!({
            "vcpus": [{"id": 0}],
            "devices": [{"device_id": 2}, {"device_id": 19}]
        })
        .to_string(),
    )
    .unwrap();
    let ram = File::create(memory.join("memory.img")).unwrap();
    ram.set_len(RAM).unwrap();
    ram.write_all_at(b"process", RAM - 7).unwrap();
    let base = root.join(if disk == Disk::Layer {
        layer::BASE_FILE
    } else {
        "root.raw"
    });
    let file = File::create(&base).unwrap();
    file.set_len(DISK).unwrap();
    file.write_all_at(b"disk", 0).unwrap();
    if disk == Disk::Layer {
        layer::create(&root.join(layer::LAYER_FILE), DISK).unwrap();
    }
    let header = Header {
        origin: Origin::capture(profile(), &memory).unwrap(),
        disk,
        local_base: reuse.then(|| hash_file(&base).unwrap()),
        fork,
        host: json!({"example":true}),
    };
    let mut outgoing = encode(root, &shape(root), &header, ()).unwrap();
    let mut bytes = Vec::new();
    while let Some(chunk) = outgoing.chunks.recv().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(bytes.len() as u64, outgoing.length);
    assert!(outgoing.length < RAM / 2, "RAM holes should stay sparse");
    bytes
}

#[tokio::test]
async fn move_installs_private_sparse_files_and_verifies_a_reused_base() {
    for (disk, reuse) in [
        (Disk::Raw, false),
        (Disk::Layer, false),
        (Disk::Layer, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let runtime = runtime(root).await;
        let bytes = transfer(root, disk, reuse, false).await;
        assert!(runtime.read_archive(&bytes[..]).await.is_err());
        let transfer = Incoming::read(&bytes[..]).await.unwrap();
        let mut copy = transfer
            .install(&runtime, shape(root), DISK, 1, profile(), None)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert!(copy.is_hibernated());
        assert!(copy.export(serde_json::Map::default()).await.is_err());
        let (_, path) = copy.disk_files();
        let ram = File::open(path.join("memory/memory.img")).unwrap();
        let mut word = [0; 7];
        ram.read_exact_at(&mut word, RAM - 7).unwrap();
        assert_eq!(&word, b"process");
        assert_eq!(ram.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let id = copy.id();
        // A daemon exit between worker launch and readiness must restore
        // the unmodified disk together with the hibernation record.
        runtime.inner.backup(&path, disk).unwrap();
        let writable = disk.worker(&path).0;
        let digest = hash_file(&writable).unwrap();
        fs::write(&writable, b"attempted boot").unwrap();
        drop(copy);
        // Parallel worker tests can briefly inherit an open flock fd until exec.
        let mut recovered = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match runtime.get(id).await {
                    Err(Error::InUse) => tokio::time::sleep(Duration::from_millis(10)).await,
                    result => return result.unwrap(),
                }
            }
        })
        .await
        .expect("sandbox stayed locked after dropping its owner");
        assert!(recovered.is_hibernated());
        assert_eq!(hash_file(&writable).unwrap(), digest);
        assert!(recovered.resume().await.is_err());
        assert!(recovered.is_hibernated());
        recovered.delete().await.unwrap();
    }
}

#[tokio::test]
async fn invalid_incomplete_and_over_capacity_transfers_publish_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let runtime = runtime(root).await;
    let bytes = transfer(root, Disk::Layer, true, true).await;
    let install = |data: Vec<u8>, count| {
        let runtime = runtime.clone();
        async move {
            Incoming::read(&data[..])
                .await?
                .install(&runtime, shape(root), DISK, count, profile(), None)
                .await
        }
    };
    assert!(matches!(
        install(bytes.clone(), 2).await,
        Err(Error::Capacity)
    ));
    assert_eq!(runtime.capacity().running, 0);
    let mut damaged = bytes.clone();
    *damaged.last_mut().unwrap() ^= 1;
    let mut trailing = bytes.clone();
    trailing.push(1);
    for data in [bytes[..bytes.len() - 1].to_vec(), damaged, trailing] {
        assert!(install(data, 1).await.is_err());
        assert_eq!(runtime.capacity().running, 0);
        assert_eq!(
            fs::read_dir(root.join("target/sandboxes")).unwrap().count(),
            0
        );
    }
    fs::write(root.join(layer::BASE_FILE), b"different").unwrap();
    assert!(matches!(install(bytes, 1).await, Err(Error::Integrity)));
    let bytes = transfer(root, Disk::Raw, false, true).await;
    // /usr/bin/false stands in for a worker that refuses to restore.
    assert!(install(bytes, 1).await.is_err());
    assert_eq!(runtime.list().await.unwrap(), Vec::new());
    assert_eq!(runtime.capacity().running, 0);
    let mut large = MAGIC.to_vec();
    large.extend_from_slice(&u32::MAX.to_be_bytes());
    assert!(Incoming::read(&large[..]).await.is_err());
    assert!(Incoming::read(&archive::MAGIC[..]).await.is_err());
}

#[test]
fn cpu_build_protocol_layout_and_manifest_mismatches_fail_closed() {
    for field in ["arch", "cpu", "firmware", "worker", "protocol"] {
        let mut changed = json!(profile());
        changed[field] = if field == "protocol" {
            json!(0)
        } else {
            json!("other")
        };
        let error = profile()
            .check(&serde_json::from_value(changed).unwrap())
            .unwrap_err();
        assert!(error.to_string().contains("incompatible"));
    }
    let check = |data| {
        serde_json::from_value::<VmmManifest>(data).unwrap().check(
            &profile(),
            &shape(Path::new(".")),
            RAM,
        )
    };
    check(manifest()).unwrap();
    for (field, value) in [
        ("manifest_version", json!(0)),
        ("manifest_version", json!(1)),
        ("manifest_version", json!(2)),
        ("manifest_version", json!(3)),
        ("manifest_version", json!(5)),
        ("vmm", json!("libkrun")),
        ("vmm", json!("")),
        ("arch_id", json!(2)),
        ("vcpus", json!(2)),
        ("memory_mib", json!(512)),
        ("has_vmgenid", json!(false)),
        ("device_ids", json!([])),
        ("memory_bytes", json!(RAM - 4096)),
    ] {
        let mut data = manifest();
        data[field] = value;
        assert!(check(data).is_err());
    }
}

#[test]
fn upgrading_an_active_producer_does_not_relabel_its_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let config = RuntimeConfig::new(
        root.join("worker"),
        root.join("firmware"),
        root.join("state"),
    );
    let paths = [&config.worker, &config.firmware];
    for path in paths {
        fs::write(path, b"original").unwrap();
    }
    for path in paths {
        let producer = Producer::stamp(&config).unwrap();
        producer.check(&config).unwrap();
        let next = root.join("replacement");
        fs::write(&next, b"updated").unwrap();
        fs::rename(next, path).unwrap();
        assert!(producer.check(&config).is_err());
    }
}
