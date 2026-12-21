// Exercise the actual runtime, child supervision, admission, APFS clones and
// worker sockets. No guest, entitlement, or installation media required.
use super::*;
use crate::{Runtime, RuntimeConfig, SandboxConfig};
use kumoba_protocol::{Request, VERSION, WorkerConfig};
use tokio::{io::AsyncReadExt, net::UnixListener};

struct Fixture {
    root: tempfile::TempDir,
    runtime: Runtime,
    control: UnixListener,
    agent: UnixListener,
}

async fn next_boot(root: &Path) -> WorkerConfig {
    tokio::time::timeout(Duration::from_secs(5), async {
        let path = root.join("worker.boot");
        loop {
            if let Ok(data) = fs::read(&path)
                && let Ok(config) = serde_json::from_slice(&data)
            {
                fs::remove_file(path).unwrap();
                return config;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

async fn clock(agent: &UnixListener, hello: bool, reply: Response) {
    let (mut stream, _) = agent.accept().await.unwrap();
    if hello {
        assert!(matches!(
            receive(&mut stream).await.unwrap(),
            Request::Hello
        ));
        send(
            &mut stream,
            &Response::Hello {
                version: VERSION,
                arch: "aarch64".into(),
                os: "macos".into(),
                desktop: false,
                desktop_startup_timeout: false,
                shell: true,
                clock: true,
                upload: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), 1);
    }
    assert!(matches!(
        receive(&mut stream).await.unwrap(),
        Request::SetClock { .. }
    ));
    send(&mut stream, &reply).await.unwrap();
    assert_eq!(stream.read_u8().await.unwrap(), 1);
}

async fn running() -> (Fixture, Sandbox) {
    running_with_sink(None).await
}

async fn running_with_sink(sink: Option<crate::AccessSink>) -> (Fixture, Sandbox) {
    let root = tempfile::tempdir().unwrap();
    let worker = root.path().join("worker");
    fs::write(
        &worker,
        r#"#!/bin/sh
read -r config
printf '%s' "$config" > "$0.boot"
exec /bin/cat > /dev/null
"#,
    )
    .unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();
    let image = root.path().join("image");
    fs::create_dir(&image).unwrap();
    fs::write(
        image.join("machine.json"),
        br#"{"cpus":4,"memory_mib":256}"#,
    )
    .unwrap();
    for name in STORAGE {
        fs::write(image.join(name), name).unwrap();
    }
    let mut config = RuntimeConfig::new(&worker, &worker, &worker, root.path().join("state"));
    config.access_sink = sink;
    let runtime = Runtime::open(config).await.unwrap();
    let mut sandbox = runtime.create(SandboxConfig::new(image)).await.unwrap();
    fs::write(sandbox.directory.join("identifier"), "identity").unwrap();
    let (started, (control, agent)) = tokio::join!(sandbox.start(), async {
        let config = next_boot(root.path()).await;
        assert!(config.restore.is_none());
        let control = UnixListener::bind(config.socket.with_file_name("machine.sock")).unwrap();
        let agent = UnixListener::bind(config.socket).unwrap();
        clock(&agent, true, Response::Ok).await;
        (control, agent)
    });
    started.unwrap();
    (
        Fixture {
            root,
            runtime,
            control,
            agent,
        },
        sandbox,
    )
}

impl Fixture {
    // A forked test worker may retain the descriptor until exec. Only
    // wait after the original sandbox handle has been dropped.
    async fn reopen(&self, id: crate::SandboxId) -> Sandbox {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match self.runtime.get(id).await {
                    Err(Error::InUse) => tokio::time::sleep(Duration::from_millis(10)).await,
                    result => return result.unwrap(),
                }
            }
        })
        .await
        .expect("sandbox disk lock was not released")
    }

    async fn request(&self, expected: &str) -> (UnixStream, String) {
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), self.control.accept())
            .await
            .unwrap()
            .unwrap();
        let mut line = String::new();
        BufReader::new(&mut stream)
            .read_line(&mut line)
            .await
            .unwrap();
        let (command, arg) = line
            .trim_end()
            .split_once(' ')
            .unwrap_or((line.trim_end(), ""));
        assert_eq!(command, expected);
        (stream, arg.to_string())
    }

    async fn ok(&self, command: &str) {
        self.request(command)
            .await
            .0
            .write_all(b"ok\n")
            .await
            .unwrap();
    }

    async fn save(&self, directory: &Path) -> UnixStream {
        self.ok("check").await;
        self.ok("pause").await;
        let (stream, staging) = self.request("save").await;
        fs::write(
            directory.join(staging).join("state.vzvmsave"),
            b"machine state",
        )
        .unwrap();
        stream
    }

    async fn resume(&self) {
        self.ok("resume").await;
        clock(&self.agent, false, Response::Ok).await;
    }
}

