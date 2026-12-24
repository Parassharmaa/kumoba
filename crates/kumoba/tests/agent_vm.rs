use kumoba::{
    Command, DiskMode, HttpConnectPolicy, Network, Runtime, RuntimeConfig, SandboxConfig,
    SecretStore, Termination,
};
use std::{os::unix::fs::PermissionsExt, path::PathBuf, time::Duration};

fn required(name: &str) -> PathBuf {
    std::env::var_os(name)
        .unwrap_or_else(|| panic!("set {name}; see scripts/test-vm.sh"))
        .into()
}

fn shell(script: &str) -> Command {
    Command::new("/bin/sh")
        .args(["-c", script])
        .timeout(Duration::from_secs(20))
}

#[tokio::test]
#[ignore = "requires a host worker, libkrunfw and a test image; run scripts/test-vm.sh"]
#[allow(clippy::too_many_lines)]
async fn agent_operations_survive_timeouts_aborts_and_run_concurrently()
-> Result<(), Box<dyn std::error::Error>> {
    let state = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let runtime = Runtime::open(RuntimeConfig::for_host(
        required("KUMOBA_TEST_WORKER"),
        state.path(),
    )?)
    .await?;
    let mut config = SandboxConfig::new(required("KUMOBA_TEST_IMAGE"));
    config.vcpus = 2;
    config.memory_mib = 512;
    let mut sandbox = runtime.create(config).await?;
    sandbox.start().await?;
    let agent = sandbox.agent()?;

    let slow = agent.clone();
    let fast = agent.clone();
    let started = std::time::Instant::now();
    let (slow_out, fast_out) = tokio::join!(
        async move {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let summary = slow
                .exec_streamed(shell("sleep 2; echo slow"), &mut out, &mut err)
                .await;
            (summary, out)
        },
        async move {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let summary = fast
                .exec_streamed(shell("echo fast"), &mut out, &mut err)
                .await;
            (summary, out, started.elapsed())
        }
    );
    assert_eq!(slow_out.0?.termination, Termination::Exited(0));
    assert_eq!(slow_out.1, b"slow\n");
    let (fast_summary, fast_bytes, fast_elapsed) = fast_out;
    assert_eq!(fast_summary?.termination, Termination::Exited(0));
    assert_eq!(fast_bytes, b"fast\n");
    assert!(
        fast_elapsed < Duration::from_secs(2),
        "fast exec waited for slow exec"
    );

    let mut out = Vec::new();
    let mut err = Vec::new();
    let timed = agent
        .exec_streamed(
            Command::new("/bin/sh")
                .args(["-c", "echo $$ > /tmp/timed.pid; sleep 30"])
                .timeout(Duration::from_secs(1)),
            &mut out,
            &mut err,
        )
        .await?;
    assert_eq!(timed.termination, Termination::TimedOut);

    let aborted = agent.clone();
    let task = tokio::spawn(async move {
        let mut out = Vec::new();
        let mut err = Vec::new();
        aborted
            .exec_streamed(
                shell("echo $$ > /tmp/aborted.pid; sleep 30"),
                &mut out,
                &mut err,
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(800)).await;
    task.abort();
    let _ = task.await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let mut out = Vec::new();
    let mut err = Vec::new();
    let alive = agent
        .exec_streamed(
            shell("for f in /tmp/timed.pid /tmp/aborted.pid; do kill -0 $(cat $f) 2>/dev/null && echo alive || echo gone; done"),
            &mut out,
            &mut err,
        )
        .await?;
    assert_eq!(alive.termination, Termination::Exited(0));
    assert_eq!(String::from_utf8(out)?, "gone\ngone\n");

    let started = std::time::Instant::now();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let detached = agent
        .exec_streamed(
            shell("sleep 30 & echo $! > /tmp/bg.pid; echo started"),
            &mut out,
            &mut err,
        )
        .await?;
    assert_eq!(detached.termination, Termination::Exited(0));
    assert_eq!(out, b"started\n");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "exec waited for background child"
    );
    let mut out = Vec::new();
    let mut err = Vec::new();
    agent
        .exec_streamed(
            shell("kill -0 $(cat /tmp/bg.pid) && echo alive"),
            &mut out,
            &mut err,
        )
        .await?;
    assert_eq!(out, b"alive\n");

    let payload: Vec<u8> = (0..3 * 1024 * 1024 + 17)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    agent
        .write_all("/home/kumoba/deep/dir/data.bin", &payload, Some("kumoba"))
        .await?;
    let back = agent
        .read_all(
            "/home/kumoba/deep/dir/data.bin",
            16 * 1024 * 1024,
            Some("kumoba"),
        )
        .await?;
    assert_eq!(back, payload);
    let entries = agent.list("/home/kumoba/deep", Some("kumoba")).await?;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "dir");

    let mut out = Vec::new();
    let mut err = Vec::new();
    let whoami = agent
        .exec_streamed(
            shell("id -un; echo $HOME; stat -c %U /home/kumoba/deep/dir/data.bin").user("kumoba"),
            &mut out,
            &mut err,
        )
        .await?;
    assert_eq!(whoami.termination, Termination::Exited(0));
    assert_eq!(String::from_utf8(out)?, "kumoba\n/home/kumoba\nkumoba\n");

    sandbox.delete().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires a host worker, libkrunfw and a test image; run scripts/test-vm.sh"]
async fn a_killed_layer_sandbox_boots_again_with_its_synced_writes()
-> Result<(), Box<dyn std::error::Error>> {
    let state = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let mut runtime_config = RuntimeConfig::for_host(required("KUMOBA_TEST_WORKER"), state.path())?;
    runtime_config.disk_mode = Some(DiskMode::Layer);
    let runtime = Runtime::open(runtime_config).await?;
    assert_eq!(runtime.disk_mode(), DiskMode::Layer);
    let mut config = SandboxConfig::new(required("KUMOBA_TEST_IMAGE"));
    config.memory_mib = 512;
    let mut sandbox = runtime.create(config).await?;
    for round in 0..3 {
        sandbox.start().await?;
        let written = sandbox
            .exec(shell(&format!(
                "mkdir -p /workspace && echo kept-{round} > /workspace/kept-{round} && dd if=/dev/urandom of=/workspace/bulk-{round} bs=1M count=16 2>/dev/null && sync && sha256sum /workspace/bulk-{round} > /workspace/bulk-{round}.sum && sync && dd if=/dev/zero of=/workspace/unsynced bs=1M count=8 2>/dev/null"
            )))
            .await?;
        assert!(written.success(), "{written:?}");
        sandbox.force_stop().await?;
    }
    sandbox.start().await?;
    let check = sandbox
        .exec(shell(
            "cat /workspace/kept-0 /workspace/kept-1 /workspace/kept-2 && cd /workspace && sha256sum -c bulk-0.sum bulk-1.sum bulk-2.sum >/dev/null && echo sums-ok",
        ))
        .await?;
    assert!(check.success(), "{check:?}");
    assert_eq!(check.stdout, b"kept-0\nkept-1\nkept-2\nsums-ok\n");
    sandbox.stop().await?;
    let snapshot = sandbox.snapshot().await?;
    let mut restored = runtime.restore(&snapshot).await?;
    restored.start().await?;
    let copied = restored
        .exec(shell("cat /workspace/kept-2 && cd /workspace && sha256sum -c bulk-2.sum >/dev/null && echo sums-ok"))
        .await?;
    assert_eq!(copied.stdout, b"kept-2\nsums-ok\n");
    restored.delete().await?;
    sandbox.delete().await?;
    runtime.delete_snapshot(&snapshot).await?;
    Ok(())
}

fn proxy_connect(target: &str) -> Command {
    shell(&format!(
        "printf 'CONNECT {target} HTTP/1.1\\r\\n\\r\\n' | nc -w 3 127.0.0.1 3128 | head -c 12"
    ))
}

#[tokio::test]
#[ignore = "requires a host worker, libkrunfw and a test image; run scripts/test-vm.sh"]
async fn a_sandbox_started_blocked_opens_its_network_while_started()
-> Result<(), Box<dyn std::error::Error>> {
    let state = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let mut runtime_config = RuntimeConfig::for_host(required("KUMOBA_TEST_WORKER"), state.path())?;
    runtime_config.secret_store = Some(SecretStore::new());
    let runtime = Runtime::open(runtime_config).await?;
    let mut config = SandboxConfig::new(required("KUMOBA_TEST_IMAGE"));
    config.memory_mib = 512;
    let mut sandbox = runtime.create(config).await?;
    sandbox.start().await?;

    for target in ["example.com:443", "169.254.169.254:80"] {
        let refused = sandbox.exec(proxy_connect(target)).await?;
        assert_eq!(refused.stdout, b"HTTP/1.1 403", "{target}: {refused:?}");
    }
    let direct = sandbox
        .exec(shell(
            "nc -w 3 93.184.216.34 443 </dev/null && echo reached || echo unreachable",
        ))
        .await?;
    assert_eq!(direct.stdout, b"unreachable\n", "{direct:?}");

    sandbox.set_network(Network::HttpConnect(HttpConnectPolicy::allowlist([
        "example.com",
    ])?))?;
    let allowed = sandbox.exec(proxy_connect("example.com:443")).await?;
    assert!(
        allowed.stdout.starts_with(b"HTTP/1.1 ") && allowed.stdout != b"HTTP/1.1 403",
        "{allowed:?}"
    );
    let unlisted = sandbox.exec(proxy_connect("example.org:443")).await?;
    assert_eq!(unlisted.stdout, b"HTTP/1.1 403", "{unlisted:?}");
    let trust = sandbox
        .exec(shell("test -s /tmp/kumoba-ca-bundle.pem && echo trusted"))
        .await?;
    assert_eq!(trust.stdout, b"trusted\n", "{trust:?}");

    sandbox.set_network(Network::Disabled)?;
    let blocked = sandbox.exec(proxy_connect("example.com:443")).await?;
    assert_eq!(blocked.stdout, b"HTTP/1.1 403", "{blocked:?}");
    sandbox.delete().await?;
    Ok(())
}

async fn read(
    sandbox: &mut kumoba::Sandbox,
    script: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let output = sandbox.exec(shell(script)).await.map_err(|error| {
        format!(
            "guest command {script:?} failed in {}: {error}",
            sandbox.id()
        )
    })?;
    assert_eq!(
        output.termination,
        Termination::Exited(0),
        "{script}: {output:?}"
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

// The bundled ARM kernel uses DT and disables CONFIG_VIRT_DRIVERS.
// The ACPI generation ID and its reserved page are x86_64-only.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
// Only add_vmfork_randomness emits this notice. The fork agent's entropy
// ioctls cannot satisfy this check. The GED handler runs asynchronously.
async fn expect_vm_reseeds(
    sandbox: &mut kumoba::Sandbox,
    expected: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let script = "dmesg | grep -c 'crng reseeded due to virtual machine fork' || true";
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let count = read(sandbox, script).await?.parse::<usize>()?;
        if count >= expected || std::time::Instant::now() >= deadline {
            assert_eq!(count, expected, "VMGenID reseeds in {}", sandbox.id());
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn saved_generation(
    state: &std::path::Path,
    sandbox: &kumoba::Sandbox,
) -> std::io::Result<[u8; 16]> {
    use std::os::unix::fs::FileExt;

    // The first RAM region starts at GPA and file offset zero. Read the
    // reserved page below the RSDP without granting the guest /dev/mem access.
    let image = state
        .join("sandboxes")
        .join(sandbox.id().to_string())
        .join("memory/memory.img");
    let mut id = [0; 16];
    std::fs::File::open(image)?.read_exact_at(&mut id, 0xdf000)?;
    assert_ne!(id, [0; 16]);
    Ok(id)
}

#[cfg(target_arch = "aarch64")]
#[tokio::test]
#[ignore = "requires a host worker, libkrunfw and a test image; run scripts/test-vm.sh"]
async fn every_arm_vcpu_boots_and_takes_its_own_timer_interrupts()
-> Result<(), Box<dyn std::error::Error>> {
    let state = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let runtime = Runtime::open(RuntimeConfig::for_host(
        required("KUMOBA_TEST_WORKER"),
        state.path(),
    )?)
    .await?;
    for vcpus in [1u8, 2, 4] {
        let mut config = SandboxConfig::new(required("KUMOBA_TEST_IMAGE"));
        config.vcpus = vcpus;
        config.memory_mib = 512;
        let mut sandbox = runtime.create(config).await?;
        sandbox.start().await?;
        assert_eq!(read(&mut sandbox, "nproc").await?, vcpus.to_string());
        let timers = read(
            &mut sandbox,
            "awk '/arch_timer/ { print; exit }' /proc/interrupts",
        )
        .await?;
        let counts: Vec<u64> = timers
            .split_whitespace()
            .skip(1)
            .map_while(|field| field.parse().ok())
            .collect();
        assert_eq!(counts.len(), usize::from(vcpus), "{timers}");
        assert!(counts.iter().all(|&count| count > 0), "{timers}");
        sandbox.stop().await?;
        assert!(sandbox.take_exit().is_some_and(|exit| exit.clean()));
        sandbox.delete().await?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires a host worker, libkrunfw and a test image; run scripts/test-vm.sh"]
async fn a_guest_reset_is_not_a_clean_exit() -> Result<(), Box<dyn std::error::Error>> {
    let state = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let runtime = Runtime::open(RuntimeConfig::for_host(
        required("KUMOBA_TEST_WORKER"),
        state.path(),
    )?)
    .await?;
    let mut config = SandboxConfig::new(required("KUMOBA_TEST_IMAGE"));
    config.memory_mib = 512;
    let mut sandbox = runtime.create(config).await?;
    sandbox.start().await?;
    // Reset after the command returns. A command that loses its connection makes
    // the host kill the worker, which would hide the worker's own exit.
    read(
        &mut sandbox,
        "setsid sh -c 'sleep 0.3; reboot -f' </dev/null >/dev/null 2>&1 &",
    )
    .await?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while sandbox.state()? == kumoba::State::Running && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let exit = sandbox.take_exit().expect("the worker did not exit");
    let code = exit
        .status
        .as_ref()
        .ok()
        .and_then(std::process::ExitStatus::code);
    assert_eq!(code, Some(125), "{exit:?}");
    // Other worker failures use the same code, so check the reported reason.
    let log = std::fs::read_to_string(
        state
            .path()
            .join("sandboxes")
            .join(sandbox.id().to_string())
            .join("worker.log"),
    )?;
    assert!(
        log.contains("guest requested a system reset"),
        "{exit:?}: {log}"
    );
    sandbox.delete().await?;
    Ok(())
}

fn number(text: &str) -> f64 {
    text.split_whitespace().next().unwrap().parse().unwrap()
}

#[tokio::test]
#[ignore = "requires a host worker, libkrunfw and a test image; run scripts/test-vm.sh"]
#[allow(clippy::too_many_lines)]
async fn paused_hibernated_and_forked_sandboxes_keep_their_memory()
-> Result<(), Box<dyn std::error::Error>> {
    const CYCLES: usize = 10;
    let state = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let mut runtime_config = RuntimeConfig::for_host(required("KUMOBA_TEST_WORKER"), state.path())?;
    runtime_config.max_running = 3;
    let runtime = Runtime::open(runtime_config).await?;
    let mut config = SandboxConfig::new(required("KUMOBA_TEST_IMAGE"));
    config.vcpus = 2;
    config.memory_mib = 512;
    let mut sandbox = runtime.create(config).await?;
    sandbox.start().await?;
    // The reader can run at any point after restore. Publish the counter
    // by rename so it never sees an empty file between truncate and write.
    read(
        &mut sandbox,
        "mkdir -p /mnt/ram && mount -t tmpfs ram /mnt/ram && echo parent > /mnt/ram/marker \
         && echo 0123456789abcdef0123456789abcdef > /etc/machine-id \
         && setsid sh -c 'echo $$ > /mnt/ram/pid; i=0; while true; do i=$((i+1)); echo $i > /mnt/ram/next && mv /mnt/ram/next /mnt/ram/count || exit 1; sleep 0.1; done' \
            </dev/null >/dev/null 2>&1 & sleep 1; cat /mnt/ram/pid",
    )
    .await?;
    let pid = read(&mut sandbox, "cat /mnt/ram/pid").await?;
    assert_ne!(pid, "");
    let alive = format!("kill -0 {pid} && cat /mnt/ram/count");

    let timer = std::time::Instant::now();
    sandbox.pause().await?;
    eprintln!("pause took {:?}", timer.elapsed());
    assert!(sandbox.is_paused());
    tokio::time::sleep(Duration::from_secs(1)).await;
    let timer = std::time::Instant::now();
    sandbox.resume().await?;
    eprintln!("resume took {:?}", timer.elapsed());
    assert!(!sandbox.is_paused());
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    expect_vm_reseeds(&mut sandbox, 0).await?;
    let counted = number(&read(&mut sandbox, &alive).await?);
    assert!(counted > 0.0);

    assert_eq!(
        read(&mut sandbox, "cat /sys/devices/system/cpu/online").await?,
        "0-1"
    );
    let uptime = number(&read(&mut sandbox, "cat /proc/uptime").await?);
    let timer = std::time::Instant::now();
    sandbox.hibernate().await?;
    eprintln!("hibernate took {:?}", timer.elapsed());
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let mut generations = std::collections::BTreeSet::new();
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    generations.insert(saved_generation(state.path(), &sandbox)?);
    let saved = std::fs::read_dir(
        state
            .path()
            .join("sandboxes")
            .join(sandbox.id().to_string())
            .join("memory"),
    )?
    .map(|entry| {
        entry.map(|entry| std::os::unix::fs::MetadataExt::blocks(&entry.metadata().unwrap()) * 512)
    })
    .sum::<Result<u64, _>>()?;
    eprintln!("saved memory uses {} MiB on disk", saved >> 20);
    assert_eq!(sandbox.state()?, kumoba::State::Stopped);
    assert!(sandbox.is_hibernated());
    assert!(matches!(
        sandbox.snapshot().await,
        Err(kumoba::Error::InvalidInput(_))
    ));
    tokio::time::sleep(Duration::from_secs(2)).await;
    let timer = std::time::Instant::now();
    sandbox.resume().await?;
    eprintln!("restore from hibernation took {:?}", timer.elapsed());
    assert!(!sandbox.is_hibernated());
    assert_eq!(sandbox.take_restore_error(), None);
    assert_eq!(read(&mut sandbox, "cat /mnt/ram/marker").await?, "parent");
    tokio::time::sleep(Duration::from_millis(500)).await;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    expect_vm_reseeds(&mut sandbox, 1).await?;
    let after = number(&read(&mut sandbox, &alive).await?);
    assert!(
        after > counted,
        "the counter did not continue: {counted} then {after}"
    );
    let restored_uptime = number(&read(&mut sandbox, "cat /proc/uptime").await?);
    assert!(
        restored_uptime >= uptime,
        "the guest booted again: uptime {uptime} then {restored_uptime}"
    );
    #[cfg(target_arch = "aarch64")]
    assert!(
        restored_uptime - uptime < 2.0,
        "virtual counter included the two seconds spent hibernated"
    );
    let guest_clock = number(&read(&mut sandbox, "date +%s").await?);
    let host_clock = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs_f64();
    assert!(
        (guest_clock - host_clock).abs() < 5.0,
        "guest clock {guest_clock}, host {host_clock}"
    );
    assert_eq!(
        read(
            &mut sandbox,
            "echo written > /root/after && cat /root/after"
        )
        .await?,
        "written"
    );
    for cycle in 1..=CYCLES {
        eprintln!("memory cycle {cycle}: hibernating");
        sandbox.hibernate().await?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        assert!(generations.insert(saved_generation(state.path(), &sandbox)?));
        eprintln!("memory cycle {cycle}: restoring");
        sandbox.resume().await?;
        if let Some(error) = sandbox.take_restore_error() {
            let log = std::fs::read_to_string(
                state
                    .path()
                    .join("sandboxes")
                    .join(sandbox.id().to_string())
                    .join("worker-restore.log"),
            )
            .unwrap_or_default();
            panic!("restore {cycle} fell back to a cold boot: {error}\n{log}");
        }
        assert_eq!(read(&mut sandbox, "cat /mnt/ram/marker").await?, "parent");
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        expect_vm_reseeds(&mut sandbox, cycle + 1).await?;
        let again = number(&read(&mut sandbox, &alive).await?);
        assert!(
            again > counted,
            "cycle {cycle}: the counter stopped at {again}"
        );
    }

    let timer = std::time::Instant::now();
    eprintln!("memory cycles complete, forking into two children");
    let mut children = runtime.fork(&mut sandbox, 2).await?;
    eprintln!("fork into 2 took {:?}", timer.elapsed());
    assert_eq!(children.len(), 2);
    assert_eq!(read(&mut sandbox, "cat /mnt/ram/marker").await?, "parent");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    expect_vm_reseeds(&mut sandbox, CYCLES + 1).await?;
    let parent_id = read(&mut sandbox, "cat /etc/machine-id").await?;
    let mut identities = std::collections::BTreeSet::new();
    for (index, child) in children.iter_mut().enumerate() {
        assert_eq!(read(child, "cat /mnt/ram/marker").await?, "parent");
        assert_eq!(read(child, "cat /root/after").await?, "written");
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        expect_vm_reseeds(child, CYCLES + 2).await?;
        let child_count = number(&read(child, &alive).await?);
        assert!(child_count >= counted);
        let id = read(child, "cat /etc/machine-id").await?;
        assert_ne!(id, parent_id);
        identities.insert(id);
        read(
            child,
            &format!("echo child{index} > /mnt/ram/marker && echo child{index} > /root/own"),
        )
        .await?;
    }
    assert_eq!(identities.len(), 2);
    assert_eq!(
        read(&mut children[0], "cat /mnt/ram/marker").await?,
        "child0"
    );
    assert_eq!(
        read(&mut children[1], "cat /mnt/ram/marker").await?,
        "child1"
    );
    assert_eq!(
        read(
            &mut sandbox,
            "cat /mnt/ram/marker; test -e /root/own || echo none"
        )
        .await?,
        "parent\nnone"
    );

    for child in &mut children {
        child.hibernate().await?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        assert!(generations.insert(saved_generation(state.path(), child)?));
    }
    sandbox.hibernate().await?;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    assert!(generations.insert(saved_generation(state.path(), &sandbox)?));
    let image = state
        .path()
        .join("sandboxes")
        .join(sandbox.id().to_string())
        .join("memory/memory.img");
    // kumoba-vmm validates memory.img, manifest.json (v4), and vmstate.json
    // behind its Verus-verified restore barrier before RESTORE_READY, so any
    // damaged checkpoint is rejected with saved memory retained intact.
    for file in ["memory.img", "manifest.json", "vmstate.json"] {
        let path = image.with_file_name(file);
        let original = image.with_file_name("original");
        std::fs::rename(&path, &original)?;
        if file == "manifest.json" {
            let mut header: serde_json::Value = serde_json::from_slice(&std::fs::read(&original)?)?;
            assert_eq!(header["manifest_version"], 4);
            assert_eq!(header["vmm"], "kumoba-vmm");
            header["manifest_version"] = 3.into();
            std::fs::write(&path, serde_json::to_vec(&header)?)?;
        } else if file == "vmstate.json" {
            let mut state: serde_json::Value = serde_json::from_slice(&std::fs::read(&original)?)?;
            state["vcpus"] = serde_json::json!([]);
            std::fs::write(&path, serde_json::to_vec(&state)?)?;
        } else {
            std::fs::File::create(&path)?.set_len(4096)?;
        }
        let error = sandbox.resume().await.unwrap_err();
        assert!(
            error.to_string().contains("saved memory retained"),
            "{error}"
        );
        assert!(sandbox.is_hibernated());
        std::fs::rename(original, &path)?;
    }
    // Kumoba 0.24.0 did not save the pointer-authentication keys on macOS.
    #[cfg(target_os = "macos")]
    {
        let path = image.with_file_name("vmstate.json");
        let original = std::fs::read(&path)?;
        let mut state: serde_json::Value = serde_json::from_slice(&original)?;
        for vcpu in state["vcpus"].as_array_mut().unwrap() {
            let registers = vcpu["sys_regs"].as_array_mut().unwrap();
            registers
                .retain(|register| !(0xc108..=0xc119).contains(&register[0].as_u64().unwrap()));
        }
        std::fs::write(&path, serde_json::to_vec(&state)?)?;
        let error = sandbox.resume().await.unwrap_err().to_string();
        assert!(error.contains("saved memory retained"), "{error}");
        assert!(sandbox.is_hibernated());
        std::fs::write(&path, original)?;
    }
    sandbox.resume().await?;
    assert_eq!(sandbox.take_restore_error(), None);
    assert_eq!(read(&mut sandbox, "cat /mnt/ram/marker").await?, "parent");
    assert!(number(&read(&mut sandbox, &alive).await?) > after);
    sandbox.hibernate().await?;
    sandbox.stop().await?;
    assert!(!sandbox.is_hibernated());
    sandbox.start().await?;
    assert!(number(&read(&mut sandbox, "cat /proc/uptime").await?) < restored_uptime);
    assert_eq!(
        read(&mut sandbox, "test -e /mnt/ram/marker || echo gone").await?,
        "gone"
    );

    for mut child in children {
        child.delete().await?;
    }
    sandbox.delete().await?;
    Ok(())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
#[ignore = "requires x86_64 KVM and Landlock ABI 3; run scripts/test-vm.sh"]
#[allow(clippy::too_many_lines)]
async fn mounted_folders_keep_handles_and_access_across_restore_and_fork()
-> Result<(), Box<dyn std::error::Error>> {
    use std::fs;
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir()?;
    let root = fs::canonicalize(temp.path())?;
    let state = root.join("state");
    let input = root.join("input");
    let output = root.join("output");
    fs::create_dir(&input)?;
    fs::create_dir(&output)?;
    fs::write(input.join("lines"), "first\nsecond\nthird\n")?;
    fs::write(root.join("outside"), "private")?;
    symlink(root.join("outside"), output.join("escape"))?;
    let mut host = RuntimeConfig::for_host(required("KUMOBA_TEST_WORKER"), &state)?;
    host.max_running = 3;
    let runtime = Runtime::open(host).await?;
    let mut config = SandboxConfig::new(required("KUMOBA_TEST_IMAGE"));
    config.mounts = vec![
        kumoba::HostMount {
            source: input.clone(),
            target: "/workspace/in".into(),
            read_only: true,
        },
        kumoba::HostMount {
            source: output.clone(),
            target: "/workspace/out".into(),
            read_only: false,
        },
    ];
    let mut parent = runtime.create(config).await?;
    parent.start().await?;
    // Only the first boot opens these files. The shell blocks between
    // requests with an advanced input offset and a writable output handle.
    let setup = r#"
        mkdir -p /mnt/ram && mount -t tmpfs ram /mnt/ram || exit 1
        setsid sh -ec '
            exec 3</workspace/in/lines 4>/workspace/out/log
            cd /workspace/out
            while read -r line <&3; do
                echo "$line" >&4
                echo "$line" > /mnt/ram/result
                while [ ! -f /mnt/ram/go ]; do sleep 0.05; done
                rm /mnt/ram/go
            done
        ' </dev/null >/dev/null 2>&1 &
        until test -s /mnt/ram/result; do sleep 0.05; done
        cat /mnt/ram/result
    "#;
    assert_eq!(read(&mut parent, setup).await?, "first");
    let advance = "rm /mnt/ram/result && touch /mnt/ram/go && \
        until test -s /mnt/ram/result; do sleep 0.05; done; cat /mnt/ram/result";
    let protection = r#"
        cd /workspace || exit 1
        if echo bad > in/lines || touch in/new || rm in/lines; then exit 1; fi
        # A guest remount cannot enable writes at the server.
        mount -t virtiofs -o remount,rw kumoba-0 /workspace/in || exit 1
        grep -Eq ' /workspace/in virtiofs rw(,| )' /proc/mounts || exit 1
        if echo bad > in/lines || touch in/new || rm in/lines; then exit 1; fi
        test "$(grep -c ' /workspace/in ' /proc/mounts)" = 1 &&
        test "$(grep -c ' /workspace/out ' /proc/mounts)" = 1 &&
        test "$(cat in/lines | head -1)" = first &&
        ! cat out/escape
    "#;
    read(&mut parent, protection).await?;
    parent.hibernate().await?;
    let id = parent.id();
    let generation = saved_generation(&state, &parent)?;
    drop(parent);

    fs::rename(&input, root.join("original"))?;
    let mut parent = runtime.get(id).await?;
    assert!(parent.set_mounts(vec![]).is_err());
    assert!(parent.resume().await.is_err());
    fs::create_dir(&input)?;
    assert!(
        parent
            .resume()
            .await
            .unwrap_err()
            .to_string()
            .contains("host folder identity changed")
    );
    fs::remove_dir(&input)?;
    symlink(root.join("original"), &input)?;
    assert!(parent.resume().await.is_err());
    fs::remove_file(&input)?;
    fs::rename(root.join("original"), &input)?;

    // The grant is now valid, but a descriptor refers to a missing,
    // replaced or redirected file. All three failures precede commit.
    let log = output.join("log");
    fs::rename(&log, root.join("saved"))?;
    let failure = parent.resume().await.unwrap_err();
    assert!(
        failure.to_string().contains("saved memory retained"),
        "{failure}"
    );
    fs::write(&log, "replacement")?;
    assert!(parent.resume().await.is_err());
    assert_eq!(fs::read_to_string(&log)?, "replacement");
    fs::remove_file(&log)?;
    symlink(root.join("outside"), &log)?;
    assert!(parent.resume().await.is_err());
    assert!(parent.is_hibernated());
    assert_eq!(saved_generation(&state, &parent)?, generation);
    fs::remove_file(&log)?;
    fs::rename(root.join("saved"), &log)?;
    parent.resume().await?;
    expect_vm_reseeds(&mut parent, 1).await?;
    assert_eq!(read(&mut parent, advance).await?, "second");
    assert_eq!(fs::read_to_string(&log)?, "first\nsecond\n");
    read(&mut parent, protection).await?;

    // A failed capture must return the parent's original live descriptors.
    fs::rename(&log, root.join("held"))?;
    assert!(runtime.fork(&mut parent, 1).await.is_err());
    fs::rename(root.join("held"), &log)?;
    assert_eq!(read(&mut parent, "cat /mnt/ram/result").await?, "second");
    let children = runtime.fork(&mut parent, 2).await?;
    for (i, mut child) in children.into_iter().enumerate() {
        assert_eq!(child.config().mounts, parent.config().mounts);
        expect_vm_reseeds(&mut child, 2).await?;
        assert_eq!(read(&mut child, advance).await?, "third");
        read(&mut child, protection).await?;
        read(&mut child, &format!("echo child > /workspace/out/child{i}")).await?;
        assert_eq!(
            read(&mut parent, &format!("cat /workspace/out/child{i}")).await?,
            "child"
        );
        child.delete().await?;
    }
    assert_eq!(read(&mut parent, advance).await?, "third");
    assert_eq!(fs::read_to_string(&log)?, "first\nsecond\nthird\n");
    assert_eq!(
        fs::read_to_string(input.join("lines"))?,
        "first\nsecond\nthird\n"
    );
    assert!(!input.join("new").exists());
    assert_eq!(fs::read_to_string(root.join("outside"))?, "private");
    parent.delete().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires a host worker, libkrunfw and a test image; run scripts/test-vm.sh"]
async fn layer_discard_reclaims_host_disk_space() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::MetadataExt;

    let state = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let mut runtime_config = RuntimeConfig::for_host(required("KUMOBA_TEST_WORKER"), state.path())?;
    runtime_config.disk_mode = Some(DiskMode::Layer);
    let runtime = Runtime::open(runtime_config).await?;
    assert_eq!(runtime.disk_mode(), DiskMode::Layer);

    let mut config = SandboxConfig::new(required("KUMOBA_TEST_IMAGE"));
    config.memory_mib = 512;
    let mut sandbox = runtime.create(config).await?;
    sandbox.start().await?;

    let mounts = sandbox
        .exec(shell("awk '$2 == \"/\" { print $4 }' /proc/mounts"))
        .await?;
    assert!(mounts.success(), "{mounts:?}");
    let mount_opts = String::from_utf8(mounts.stdout)?;
    assert!(
        mount_opts.trim().split(',').any(|opt| opt == "discard"),
        "expected root filesystem mounted with discard, got: {mount_opts:?}"
    );

    let layer_path = state
        .path()
        .join("sandboxes")
        .join(sandbox.id().to_string())
        .join("root.qcow2");
    let initial_bytes = std::fs::metadata(&layer_path)?.blocks() * 512;

    let write = sandbox
        .exec(shell(
            "mkdir -p /workspace && dd if=/dev/urandom of=/workspace/big.bin bs=1M count=48 2>/dev/null && sync",
        ))
        .await?;
    assert!(write.success(), "{write:?}");
    let after_write_bytes = std::fs::metadata(&layer_path)?.blocks() * 512;
    assert!(
        after_write_bytes >= initial_bytes + 32 * 1024 * 1024,
        "expected root.qcow2 allocated blocks to grow: initial={initial_bytes}, after_write={after_write_bytes}"
    );

    let delete = sandbox
        .exec(shell("rm -f /workspace/big.bin && sync"))
        .await?;
    assert!(delete.success(), "{delete:?}");
    let after_delete_bytes = std::fs::metadata(&layer_path)?.blocks() * 512;
    assert!(
        after_delete_bytes + 24 * 1024 * 1024 <= after_write_bytes,
        "expected root.qcow2 allocated blocks to shrink after guest rm+sync: after_write={after_write_bytes}, after_delete={after_delete_bytes}"
    );

    // Ensure the layer remains completely healthy across stop/restart after hole punching.
    sandbox.stop().await?;
    sandbox.start().await?;
    let verify = sandbox
        .exec(shell("echo healthy > /workspace/ok && cat /workspace/ok"))
        .await?;
    assert!(verify.success(), "{verify:?}");
    assert_eq!(verify.stdout, b"healthy\n");

    sandbox.delete().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires a host worker, libkrunfw and a test image; run scripts/test-vm.sh"]
async fn image_env_applies_to_exec_and_shell_and_respects_precedence()
-> Result<(), Box<dyn std::error::Error>> {
    use base64::Engine;

    let state = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let runtime = Runtime::open(RuntimeConfig::for_host(
        required("KUMOBA_TEST_WORKER"),
        state.path(),
    )?)
    .await?;
    let mut config = SandboxConfig::new(required("KUMOBA_TEST_IMAGE"));
    config.memory_mib = 512;
    let mut sandbox = runtime.create(config).await?;
    sandbox.start().await?;

    // Install a tool outside standard PATH and configure /etc/kumoba/env.json
    // including custom vars and reserved names that kumoba-guest must ignore.
    let setup = sandbox
        .exec(shell(
            r#"mkdir -p /opt/custom-tool/bin /etc/kumoba && \
printf '#!/bin/sh\necho "greet:$MY_IMAGE_VAR"\n' > /opt/custom-tool/bin/greet && \
chmod 0755 /opt/custom-tool/bin/greet && \
cat > /etc/kumoba/env.json <<'EOF'
{
  "PATH": "/opt/custom-tool/bin:/usr/local/bin:/usr/bin:/bin",
  "MY_IMAGE_VAR": "from-image",
  "OVERRIDE_ME": "image-val",
  "HOME": "/image/home",
  "HTTPS_PROXY": "http://spoofed.invalid:9999",
  "KUMOBA_SPOOF": "bad"
}
EOF"#,
        ))
        .await?;
    assert!(setup.success(), "{setup:?}");

    // 1. Default exec picks up image PATH and custom env, while ignoring reserved vars.
    let exec_default = sandbox
        .exec(shell(
            r#"printf '%s\n%s\n%s\n%s\n' "$(greet)" "$OVERRIDE_ME" "$HTTPS_PROXY" "${KUMOBA_SPOOF:-unset}""#,
        ))
        .await?;
    assert!(exec_default.success(), "{exec_default:?}");
    assert_eq!(
        String::from_utf8(exec_default.stdout)?,
        "greet:from-image\nimage-val\nhttp://127.0.0.1:3128\nunset\n"
    );

    // 2. Explicit request env overrides image env, and running as a user sets HOME/USER/LOGNAME.
    let exec_override = sandbox
        .exec(
            shell(r#"printf '%s\n%s\n%s\n%s\n' "$OVERRIDE_ME" "$PATH" "$HOME" "$(id -un)""#)
                .env("OVERRIDE_ME", "caller-val")
                .env("PATH", "/usr/bin:/bin")
                .user("kumoba"),
        )
        .await?;
    assert!(exec_override.success(), "{exec_override:?}");
    assert_eq!(
        String::from_utf8(exec_override.stdout)?,
        "caller-val\n/usr/bin:/bin\n/home/kumoba\nkumoba\n"
    );

    // 3. Login shell preserves image PATH across /etc/profile and cleans up KUMOBA_LOGIN_PATH.
    let agent = sandbox.agent()?;
    let (mut tx, mut rx) = agent.shell(Command::new("/bin/sh"), 24, 80, true).await?;
    let script = "greet; printf 'RES:%s|%s|%s\\n' \"$PATH\" \"$OVERRIDE_ME\" \"${KUMOBA_LOGIN_PATH:-unset}\"; exit\n";
    tx.send(&kumoba::ShellInput::Data(
        base64::engine::general_purpose::STANDARD.encode(script),
    ))
    .await?;
    let mut output = Vec::new();
    while let Some(frame) = tokio::time::timeout(Duration::from_secs(15), rx.next()).await?? {
        match frame {
            kumoba::ShellOutput::Data(b64) => {
                output.extend_from_slice(&base64::engine::general_purpose::STANDARD.decode(b64)?);
            }
            kumoba::ShellOutput::Exit { code, .. } => {
                assert_eq!(code, Some(0));
                break;
            }
        }
    }
    let text = String::from_utf8_lossy(&output);
    assert!(
        text.contains("greet:from-image"),
        "login shell did not find greet on image PATH: {text:?}"
    );
    assert!(
        text.contains("RES:/opt/custom-tool/bin:/usr/local/bin:/usr/bin:/bin|image-val|unset"),
        "login shell did not preserve image PATH or env: {text:?}"
    );

    sandbox.delete().await?;
    Ok(())
}