#[tokio::test]
async fn unsupported_save_and_fork_leave_the_machine_alone() {
    let (host, mut sandbox) = running().await;
    let (result, ()) = tokio::join!(sandbox.hibernate(), async {
        host.request("check")
            .await
            .0
            .write_all(b"error unsupported device\n")
            .await
            .unwrap();
    });
    assert!(matches!(result, Err(Error::InvalidInput(_))));
    assert!(!sandbox.is_paused());
    let (result, ()) = tokio::join!(sandbox.pause(), host.ok("pause"));
    result.unwrap();
    assert!(matches!(
        host.runtime.fork(&mut sandbox, 1).await,
        Err(Error::InvalidInput(_))
    ));
    for fork in [false, true] {
        let result = host
            .runtime
            .send_memory(&mut sandbox, fork, None, serde_json::Value::Null)
            .await;
        assert!(
            matches!(result, Err(Error::InvalidInput(reason)) if reason.contains("original Mac"))
        );
    }
    assert!(sandbox.is_paused());
    let (result, ()) = tokio::join!(sandbox.hibernate(), async {
        host.ok("check").await;
        host.request("save")
            .await
            .0
            .write_all(b"error save failed\n")
            .await
            .unwrap();
    });
    assert!(result.is_err());
    assert!(sandbox.is_paused());
    assert!(sandbox.screen_socket().is_some());
}

#[tokio::test]
async fn failed_and_cancelled_saves_leave_a_resumable_worker() {
    let (host, mut sandbox) = running().await;
    let dir = sandbox.directory.clone();
    let (result, ()) = tokio::join!(sandbox.hibernate(), async {
        host.save(&dir)
            .await
            .write_all(b"error disk full\n")
            .await
            .unwrap();
        host.resume().await;
    });
    assert!(matches!(result, Err(Error::Memory(_))));
    assert!(!sandbox.is_paused());
    let mut late = tokio::select! {
        stream = host.save(&dir) => stream,
        result = sandbox.hibernate() => panic!("save returned early: {result:?}"),
    };
    assert!(sandbox.is_paused());
    let _ = late.write_all(b"ok\n").await;
    let (result, ()) = tokio::join!(sandbox.resume(), host.resume());
    result.unwrap();
    assert!(!sandbox.is_paused());
    assert_eq!(sandbox.state().unwrap(), State::Running);
    assert!(!dir.join(MEMORY_DIR).exists());
    assert!(
        !fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(".saving-"))
    );
}

#[tokio::test]
async fn native_restore_keeps_a_matching_disk_and_auxiliary_storage_until_ready() {
    let (host, mut sandbox) = running().await;
    let dir = sandbox.directory.clone();
    let memory = dir.join(MEMORY_DIR);
    let (saved, ()) = tokio::join!(sandbox.hibernate(), async {
        host.save(&dir).await.write_all(b"ok\n").await.unwrap();
    });
    saved.unwrap();
    assert_eq!(host.runtime.capacity().macos_running, 0);
    assert!(sandbox.screen_socket().is_none());
    let id = sandbox.id();
    drop(sandbox);
    let mut sandbox = host.reopen(id).await;
    assert!(sandbox.is_hibernated());
    assert!(sandbox.export(Default::default()).await.is_err());
    tokio::select! {
        config = next_boot(host.root.path()) => {
            assert!(config.restore.is_none());
            assert_eq!(config.machine.as_ref(), Some(&memory));
            fs::write(config.disk, "partial restore").unwrap();
        }
        result = sandbox.resume() => panic!("restore returned early: {result:?}"),
    }
    // No libkrun_init, prepare-restore prefix, or restore-ready reply.
    // The manifest must still own the native save until guest readiness.
    let attempt = |reply| async {
        let config = next_boot(host.root.path()).await;
        assert!(config.restore.is_none());
        assert_eq!(config.machine.as_ref(), Some(&memory));
        assert_eq!(config.version, 3);
        let manifest: crate::runtime::Manifest =
            serde_json::from_reader(File::open(dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest.version, MACOS_SAVED);
        assert_eq!(manifest.memory.unwrap().directory, memory);
        for name in STORAGE {
            let path = dir.join(name);
            assert_eq!(fs::read_to_string(&path).unwrap(), name);
            fs::write(path, "after resume").unwrap();
        }
        let agent = UnixListener::bind(config.socket).unwrap();
        clock(&agent, true, reply).await;
    };
    let (failed, ()) = tokio::join!(sandbox.start(), attempt(Response::Error("clock".into())));
    assert!(failed.is_err());
    assert!(sandbox.is_hibernated());
    assert_eq!(
        fs::read(memory.join("state.vzvmsave")).unwrap(),
        b"machine state"
    );
    assert_eq!(host.runtime.capacity().macos_running, 0);
    let (resumed, ()) = tokio::join!(sandbox.resume(), attempt(Response::Ok));
    resumed.unwrap();
    assert!(!memory.exists());
    assert_eq!(
        fs::read_to_string(dir.join("root.raw")).unwrap(),
        "after resume"
    );
    assert_eq!(sandbox.state().unwrap(), State::Running);
    assert_eq!(host.runtime.capacity().macos_running, 1);
    sandbox.force_stop().await.unwrap();
}

#[tokio::test]
async fn a_failed_manifest_commit_does_not_retire_the_original() {
    let (host, mut sandbox) = running().await;
    let dir = sandbox.directory.clone();
    let manifest = dir.join("manifest.json");
    let (result, ()) = tokio::join!(sandbox.hibernate(), async {
        let mut saving = host.save(&dir).await;
        fs::rename(&manifest, dir.join("original")).unwrap();
        fs::create_dir(&manifest).unwrap();
        saving.write_all(b"ok\n").await.unwrap();
        host.resume().await;
    });
    assert!(result.is_err());
    assert!(sandbox.manifest.memory.is_none());
    assert!(!dir.join(MEMORY_DIR).exists());
    assert!(!sandbox.is_paused());
    assert_eq!(sandbox.state().unwrap(), State::Running);
    assert_eq!(host.runtime.capacity().macos_running, 1);
}

#[tokio::test]
async fn only_explicit_stop_discards_a_save_with_a_missing_identity() {
    let (host, mut sandbox) = running().await;
    let dir = sandbox.directory.clone();
    let memory = dir.join(MEMORY_DIR);
    let (saved, ()) = tokio::join!(sandbox.hibernate(), async {
        host.save(&dir).await.write_all(b"ok\n").await.unwrap();
    });
    saved.unwrap();
    fs::remove_file(dir.join("identifier")).unwrap();
    assert!(sandbox.resume().await.is_err());
    assert!(!dir.join("identifier").exists());
    assert!(sandbox.is_hibernated());
    assert!(memory.join("state.vzvmsave").exists());
    fs::write(dir.join("root.raw"), "partial restore").unwrap();
    sandbox.stop().await.unwrap();
    assert!(!memory.exists());
    assert_eq!(
        fs::read_to_string(dir.join("root.raw")).unwrap(),
        "root.raw"
    );
    let id = sandbox.id();
    drop(sandbox);
    assert!(!host.reopen(id).await.is_hibernated());
}

#[tokio::test]
async fn failed_or_cancelled_clock_does_not_hide_a_running_machine() {
    let (host, mut sandbox) = running().await;
    let (paused, ()) = tokio::join!(sandbox.pause(), host.ok("pause"));
    paused.unwrap();
    let (resumed, ()) = tokio::join!(sandbox.resume(), async {
        host.ok("resume").await;
        clock(&host.agent, false, Response::Error("clock failed".into())).await;
    });
    assert!(resumed.is_err());
    assert!(!sandbox.is_paused());
    assert!(sandbox.needs_resume());
    // Retry only the clock. A second VZ resume would block here.
    let (retried, ()) = tokio::join!(sandbox.resume(), clock(&host.agent, false, Response::Ok));
    retried.unwrap();
    assert!(!sandbox.needs_resume());
    let (paused, ()) = tokio::join!(sandbox.pause(), host.ok("pause"));
    paused.unwrap();
    tokio::select! {
        () = async {
            host.ok("resume").await;
            let (mut stream, _) = host.agent.accept().await.unwrap();
            assert!(matches!(receive(&mut stream).await.unwrap(), Request::SetClock { .. }));
        } => {}
        result = sandbox.resume() => panic!("resume finished early: {result:?}"),
    }
    assert!(!sandbox.is_paused());
    assert_eq!(sandbox.state().unwrap(), State::Running);
    let (paused, ()) = tokio::join!(sandbox.pause(), host.ok("pause"));
    paused.unwrap();
    assert!(sandbox.is_paused());
}

#[tokio::test]
async fn persistent_clock_failure_cannot_prevent_stop_or_delete() {
    for delete in [false, true] {
        let (host, mut sandbox) = running().await;
        let (paused, ()) = tokio::join!(sandbox.pause(), host.ok("pause"));
        paused.unwrap();
        let failed_clock = || clock(&host.agent, false, Response::Error("clock failed".into()));
        let (resumed, ()) = tokio::join!(sandbox.resume(), async {
            host.ok("resume").await;
            failed_clock().await;
        });
        assert!(resumed.is_err());
        assert_eq!(host.runtime.capacity().macos_running, 1);
        if delete {
            let (deleted, ()) = tokio::join!(sandbox.delete(), failed_clock());
            deleted.unwrap();
            assert!(!sandbox.directory.exists());
        } else {
            let (stopped, ()) = tokio::join!(sandbox.stop(), failed_clock());
            assert!(matches!(stopped.unwrap(), crate::StopOutcome::Forced));
            assert_eq!(sandbox.state().unwrap(), State::Stopped);
        }
        assert_eq!(host.runtime.capacity().macos_running, 0);
    }
}

async fn hibernated() -> (Fixture, Sandbox) {
    let (host, mut sandbox) = running().await;
    let dir = sandbox.directory.clone();
    let (saved, ()) = tokio::join!(sandbox.hibernate(), async {
        host.save(&dir).await.write_all(b"ok\n").await.unwrap();
    });
    saved.unwrap();
    (host, sandbox)
}

#[tokio::test]
async fn adoption_sweeps_only_unreferenced_native_directories_under_lock() {
    let (host, mut sandbox) = hibernated().await;
    let id = sandbox.id();
    let dir = sandbox.directory.clone();
    let memory = dir.join(MEMORY_DIR);
    let restore = dir.join(".restoring-abc123");
    fs::create_dir(&restore).unwrap();
    fs::write(restore.join("root.raw"), b"abandoned clone").unwrap();
    let staging = dir.join(".saving-abc123");
    fs::create_dir(&staging).unwrap();
    fs::write(staging.join("partial"), b"partial").unwrap();
    assert!(matches!(host.runtime.get(id).await, Err(Error::InUse)));
    assert!(staging.exists());
    assert!(restore.exists());
    drop(sandbox);
    sandbox = host.reopen(id).await;
    assert!(!staging.exists());
    assert!(!restore.exists());
    assert!(sandbox.is_hibernated());
    assert!(memory.join("state.vzvmsave").exists());
    sandbox.stop().await.unwrap();
    drop(sandbox);
    fs::create_dir(&memory).unwrap();
    fs::write(memory.join("state.vzvmsave"), b"unpublished").unwrap();
    fs::create_dir(&staging).unwrap();
    fs::create_dir(dir.join("keep")).unwrap();
    std::os::unix::fs::symlink(dir.join("keep"), dir.join(".saving-link")).unwrap();
    let adopted = host.reopen(id).await;
    assert!(!adopted.is_hibernated());
    assert!(!memory.exists());
    assert!(!staging.exists());
    assert!(dir.join("keep").is_dir());
    assert!(dir.join(".saving-link").is_symlink());
}

#[tokio::test]
async fn failed_sync_after_consume_keeps_the_guest_running_and_defers_reclamation() {
    let (host, mut sandbox) = hibernated().await;
    let dir = sandbox.directory.clone();
    let memory = dir.join(MEMORY_DIR);
    let (restored, ()) = tokio::join!(
        sandbox.restore_native_with(None, |_| Err(std::io::Error::from_raw_os_error(libc::EIO))),
        async {
            let config = next_boot(host.root.path()).await;
            let agent = UnixListener::bind(config.socket).unwrap();
            clock(&agent, true, Response::Ok).await;
        }
    );
    restored.unwrap();
    assert_eq!(sandbox.state().unwrap(), State::Running);
    assert_eq!(host.runtime.capacity().macos_running, 1);
    assert!(sandbox.take_restore_error().is_none());
    assert!(sandbox.manifest.memory.is_none());
    assert!(memory.join("state.vzvmsave").exists());
    sandbox.force_stop().await.unwrap();
    let id = sandbox.id();
    drop(sandbox);
    let adopted = host.reopen(id).await;
    assert!(!adopted.is_hibernated());
    assert!(!memory.exists());
}

#[tokio::test]
async fn deletion_needs_neither_the_saved_clones_nor_a_rebuilt_disk() {
    let (host, mut sandbox) = hibernated().await;
    let dir = sandbox.directory.clone();
    fs::remove_file(dir.join(MEMORY_DIR).join("aux.img")).unwrap();
    assert!(sandbox.stop().await.is_err());
    assert!(sandbox.is_hibernated());
    sandbox.delete().await.unwrap();
    assert_eq!(sandbox.state().unwrap(), State::Deleted);
    assert!(!dir.exists());
    assert!(host.runtime.list().await.unwrap().is_empty());
}

#[tokio::test]
async fn only_committed_native_hibernation_resets_established_tunnels() {
    let (tx, mut records) = tokio::sync::mpsc::unbounded_channel();
    let (host, mut sandbox) = running_with_sink(Some(crate::AccessSink::new(move |_, record| {
        tx.send(record).unwrap();
    })))
    .await;
    sandbox
        .set_network(crate::Network::HttpConnect(
            crate::HttpConnectPolicy::allowlist(["93.184.216.155"]).unwrap(),
        ))
        .unwrap();
    let socket = sandbox
        .native_vm()
        .unwrap()
        .socket
        .with_file_name("egress.sock");
    let mut tunnel =
        crate::egress::tests::established_echo_tunnel(&socket, "93.184.216.155:443").await;
    let dir = sandbox.directory.clone();
    let (failed, ()) = tokio::join!(sandbox.hibernate(), async {
        host.save(&dir)
            .await
            .write_all(b"error disk full\n")
            .await
            .unwrap();
        host.resume().await;
    });
    assert!(failed.is_err());
    tunnel.write_all(b"ping").await.unwrap();
    let mut reply = [0; 4];
    tunnel.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"ping");
    let (saved, ()) = tokio::join!(sandbox.hibernate(), async {
        host.save(&dir).await.write_all(b"ok\n").await.unwrap();
    });
    saved.unwrap();
    let record = records.try_recv().unwrap();
    assert_eq!(record.decision, crate::AccessDecision::Reset);
    assert_eq!((record.bytes_in, record.bytes_out), (8, 8));
    assert!(records.try_recv().is_err());
}
