use super::*;

fn allowlist(hosts: &[&str]) -> ApiResult<Network> {
    network_policy(&crate::model::NetworkSpec {
        mode: NetworkMode::Allowlist,
        hosts: hosts.iter().map(ToString::to_string).collect(),
    })
}

#[test]
fn allowlists_take_address_ranges_and_ports() {
    let Network::HttpConnect(policy) =
        allowlist(&["10.20.0.0/16", "git.example.com:7999"]).unwrap()
    else {
        panic!("allowlist is an HTTP CONNECT policy");
    };
    assert_eq!(
        policy,
        HttpConnectPolicy::allowlist(["10.20.0.0/16", "git.example.com:7999"]).unwrap()
    );
    for (hosts, status) in [
        (vec!["10.20.0.1/16"], 400),
        (vec!["git.example.com:0"], 400),
        (vec!["git.example.com:65536"], 400),
        (vec!["fe80::1%eth0"], 400),
        (vec!["10.0.0.0/33"], 400),
    ] {
        let error = allowlist(&hosts).unwrap_err();
        assert_eq!(error.status(), status, "{hosts:?}");
    }
}

fn logged(event: &str, id: &str) -> Vec<serde_json::Value> {
    crate::stderr::recorded::matching(|line| line["event"] == event && line["sandboxId"] == id)
}

#[test]
fn a_sandbox_event_is_an_error_exactly_when_it_carries_one() {
    log("auto_stop", "levels-ok", None);
    log(
        "auto_stop",
        "levels-failed",
        Some(ApiError::Io(std::io::Error::other("disk gone"))),
    );
    let ok = logged("auto_stop", "levels-ok");
    assert_eq!(ok.len(), 1);
    assert_eq!(ok[0]["level"], "info");
    assert_eq!(ok[0]["error"], serde_json::Value::Null);
    assert_eq!(ok[0]["type"], "kumobad");
    let failed = logged("auto_stop", "levels-failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["level"], "error");
    assert_eq!(failed[0]["error"], "disk gone");
}

#[test]
fn a_drain_change_is_routine() {
    Drain::On { strict: true }.log("levels-test");
    let lines = crate::stderr::recorded::matching(|line| line["source"] == "levels-test");
    assert_eq!(lines.len(), 1);
    assert_eq!(
        lines[0],
        serde_json::json!({"type": "kumobad", "level": "info", "event": "drain", "draining": true, "strict": true, "source": "levels-test"})
    );
}

async fn screen_that_says(message: Option<Vec<u8>>) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("view.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        if let Some(message) = message {
            for byte in message {
                stream.write_all(&[byte]).await.unwrap();
            }
        }
    });
    screen_answers(&path).await
}

#[tokio::test]
async fn a_desktop_link_waits_for_the_screen_and_passes_on_a_refusal() {
    use kumoba_protocol::screen::{HELLO, REFUSED, frame, size};
    let hello = frame(HELLO, &size(1280, 800));
    assert_eq!(screen_that_says(Some(hello)).await, Ok(()));
    let refusal = frame(REFUSED, b"no desktop session");
    assert_eq!(
        screen_that_says(Some(refusal)).await,
        Err("no desktop session".into())
    );
    assert!(screen_that_says(None).await.is_err());
    let missing = std::path::Path::new("/nonexistent/view.sock");
    assert!(screen_answers(missing).await.is_err());
}

#[tokio::test]
async fn a_restart_deletes_run_sandboxes_and_adopts_the_rest() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime().await;
    let run = runtime
        .create(SandboxConfig::new(daemon.image()))
        .await
        .unwrap()
        .id();
    let kept = runtime
        .create(SandboxConfig::new(daemon.image()))
        .await
        .unwrap()
        .id();
    let meta_dir = daemon.meta_dir();
    std::fs::create_dir_all(&meta_dir).unwrap();
    let write = |id: kumoba::SandboxId, extra: &str| {
        std::fs::write(
            meta_dir.join(format!("{id}.json")),
            format!(
                r#"{{"id":"{id}","image":"default","labels":{{}},"cpu":1,"memoryMib":512,"autoStopMinutes":0,"autoDeleteMinutes":null,"network":{{"mode":"open","hosts":[]}},"createdAtMs":0{extra}}}"#
            ),
        )
        .unwrap();
    };
    write(run, r#","ephemeral":true"#);
    write(kept, "");
    let service = daemon.service(runtime.clone()).await;
    assert_eq!(runtime.list().await.unwrap(), vec![kept]);
    assert!(!meta_dir.join(format!("{run}.json")).exists());
    assert!(service.entry(&run.to_string()).await.is_err());
    let adopted = service.entry(&kept.to_string()).await.unwrap();
    assert!(!adopted.meta().ephemeral);
    let summary = serde_json::to_value(service.summary(&adopted).unwrap()).unwrap();
    assert!(summary.get("ephemeral").is_none());
}

fn secret(name: &str, host: &str, env: &str) -> SecretSpec {
    SecretSpec {
        name: name.into(),
        value: format!("{name}-secret-value"),
        hosts: vec![host.into()],
        env_vars: vec![env.into()],
    }
}

fn bound(entry: &Entry) -> BTreeMap<String, SecretId> {
    entry
        .secrets
        .lock()
        .unwrap()
        .values()
        .flat_map(|(secret, env_vars)| env_vars.iter().map(move |name| (name.clone(), *secret)))
        .collect()
}

fn network(hosts: &[&str]) -> UpdateRequest {
    serde_json::from_value(serde_json::json!({
        "network": {"mode": "allowlist", "hosts": hosts},
        "dropUnreachableSecrets": true,
    }))
    .unwrap()
}

#[tokio::test]
async fn a_started_sandbox_narrows_and_drops_unreachable_secrets_in_one_update() {
    let daemon = crate::testing::Daemon::with_trusting_guest();
    let (service, store) = daemon.service_with_secrets().await;
    let id = created(
        &service,
        r#"{"image":"default","network":{"mode":"allowlist","hosts":["api.example.com","other.example"]}}"#,
    )
    .await;
    service.start(&id).await.unwrap();
    service
        .put_secrets(
            &id,
            vec![
                secret("api", "api.example.com", "API_TOKEN"),
                secret("other", "other.example", "OTHER_TOKEN"),
            ],
        )
        .await
        .unwrap();
    let entry = service.entry(&id).await.unwrap();
    let seen = all_events(&service).await.len();

    let mut refused = network(&["other.example"]);
    refused.drop_unreachable_secrets = false;
    let error = service.update(&id, refused).await.unwrap_err();
    assert_eq!(error.status(), 400, "{error}");
    assert_eq!(
        entry.meta().network.hosts,
        ["api.example.com", "other.example"]
    );
    assert_eq!(bound(&entry).len(), 2);
    assert_eq!(store.list().unwrap().len(), 2);

    let updated = service
        .update(&id, network(&["other.example"]))
        .await
        .unwrap();
    assert_eq!(updated.dropped_secrets, Some(vec!["api".to_string()]));
    assert_eq!(updated.summary.state, "started");
    assert_eq!(updated.summary.meta.network.hosts, ["other.example"]);
    let answer = serde_json::to_value(&updated).unwrap();
    assert_eq!(answer["droppedSecrets"], serde_json::json!(["api"]));
    assert_eq!(
        answer["network"]["hosts"],
        serde_json::json!(["other.example"])
    );
    assert!(!answer.to_string().contains("secret-value"));
    assert_eq!(
        entry.secrets.lock().unwrap().keys().collect::<Vec<_>>(),
        ["other"]
    );
    let kept = bound(&entry);
    assert_eq!(entry.sandbox.lock().await.config().secrets, kept);
    assert_eq!(
        store
            .list()
            .unwrap()
            .iter()
            .map(|secret| secret.id)
            .collect::<Vec<_>>(),
        kept.values().copied().collect::<Vec<_>>()
    );
    let changed = next_event(&service, seen).await;
    assert_eq!(
        (changed.kind, changed.revoked),
        (EventKind::NetworkChanged, Some(false))
    );
    assert_eq!(
        updated.summary.meta.network_changed_at_ms,
        Some(changed.at_ms)
    );
    let event = next_event(&service, seen + 1).await;
    assert_eq!(event.kind, EventKind::SecretsDropped);
    assert_eq!(event.sandbox_id, id);
    assert_eq!(event.secrets, ["api"]);
    assert!(
        !serde_json::to_string(&event)
            .unwrap()
            .contains("secret-value")
    );

    let unchanged = service
        .update(&id, network(&["other.example"]))
        .await
        .unwrap();
    assert_eq!(unchanged.dropped_secrets, Some(Vec::new()));
    assert_eq!(all_events(&service).await.len(), seen + 2);

    let blocked =
        serde_json::from_str(r#"{"network":{"mode":"blocked"},"dropUnreachableSecrets":true}"#)
            .unwrap();
    let updated = service.update(&id, blocked).await.unwrap();
    assert_eq!(updated.dropped_secrets, Some(vec!["other".to_string()]));
    assert!(bound(&entry).is_empty());
    assert!(store.list().unwrap().is_empty());
    service.stop(&id).await.unwrap();
    service.start(&id).await.unwrap();
}

#[tokio::test]
async fn a_stopped_sandbox_refuses_a_network_its_secrets_cannot_reach() {
    let daemon = crate::testing::Daemon::with_trusting_guest();
    let (service, store) = daemon.service_with_secrets().await;
    let id = created(
        &service,
        r#"{"image":"default","network":{"mode":"allowlist","hosts":["api.example.com","other.example"]}}"#,
    )
    .await;
    service
        .put_secrets(
            &id,
            vec![
                secret("api", "api.example.com", "API_TOKEN"),
                secret("other", "other.example", "OTHER_TOKEN"),
            ],
        )
        .await
        .unwrap();
    let entry = service.entry(&id).await.unwrap();
    let wide = allowlist(&["api.example.com", "other.example"]).unwrap();
    let mut refused = network(&["other.example"]);
    refused.drop_unreachable_secrets = false;
    let error = service.update(&id, refused).await.unwrap_err();
    assert_eq!((error.status(), error.code()), (400, "invalid_request"));
    assert!(
        error.to_string().contains("secret api;")
            && error.to_string().contains("dropUnreachableSecrets"),
        "{error}"
    );
    assert_eq!(service.summary(&entry).unwrap().state, "stopped");
    assert_eq!(
        entry.meta().network.hosts,
        ["api.example.com", "other.example"]
    );
    assert_eq!(entry.sandbox.lock().await.config().network, wide);
    assert_eq!(bound(&entry).len(), 2);
    assert_eq!(store.list().unwrap().len(), 2);

    let updated = service
        .update(&id, network(&["other.example"]))
        .await
        .unwrap();
    assert_eq!(updated.dropped_secrets, Some(vec!["api".to_string()]));
    assert_eq!(
        entry.sandbox.lock().await.config().network,
        allowlist(&["other.example"]).unwrap()
    );
    service.start(&id).await.unwrap();
    assert_consistent(&service, &store, &id, 0).await;
}

#[tokio::test]
async fn blocked_stops_a_started_sandbox_but_a_stopped_one_needs_the_flag() {
    let daemon = crate::testing::Daemon::with_trusting_guest();
    let (service, store) = daemon.service_with_secrets().await;
    let id = created(
        &service,
        r#"{"image":"default","network":{"mode":"allowlist","hosts":["api.example.com"]}}"#,
    )
    .await;
    service
        .put_secrets(&id, vec![secret("api", "api.example.com", "API_TOKEN")])
        .await
        .unwrap();
    let blocked = || serde_json::from_str(r#"{"network":{"mode":"blocked"}}"#).unwrap();
    *service.persist_faults.lock().unwrap() = vec![Some(PersistFault::Before)].into();
    let error = service.update(&id, blocked()).await.unwrap_err();
    assert_eq!(error.status(), 400, "{error}");
    assert!(
        error.to_string().contains("secret api;")
            && error.to_string().contains("dropUnreachableSecrets"),
        "{error}"
    );
    assert_eq!(service.persist_faults.lock().unwrap().len(), 1);
    service.persist_faults.lock().unwrap().clear();
    assert_eq!(saved_network(&daemon, &id), NetworkMode::Allowlist);
    assert_eq!(store.list().unwrap().len(), 1);

    service.start(&id).await.unwrap();
    service.update(&id, blocked()).await.unwrap();
    let entry = service.entry(&id).await.unwrap();
    assert_eq!(bound(&entry).len(), 1);
    service.stop(&id).await.unwrap();
    let error = service.start(&id).await.unwrap_err();
    assert_eq!(error.status(), 400, "{error}");
    assert!(
        error.to_string().contains("open its network")
            && error.to_string().contains("dropUnreachableSecrets"),
        "{error}"
    );
    let dropped =
        serde_json::from_str(r#"{"network":{"mode":"blocked"},"dropUnreachableSecrets":true}"#)
            .unwrap();
    assert_eq!(
        service.update(&id, dropped).await.unwrap().dropped_secrets,
        Some(vec!["api".to_string()])
    );
    service.start(&id).await.unwrap();
}

#[tokio::test]
async fn secrets_without_variables_never_block_a_network_change() {
    let daemon = crate::testing::Daemon::with_trusting_guest();
    let (service, store) = daemon.service_with_secrets().await;
    let id = created(
        &service,
        r#"{"image":"default","network":{"mode":"allowlist","hosts":["api.example.com","other.example"]}}"#,
    )
    .await;
    service.start(&id).await.unwrap();
    let spare = SecretSpec {
        env_vars: Vec::new(),
        ..secret("spare", "far.example", "UNUSED")
    };
    service
        .put_secrets(
            &id,
            vec![spare.clone(), secret("api", "api.example.com", "API_TOKEN")],
        )
        .await
        .unwrap();
    let mut refused = network(&["other.example"]);
    refused.drop_unreachable_secrets = false;
    let error = service.update(&id, refused).await.unwrap_err();
    assert!(
        error.to_string().contains("secret api;") && !error.to_string().contains("spare"),
        "{error}"
    );
    let updated = service
        .update(&id, network(&["other.example"]))
        .await
        .unwrap();
    assert_eq!(updated.dropped_secrets, Some(vec!["api".to_string()]));
    let entry = service.entry(&id).await.unwrap();
    assert_eq!(
        entry.secrets.lock().unwrap().keys().collect::<Vec<_>>(),
        ["spare"]
    );
    assert_eq!(store.list().unwrap().len(), 1);
    assert!(entry.sandbox.lock().await.config().secrets.is_empty());
    service
        .update(
            &id,
            serde_json::from_str(r#"{"network":{"mode":"blocked"}}"#).unwrap(),
        )
        .await
        .unwrap();
    service.put_secrets(&id, vec![spare]).await.unwrap();
}

#[tokio::test]
async fn two_secrets_cannot_claim_one_variable() {
    let daemon = crate::testing::Daemon::with_trusting_guest();
    let (service, store) = daemon.service_with_secrets().await;
    let id = created(
        &service,
        r#"{"image":"default","network":{"mode":"allowlist","hosts":["api.example.com","other.example"]}}"#,
    )
    .await;
    service
        .put_secrets(&id, vec![secret("api", "api.example.com", "TOKEN")])
        .await
        .unwrap();
    let error = service
        .put_secrets(
            &id,
            vec![
                secret("api", "api.example.com", "TOKEN"),
                secret("other", "other.example", "TOKEN"),
            ],
        )
        .await
        .unwrap_err();
    assert_eq!((error.status(), error.code()), (400, "invalid_request"));
    assert!(error.to_string().contains("TOKEN"), "{error}");
    assert_eq!(store.list().unwrap().len(), 1);
    let entry = service.entry(&id).await.unwrap();
    assert_eq!(
        entry.secrets.lock().unwrap().keys().collect::<Vec<_>>(),
        ["api"]
    );
}

#[tokio::test]
async fn a_failed_settings_save_never_leaves_a_sandbox_kumobad_did_not_answer_for() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime().await;
    let service = daemon.service(runtime.clone()).await;
    let id = service
        .create(
            serde_json::from_str(r#"{"image":"default"}"#).unwrap(),
            true,
        )
        .await
        .unwrap()
        .meta
        .id;
    *service.persist_faults.lock().unwrap() =
        vec![Some(PersistFault::After), Some(PersistFault::After), None].into();
    assert!(service.keep(&id).await.is_err());
    let entry = service.entry(&id).await.unwrap();
    assert!(entry.meta().ephemeral);
    let saved: Meta = serde_json::from_slice(
        &std::fs::read(daemon.meta_dir().join(format!("{id}.json"))).unwrap(),
    )
    .unwrap();
    assert!(saved.ephemeral);
    service.keep(&id).await.unwrap();
    assert!(!service.entry(&id).await.unwrap().meta().ephemeral);

    let before = runtime.list().await.unwrap().len();
    *service.persist_faults.lock().unwrap() = vec![Some(PersistFault::After)].into();
    assert!(
        service
            .create(
                serde_json::from_str(r#"{"image":"default"}"#).unwrap(),
                false
            )
            .await
            .is_err()
    );
    assert_eq!(runtime.list().await.unwrap().len(), before);
    assert_eq!(
        std::fs::read_dir(daemon.meta_dir()).unwrap().count(),
        before
    );
    assert_eq!(service.list(&[], None, 100).await.unwrap().0.len(), before);
}

#[tokio::test]
async fn dropping_secrets_needs_a_network_and_works_on_a_stopped_sandbox() {
    let daemon = crate::testing::Daemon::with_trusting_guest();
    let (service, store) = daemon.service_with_secrets().await;
    let id = created(
        &service,
        r#"{"image":"default","network":{"mode":"allowlist","hosts":["api.example.com"]}}"#,
    )
    .await;
    service
        .put_secrets(&id, vec![secret("api", "api.example.com", "API_TOKEN")])
        .await
        .unwrap();
    let alone = serde_json::from_str(r#"{"dropUnreachableSecrets":true}"#).unwrap();
    let error = service.update(&id, alone).await.unwrap_err();
    assert_eq!(error.status(), 400);
    assert!(error.to_string().contains("needs network"), "{error}");
    assert_eq!(store.list().unwrap().len(), 1);

    let blocked =
        serde_json::from_str(r#"{"network":{"mode":"blocked"},"dropUnreachableSecrets":true}"#)
            .unwrap();
    let updated = service.update(&id, blocked).await.unwrap();
    assert_eq!(updated.dropped_secrets, Some(vec!["api".to_string()]));
    assert_eq!(updated.summary.meta.network.mode, NetworkMode::Blocked);
    assert!(store.list().unwrap().is_empty());
    let entry = service.entry(&id).await.unwrap();
    assert!(entry.sandbox.lock().await.config().secrets.is_empty());
    let open = serde_json::to_value(
        service
            .update(
                &id,
                serde_json::from_str(r#"{"labels":{"a":"b"}}"#).unwrap(),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(open.get("droppedSecrets").is_none());
}

async fn assert_consistent(service: &Service, store: &SecretStore, id: &str, round: usize) {
    let entry = service.entry(id).await.unwrap();
    let kept = bound(&entry);
    let sandbox = entry.sandbox.lock().await;
    assert_eq!(sandbox.config().secrets, kept, "round {round}");
    let network = sandbox.config().network.clone();
    drop(sandbox);
    assert_eq!(
        network_policy(&entry.meta().network).unwrap(),
        network,
        "round {round}"
    );
    assert!(
        store
            .unreachable(kept.values().copied(), &network)
            .unwrap()
            .is_empty(),
        "round {round}"
    );
    let mut live: Vec<_> = kept.values().copied().collect();
    live.sort();
    live.dedup();
    let mut stored: Vec<_> = store
        .list()
        .unwrap()
        .iter()
        .map(|secret| secret.id)
        .collect();
    stored.sort();
    assert_eq!(stored, live, "round {round}");
}

async fn with_two_secrets(service: &Service, id: &str) {
    service
        .update(id, network(&["api.example.com", "other.example"]))
        .await
        .unwrap();
    service
        .put_secrets(
            id,
            vec![
                secret("api", "api.example.com", "API_TOKEN"),
                secret("other", "other.example", "OTHER_TOKEN"),
            ],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_delete_that_waited_for_the_sandbox_sees_the_secrets_a_drop_removed() {
    let daemon = crate::testing::Daemon::with_trusting_guest();
    let (service, store) = daemon.service_with_secrets().await;
    let id = created(&service, r#"{"image":"default"}"#).await;
    service.start(&id).await.unwrap();
    with_two_secrets(&service, &id).await;
    let gate = service.delete_secrets_gate.write().await;
    let deleting = {
        let service = service.clone();
        tokio::spawn(async move { service.delete_secrets(&["other".to_string()]).await })
    };
    while !service.delete_secrets_parked.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    let dropped = service
        .update(&id, network(&["other.example"]))
        .await
        .unwrap();
    assert_eq!(dropped.dropped_secrets, Some(vec!["api".to_string()]));
    drop(gate);
    assert_eq!(deleting.await.unwrap().unwrap(), ["other"]);
    assert!(bound(&service.entry(&id).await.unwrap()).is_empty());
    assert_consistent(&service, &store, &id, 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_secret_calls_never_leave_a_dropped_secret_bound() {
    let daemon = crate::testing::Daemon::with_trusting_guest();
    let (service, store) = daemon.service_with_secrets().await;
    let id = created(&service, r#"{"image":"default"}"#).await;
    service.start(&id).await.unwrap();
    for round in 0..40 {
        with_two_secrets(&service, &id).await;
        let barrier = Arc::new(tokio::sync::Barrier::new(4));
        let call = |kind: usize| {
            let (service, id, barrier) = (service.clone(), id.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                match kind {
                    0 | 1 => service
                        .update(&id, network(&["other.example"]))
                        .await
                        .map(drop),
                    2 => service
                        .put_secrets(&id, vec![secret("api", "api.example.com", "API_TOKEN")])
                        .await
                        .map(drop),
                    _ => service
                        .delete_secrets(&["other".to_string()])
                        .await
                        .map(drop),
                }
            })
        };
        let calls: Vec<_> = (0..4).map(call).collect();
        let mut results = Vec::new();
        for call in calls {
            results.push(call.await.unwrap());
        }
        results[0].as_ref().unwrap();
        results[1].as_ref().unwrap();
        results[3].as_ref().unwrap();
        assert_consistent(&service, &store, &id, round).await;
    }
}

#[tokio::test]
async fn a_refused_secret_set_never_touches_the_secrets_in_use() {
    let daemon = crate::testing::Daemon::with_trusting_guest();
    let (service, store) = daemon.service_with_secrets().await;
    let id = created(
        &service,
        r#"{"image":"default","network":{"mode":"allowlist","hosts":["api.example.com","other.example"]}}"#,
    )
    .await;
    service.start(&id).await.unwrap();
    service
        .put_secrets(&id, vec![secret("api", "api.example.com", "API_TOKEN")])
        .await
        .unwrap();
    let entry = service.entry(&id).await.unwrap();
    let api = bound(&entry)["API_TOKEN"];
    let before = serde_json::to_value(store.get(api).unwrap().unwrap()).unwrap();
    let writes = service.secret_writes.load(Ordering::SeqCst);
    let widened = SecretSpec {
        value: "a-new-api-value".into(),
        hosts: vec!["api.example.com".into(), "other.example".into()],
        ..secret("api", "api.example.com", "API_TOKEN")
    };
    let refused = [
        (
            SecretSpec {
                value: "short".into(),
                ..secret("bad", "other.example", "BAD_TOKEN")
            },
            "visible ASCII",
        ),
        (
            secret("far", "far.example", "FAR_TOKEN"),
            "secret far has no host",
        ),
        (secret("path", "other.example", "PATH"), "reserved"),
        (
            secret("api", "other.example", "OTHER_TOKEN"),
            "listed twice",
        ),
    ];
    for (second, reason) in refused {
        let error = service
            .put_secrets(&id, vec![widened.clone(), second])
            .await
            .unwrap_err();
        assert_eq!(error.status(), 400, "{error}");
        assert!(error.to_string().contains(reason), "{error}");
        assert_eq!(
            serde_json::to_value(store.get(api).unwrap().unwrap()).unwrap(),
            before
        );
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(bound(&entry), [("API_TOKEN".to_string(), api)].into());
    }
    assert_eq!(service.secret_writes.load(Ordering::SeqCst), writes);
    service
        .update(
            &id,
            serde_json::from_str(r#"{"network":{"mode":"blocked"}}"#).unwrap(),
        )
        .await
        .unwrap();
    let error = service
        .put_secrets(&id, vec![secret("api", "api.example.com", "API_TOKEN")])
        .await
        .unwrap_err();
    assert_eq!(error.status(), 400, "{error}");
    assert_eq!(service.secret_writes.load(Ordering::SeqCst), writes);
    assert_eq!(
        serde_json::to_value(store.get(api).unwrap().unwrap()).unwrap(),
        before
    );
    assert_eq!(bound(&entry), [("API_TOKEN".to_string(), api)].into());
    assert_eq!(entry.sandbox.lock().await.config().secrets, bound(&entry));
}

fn saved_network(daemon: &crate::testing::Daemon, id: &str) -> NetworkMode {
    let meta: Meta = serde_json::from_slice(
        &std::fs::read(daemon.meta_dir().join(format!("{id}.json"))).unwrap(),
    )
    .unwrap();
    meta.network.mode
}

#[tokio::test]
async fn a_failed_settings_save_leaves_the_old_settings_or_says_the_outcome_is_unknown() {
    use PersistFault::{After, Before};
    type Case = (
        &'static str,
        fn() -> UpdateRequest,
        Vec<Option<PersistFault>>,
        u16,
    );
    let daemon = crate::testing::Daemon::with_guest();
    let runtime = daemon
        .runtime_tuned(Duration::from_secs(60), |config| {
            config.secret_store = Some(SecretStore::new());
        })
        .await;
    let service = daemon.service(runtime).await;
    let id = created(
        &service,
        r#"{"image":"default","network":{"mode":"blocked"}}"#,
    )
    .await;
    service.start(&id).await.unwrap();
    let entry = service.entry(&id).await.unwrap();
    let open = || serde_json::from_str(r#"{"network":{"mode":"open"}}"#).unwrap();
    let labels = || serde_json::from_str(r#"{"labels":{"team":"a"}}"#).unwrap();
    let cases: [Case; 5] = [
        ("switch refused", open, vec![None, None], 422),
        (
            "switch refused, restore fails",
            open,
            vec![None, Some(Before)],
            500,
        ),
        (
            "save fails after writing",
            open,
            vec![Some(After), Some(After), None],
            500,
        ),
        (
            "save and restore fail",
            open,
            vec![Some(After), Some(After), Some(Before)],
            500,
        ),
        (
            "labels save fails",
            labels,
            vec![Some(After), Some(After), None],
            500,
        ),
    ];
    for (case, request, faults, status) in cases {
        *service.persist_faults.lock().unwrap() = faults.into();
        let error = service.update(&id, request()).await.unwrap_err();
        assert_eq!(error.status(), status, "{case}: {error}");
        assert!(service.persist_faults.lock().unwrap().is_empty(), "{case}");
        assert_eq!(entry.meta().network.mode, NetworkMode::Blocked, "{case}");
        assert!(entry.meta().labels.is_empty(), "{case}");
        let restored = !matches!(
            case,
            "switch refused, restore fails" | "save and restore fail"
        );
        if restored {
            assert_eq!(saved_network(&daemon, &id), NetworkMode::Blocked, "{case}");
        } else {
            assert!(error.to_string().contains("restoring"), "{case}: {error}");
            let logged = crate::stderr::recorded::matching(|line| {
                line["event"] == "meta_restore_failed" && line["sandboxId"] == id.as_str()
            });
            assert_eq!(logged.last().unwrap()["level"], "error", "{case}");
        }
        assert_eq!(
            entry.sandbox.lock().await.config().network,
            Network::Disabled,
            "{case}"
        );
        assert_eq!(entry.meta().network_changed_at_ms, None, "{case}");
    }
    assert!(
        all_events(&service)
            .await
            .iter()
            .all(|event| event.kind != EventKind::NetworkChanged)
    );
}

#[tokio::test]
async fn a_stopped_sandbox_records_its_network_change_with_nothing_revoked() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let id = created(&service, BLOCKED).await;
    let entry = service.entry(&id).await.unwrap();
    assert!(
        summary_json(&service, &entry)
            .get("networkChangedAtMs")
            .is_none()
    );
    let seen = all_events(&service).await.len();
    let open = || serde_json::from_str(r#"{"network":{"mode":"open"}}"#).unwrap();
    let summary = service.update(&id, open()).await.unwrap().summary;
    service.update(&id, open()).await.unwrap();
    let events = all_events(&service).await;
    assert_eq!(events.len(), seen + 1);
    let event = &events[seen];
    assert_eq!(
        (
            event.kind,
            event.sandbox_id.as_str(),
            event.previous_mode,
            event.mode,
            event.revoked
        ),
        (
            EventKind::NetworkChanged,
            id.as_str(),
            Some(NetworkMode::Blocked),
            Some(NetworkMode::Open),
            Some(false)
        )
    );
    assert_eq!(event.labels["team"], "a");
    assert_eq!(summary.meta.network_changed_at_ms, Some(event.at_ms));
    let saved: Meta = serde_json::from_slice(
        &std::fs::read(daemon.meta_dir().join(format!("{id}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(saved.network_changed_at_ms, Some(event.at_ms));

    let hosts = |hosts: &str| {
        serde_json::from_str(&format!(
            r#"{{"network":{{"mode":"allowlist","hosts":{hosts}}}}}"#
        ))
        .unwrap()
    };
    let narrowed = service
        .update(&id, hosts(r#"["b.example","a.example"]"#))
        .await
        .unwrap()
        .summary;
    for same in [
        r#"["a.example","b.example"]"#,
        r#"["a.example","b.example","a.example","b.example"]"#,
    ] {
        let summary = service.update(&id, hosts(same)).await.unwrap().summary;
        assert_eq!(
            summary.meta.network_changed_at_ms, narrowed.meta.network_changed_at_ms,
            "{same}"
        );
    }
    assert_eq!(all_events(&service).await.len(), seen + 2);
}

#[tokio::test]
async fn a_network_change_whose_metadata_cannot_be_saved_changes_nothing() {
    let daemon = crate::testing::Daemon::with_trusting_guest();
    let (service, store) = daemon.service_with_secrets().await;
    let id = created(
        &service,
        r#"{"image":"default","network":{"mode":"allowlist","hosts":["api.example.com"]}}"#,
    )
    .await;
    service.start(&id).await.unwrap();
    service
        .put_secrets(&id, vec![secret("api", "api.example.com", "API_TOKEN")])
        .await
        .unwrap();
    let path = daemon.meta_dir().join(format!("{id}.json"));
    let saved = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("occupied"), b"x").unwrap();
    for body in [
        r#"{"labels":{"team":"a"}}"#,
        r#"{"network":{"mode":"blocked"}}"#,
        r#"{"network":{"mode":"blocked"},"dropUnreachableSecrets":true}"#,
    ] {
        let request = serde_json::from_str(body).unwrap();
        assert!(service.update(&id, request).await.is_err(), "{body}");
        let entry = service.entry(&id).await.unwrap();
        assert_eq!(entry.meta().network.mode, NetworkMode::Allowlist, "{body}");
        assert!(entry.meta().labels.is_empty(), "{body}");
        assert_eq!(
            entry.sandbox.lock().await.config().network,
            allowlist(&["api.example.com"]).unwrap(),
            "{body}"
        );
        assert_eq!(bound(&entry).len(), 1, "{body}");
    }
    std::fs::remove_dir_all(&path).unwrap();
    std::fs::write(&path, saved).unwrap();
    assert_consistent(&service, &store, &id, 0).await;
}

#[tokio::test]
async fn a_saved_network_the_sandbox_never_took_is_applied_when_kumobad_starts() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime().await;
    let mut config = SandboxConfig::new(daemon.image());
    config.network = allowlist(&["api.example.com", "other.example"]).unwrap();
    let id = runtime.create(config).await.unwrap().id();
    let meta_dir = daemon.meta_dir();
    std::fs::create_dir_all(&meta_dir).unwrap();
    std::fs::write(
        meta_dir.join(format!("{id}.json")),
        format!(
            r#"{{"id":"{id}","image":"default","labels":{{}},"cpu":1,"memoryMib":512,"autoStopMinutes":0,"autoDeleteMinutes":null,"network":{{"mode":"allowlist","hosts":["other.example"]}},"createdAtMs":0}}"#
        ),
    )
    .unwrap();
    let before = now_ms();
    let service = daemon.service(runtime).await;
    let entry = service.entry(&id.to_string()).await.unwrap();
    assert_eq!(
        entry.sandbox.lock().await.config().network,
        allowlist(&["other.example"]).unwrap()
    );
    let events = all_events(&service).await;
    assert_eq!(events.len(), 1, "{events:?}");
    let event = &events[0];
    assert_eq!(
        (event.kind, event.previous_mode, event.mode, event.revoked),
        (
            EventKind::NetworkChanged,
            Some(NetworkMode::Allowlist),
            Some(NetworkMode::Allowlist),
            Some(false)
        )
    );
    assert!(event.at_ms >= before);
    assert_eq!(entry.meta().network_changed_at_ms, Some(event.at_ms));
    let saved: Meta =
        serde_json::from_slice(&std::fs::read(meta_dir.join(format!("{id}.json"))).unwrap())
            .unwrap();
    assert_eq!(saved.network_changed_at_ms, Some(event.at_ms));
}

#[tokio::test]
async fn only_run_sandboxes_are_recorded_as_ephemeral() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    for ephemeral in [false, true] {
        let request = serde_json::from_str(r#"{"image":"default"}"#).unwrap();
        let id = service.create(request, ephemeral).await.unwrap().meta.id;
        let persisted: Meta = serde_json::from_slice(
            &std::fs::read(daemon.meta_dir().join(format!("{id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted.ephemeral, ephemeral);
    }
}

fn meta(auto_stop_minutes: u32, auto_delete_minutes: Option<u32>) -> Meta {
    Meta {
        id: "sbx".into(),
        image: "test".into(),
        labels: BTreeMap::new(),
        cpu: 1,
        memory_mib: 512,
        auto_stop_minutes,
        auto_hibernate_minutes: 0,
        auto_delete_minutes,
        max_lifetime_seconds: None,
        lease_seconds: None,
        delete_on_expiry: false,
        expires_at_ms: None,
        lease_expires_at_ms: None,
        network: crate::model::NetworkSpec::default(),
        egress_routes: Vec::new(),
        created_at_ms: 0,
        started_at_ms: None,
        stopped_at_ms: None,
        ephemeral: false,
        moved_from: None,
        imported_at_ms: None,
        network_changed_at_ms: None,
        forked_from: None,
        pool_owner: None,
    }
}

fn snapshot(activity_ms: u64, stopped_at_ms: u64, operations: usize) -> EntrySnapshot {
    EntrySnapshot {
        activity_ms,
        stopped_at_ms,
        operations,
    }
}

const MINUTE: u64 = 60_000;

async fn stopped_entry(root: &std::path::Path) -> Arc<Entry> {
    for name in ["worker", "firmware", "image.raw"] {
        std::fs::write(root.join(name), b"x").unwrap();
    }
    let runtime = Runtime::open(kumoba::RuntimeConfig::new(
        root.join("worker"),
        root.join("firmware"),
        root.join("state"),
    ))
    .await
    .unwrap();
    let sandbox = runtime
        .create(SandboxConfig::new(root.join("image.raw")))
        .await
        .unwrap();
    Entry::new(meta(15, None), sandbox, 0)
}

async fn booting_service(root: &std::path::Path, boot_timeout: Duration) -> (Arc<Service>, String) {
    use std::os::unix::fs::PermissionsExt;
    for name in ["firmware", "image.raw"] {
        std::fs::write(root.join(name), b"x").unwrap();
    }
    let worker = root.join("worker");
    std::fs::write(&worker, "#!/bin/sh\nexec /bin/sleep 600\n").unwrap();
    std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = kumoba::RuntimeConfig::new(worker, root.join("firmware"), root.join("state"));
    config.boot_timeout = boot_timeout;
    let runtime = Runtime::open(config).await.unwrap();
    let (_access, receiver) = tokio::sync::mpsc::channel(1);
    let service = Service::open(
        runtime,
        SecretStore::new(),
        ServiceConfig {
            state_dir: root.join("daemon"),
            images: BTreeMap::from([("test".to_string(), root.join("image.raw"))]),
            view: root.join("kumoba-view"),
            max_running_source: crate::max_running::Source::Fixed,
            labels: BTreeMap::new(),
            drain: Drain::Off,
            warm_spare_bytes: 0,
            prune_stopped_on_disk_pressure_ms: None,
            proxy_policy: kumoba::ProxyPolicyHandle::default(),
        },
        receiver,
        tokio::sync::mpsc::unbounded_channel().1,
        DroppedRecords::default(),
    )
    .await
    .unwrap();
    let created = service
        .create(
            CreateRequest {
                image: "test".into(),
                labels: BTreeMap::new(),
                cpu: 1,
                memory_mib: 512,
                auto_stop_minutes: 1,
                auto_hibernate_minutes: 0,
                auto_delete_minutes: Some(1),
                max_lifetime_seconds: None,
                lease_seconds: None,
                delete_on_expiry: false,
                network: crate::model::NetworkSpec::default(),
                egress_routes: Vec::new(),
                start: false,
                wait_ms: 0,
                placement: serde_json::Map::new(),
            },
            false,
        )
        .await
        .unwrap();
    (service, created.meta.id)
}

async fn begin_boot(
    service: &Arc<Service>,
    id: &str,
) -> tokio::task::JoinHandle<ApiResult<Summary>> {
    let entry = service.entry(id).await.unwrap();
    let booting = {
        let service = service.clone();
        let id = id.to_string();
        tokio::spawn(async move { service.start(&id).await })
    };
    while entry.sandbox.try_lock().is_ok() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    booting
}

const PROMPTLY: Duration = Duration::from_millis(500);

fn scraped(text: crate::metrics::Text) -> String {
    let text = text.into_string();
    crate::metrics::tests::check_format(&text);
    text
}

#[tokio::test]
async fn a_scrape_does_not_wait_for_a_boot() {
    let root = tempfile::tempdir().unwrap();
    let (service, id) = booting_service(root.path(), Duration::from_secs(60)).await;
    let booting = begin_boot(&service, &id).await;
    let during = tokio::time::timeout(PROMPTLY, crate::metrics::host(&service))
        .await
        .expect("the scrape waited for the boot");
    let during = scraped(during);
    assert!(!booting.is_finished());
    assert!(during.contains("\nkumobad_running 1\n"), "{during}");
    assert!(during.contains("\nkumobad_boot_failures_total 0\n"));
    booting.abort();
    assert!(booting.await.unwrap_err().is_cancelled());
    let after = scraped(crate::metrics::host(&service).await);
    assert!(
        after.contains("\nkumobad_boot_cancellations_total 1\n"),
        "{after}"
    );
    assert!(after.contains("\nkumobad_boot_failures_total 0\n"));
    assert!(after.contains("\nkumobad_boot_seconds_count 0\n"));
}

#[tokio::test]
async fn a_failed_boot_is_counted_and_not_timed() {
    let root = tempfile::tempdir().unwrap();
    let (service, id) = booting_service(root.path(), Duration::from_millis(200)).await;
    assert!(service.start(&id).await.is_err());
    let after = scraped(crate::metrics::host(&service).await);
    assert!(
        after.contains("\nkumobad_boot_failures_total 1\n"),
        "{after}"
    );
    assert!(after.contains("\nkumobad_boot_seconds_count 0\n"));
    assert!(after.contains("\nkumobad_boot_cancellations_total 0\n"));
    assert!(after.contains("\nkumobad_sandboxes_started_total 0\n"));
    assert!(after.contains("\nkumobad_disk_copy_seconds_count 1\n"));
}

#[tokio::test]
async fn listing_and_reaping_do_not_wait_for_a_boot() {
    let root = tempfile::tempdir().unwrap();
    let (service, id) = booting_service(root.path(), Duration::from_secs(60)).await;
    let entry = service.entry(&id).await.unwrap();
    let booting = begin_boot(&service, &id).await;
    entry.activity_ms.store(0, Ordering::SeqCst);

    let (listed, _) = tokio::time::timeout(PROMPTLY, service.list(&[], None, 10))
        .await
        .expect("list waited for the boot")
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].state, "stopped");
    assert_eq!(service.summary(&entry).unwrap().state, "stopped");
    tokio::time::timeout(PROMPTLY, service.reap())
        .await
        .expect("the reaper waited for the boot");

    assert!(!booting.is_finished());
    assert!(service.entry(&id).await.is_ok());
    booting.abort();
}

#[tokio::test]
async fn stopping_or_deleting_a_booting_sandbox_waits_for_the_boot() {
    let root = tempfile::tempdir().unwrap();
    let (service, id) = booting_service(root.path(), Duration::from_secs(1)).await;
    let booting = begin_boot(&service, &id).await;
    let stopped = service.stop(&id).await.unwrap();
    assert!(booting.is_finished());
    assert!(booting.await.unwrap().is_err());
    assert_eq!(stopped.state, "stopped");
    let listed = service.list(&[], None, 10).await.unwrap().0;
    assert_eq!(listed[0].state, "stopped");

    let booting = begin_boot(&service, &id).await;
    service.delete(&id).await.unwrap();
    assert!(booting.await.unwrap().is_err());
    assert!(service.entry(&id).await.is_err());
    assert!(service.list(&[], None, 10).await.unwrap().0.is_empty());
}

#[tokio::test]
async fn uploads_past_the_slot_limit_wait_for_a_free_slot() {
    let root = tempfile::tempdir().unwrap();
    let entry = stopped_entry(root.path()).await;
    let mut held = Vec::new();
    for _ in 0..UPLOAD_SLOTS {
        held.push(entry.upload_slot().await);
    }
    let waiting = tokio::time::timeout(Duration::from_millis(100), entry.upload_slot()).await;
    assert!(waiting.is_err());
    held.pop();
    let freed = tokio::time::timeout(Duration::from_secs(5), entry.upload_slot()).await;
    assert!(freed.is_ok());
}

#[test]
fn a_shared_code_carries_the_reason_behind_it() {
    let cases = [
        (
            ApiError::Sandbox(kumoba::Error::NotRunning),
            409,
            "conflict",
            Some("not_started"),
        ),
        (
            ApiError::Sandbox(kumoba::Error::Busy),
            409,
            "conflict",
            Some("busy"),
        ),
        (
            ApiError::Sandbox(kumoba::Error::InUse),
            409,
            "conflict",
            Some("busy"),
        ),
        (
            ApiError::Sandbox(kumoba::Error::Deleted),
            404,
            "not_found",
            Some("sandbox_not_found"),
        ),
        (
            ApiError::Sandbox(kumoba::Error::OutcomeUnknown("worker exited".into())),
            500,
            "internal",
            Some("outcome_unknown"),
        ),
        (
            ApiError::sandbox_not_found("sbx-1"),
            404,
            "not_found",
            Some("sandbox_not_found"),
        ),
        (
            ApiError::not_started("sbx-1"),
            409,
            "conflict",
            Some("not_started"),
        ),
        (
            ApiError::unknown_image("x", &[]),
            400,
            "invalid_request",
            Some("unknown_image"),
        ),
        (
            ApiError::invalid_cursor(),
            400,
            "invalid_request",
            Some("invalid_cursor"),
        ),
        (ApiError::not_idle(5), 409, "not_idle", None),
        (
            ApiError::Sandbox(kumoba::Error::Capacity),
            429,
            "capacity",
            None,
        ),
        (ApiError::bad_request("bad"), 400, "invalid_request", None),
    ];
    for (error, status, code, reason) in cases {
        assert_eq!(
            (error.status(), error.code(), error.reason()),
            (status, code, reason),
            "{error}"
        );
    }
    assert_eq!(
        ApiError::not_started("sbx-1").to_string(),
        "sandbox sbx-1 is not started"
    );
    assert_eq!(
        ApiError::unknown_image("nope", &["default".into(), "macos".into()]).to_string(),
        "unknown image nope; the images here are: default, macos"
    );
}

#[tokio::test]
async fn reaching_a_running_sandbox_counts_as_activity() {
    let root = tempfile::tempdir().unwrap();
    let entry = stopped_entry(root.path()).await;
    entry.activity_ms.store(0, Ordering::SeqCst);
    assert!(matches!(
        entry.admit(State::Stopped),
        Err(ApiError::Reasoned {
            status: 409,
            reason: "not_started",
            ..
        })
    ));
    assert_eq!(entry.snapshot().activity_ms, 0);
    entry.admit(State::Running).unwrap();
    assert!(entry.snapshot().activity_ms > 0);
    assert_eq!(
        reap_action(State::Running, &entry.meta(), entry.snapshot(), now_ms()),
        None
    );
}

#[test]
fn running_sandboxes_stop_only_when_idle_past_their_limit() {
    let m = meta(15, None);
    assert_eq!(
        reap_action(State::Running, &m, snapshot(0, 0, 0), 15 * MINUTE),
        Some(ReapAction::Stop)
    );
    assert_eq!(
        reap_action(State::Running, &m, snapshot(0, 0, 0), 15 * MINUTE - 1),
        None
    );
    assert_eq!(
        reap_action(State::Running, &m, snapshot(0, 0, 1), 60 * MINUTE),
        None
    );
    assert_eq!(
        reap_action(State::Running, &meta(0, None), snapshot(0, 0, 0), u64::MAX),
        None
    );
    assert_eq!(
        reap_action(State::Running, &m, snapshot(10 * MINUTE, 0, 0), 24 * MINUTE),
        None
    );
}

#[test]
fn auto_hibernation_overrides_auto_stop_until_disabled_and_keeps_the_delete_clock() {
    let mut m = meta(1, Some(3));
    let update = serde_json::from_str(r#"{"autoHibernateMinutes":2}"#).unwrap();
    apply_update(&mut m, &update, 0);
    let archived = crate::model::Archived::of(&m);
    assert_eq!(archived.auto_hibernate_minutes, 2);
    let reap = |m: &Meta, active, now| reap_action(State::Running, m, snapshot(10, 0, active), now);
    assert_eq!(reap(&m, 0, 2 * MINUTE + 9), None);
    assert_eq!(reap(&m, 1, 10 * MINUTE), None);
    assert_eq!(reap(&m, 0, 2 * MINUTE + 10), Some(ReapAction::Hibernate));
    let stopped = snapshot(10, 2 * MINUTE + 10, 0);
    assert_eq!(
        reap_action(State::Stopped, &m, stopped, 5 * MINUTE + 9),
        None
    );
    assert_eq!(
        reap_action(State::Stopped, &m, stopped, 5 * MINUTE + 10),
        Some(ReapAction::Delete)
    );
    apply_update(
        &mut m,
        &serde_json::from_str(r#"{"autoHibernateMinutes":0}"#).unwrap(),
        0,
    );
    assert_eq!(reap(&m, 0, MINUTE + 10), Some(ReapAction::Stop));
}

#[tokio::test]
async fn hibernate_rechecks_activity_after_waiting_for_the_sandbox() {
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon.service(daemon.runtime().await).await;
    let id = created(&service, BLOCKED).await;
    service.start(&id).await.unwrap();
    let entry = service.entry(&id).await.unwrap();
    let lock = entry.sandbox.lock().await;
    entry.activity_ms.store(0, Ordering::SeqCst);
    let hibernate = service.hibernate(&id, Some(MINUTE));
    tokio::pin!(hibernate);
    tokio::select! {
        biased;
        result = &mut hibernate => panic!("hibernate did not wait: {result:?}"),
        () = tokio::task::yield_now() => {}
    }
    let operation = entry.begin(false);
    drop(operation);
    drop(lock);
    assert_eq!(hibernate.await.unwrap_err().code(), "not_idle");
    assert_eq!(service.summary(&entry).unwrap().state, "started");
}

#[test]
fn stopped_sandboxes_delete_only_after_a_recorded_stop() {
    let m = meta(15, Some(30));
    assert_eq!(
        reap_action(State::Stopped, &m, snapshot(0, MINUTE, 0), 31 * MINUTE),
        Some(ReapAction::Delete)
    );
    assert_eq!(
        reap_action(State::Stopped, &m, snapshot(0, MINUTE, 0), 30 * MINUTE),
        None
    );
    assert_eq!(
        reap_action(State::Stopped, &m, snapshot(0, 0, 0), u64::MAX),
        None
    );
    assert_eq!(
        reap_action(
            State::Stopped,
            &meta(15, None),
            snapshot(0, MINUTE, 0),
            u64::MAX
        ),
        None
    );
    assert_eq!(
        reap_action(State::Stopped, &m, snapshot(0, MINUTE, 2), u64::MAX),
        None
    );
    assert_eq!(
        reap_action(State::Deleted, &m, snapshot(0, MINUTE, 0), u64::MAX),
        None
    );
    let restarted = snapshot(0, 5 * MINUTE + RESTART_DELETE_GRACE_MS, 0);
    assert_eq!(
        reap_action(
            State::Stopped,
            &m,
            restarted,
            5 * MINUTE + RESTART_DELETE_GRACE_MS + 29 * MINUTE
        ),
        None
    );
    assert_eq!(
        reap_action(
            State::Stopped,
            &m,
            restarted,
            5 * MINUTE + RESTART_DELETE_GRACE_MS + 30 * MINUTE
        ),
        Some(ReapAction::Delete)
    );
}

fn listed(id: &str, created_at_ms: u64) -> Summary {
    Summary {
        meta: Meta {
            id: id.into(),
            created_at_ms,
            ..meta(15, None)
        },
        state: "running",
        paused: false,
        hibernated: false,
        egress_route_credentials: None,
        last_activity_at_ms: 0,
        active_operations: 0,
        open_previews: 0,
    }
}

fn ids(page: &(Vec<Summary>, bool)) -> (Vec<&str>, bool) {
    (
        page.0
            .iter()
            .map(|summary| summary.meta.id.as_str())
            .collect(),
        page.1,
    )
}

#[test]
fn the_idle_filter_judges_the_summary_it_returns() {
    let started = |active_operations, last_activity_at_ms| Summary {
        state: state_name(State::Running),
        paused: false,
        hibernated: false,
        active_operations,
        last_activity_at_ms,
        ..listed("sbx", 0)
    };
    assert!(listed_idle(&started(0, 1_000), 2_000, 1_000));
    assert!(!listed_idle(&started(0, 1_001), 2_000, 1_000));
    assert!(!listed_idle(&started(1, 0), u64::MAX, 0));
    let stopped = Summary {
        state: state_name(State::Stopped),
        paused: false,
        hibernated: false,
        ..started(0, 0)
    };
    assert!(!listed_idle(&stopped, u64::MAX, 0));
}

#[test]
fn listing_keeps_the_newest_sandboxes_when_it_truncates() {
    let all = vec![
        listed("b", 2),
        listed("d", 4),
        listed("a", 1),
        listed("c", 3),
    ];
    assert_eq!(ids(&newest_first(all.clone(), 2)), (vec!["d", "c"], true));
    assert_eq!(
        ids(&newest_first(all.clone(), 4)),
        (vec!["d", "c", "b", "a"], false)
    );
    assert_eq!(ids(&newest_first(all, 0)), (vec![], true));
    assert_eq!(ids(&newest_first(vec![], 2)), (vec![], false));
}

#[test]
fn sandboxes_created_in_the_same_millisecond_list_by_id() {
    let all = vec![
        listed("y", 5),
        listed("old", 1),
        listed("x", 5),
        listed("z", 5),
    ];
    assert_eq!(
        ids(&newest_first(all.clone(), 4)),
        (vec!["x", "y", "z", "old"], false)
    );
    assert_eq!(ids(&newest_first(all, 2)), (vec!["x", "y"], true));
}

fn feed(events: &[Event]) -> Vec<(EventKind, &str, Option<StopReason>)> {
    events
        .iter()
        .map(|event| (event.kind, event.sandbox_id.as_str(), event.stop_reason()))
        .collect()
}

async fn all_events(service: &Service) -> Vec<Event> {
    service.events_page(None, 1000).await.unwrap().events
}

async fn proxy_status(egress: &std::path::Path, target: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut client = tokio::net::UnixStream::connect(egress).await.unwrap();
    client
        .write_all(format!("CONNECT {target} HTTP/1.1\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut status = [0u8; 12];
    tokio::time::timeout(Duration::from_secs(10), client.read_exact(&mut status))
        .await
        .unwrap()
        .unwrap();
    String::from_utf8(status.to_vec()).unwrap()
}

#[tokio::test]
async fn a_sandbox_started_blocked_takes_an_allowlist_while_started() {
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon.service(daemon.runtime().await).await;
    let id = created(
        &service,
        r#"{"image":"default","network":{"mode":"blocked"}}"#,
    )
    .await;
    assert_eq!(service.start(&id).await.unwrap().state, "started");
    let boot = daemon.last_boot();
    let egress = boot.join("egress.sock");
    assert_eq!(
        proxy_status(&egress, "allowed.invalid:443").await,
        "HTTP/1.1 403"
    );
    let allowlist =
        serde_json::from_str(r#"{"network":{"mode":"allowlist","hosts":["allowed.invalid"]}}"#)
            .unwrap();
    let summary = service.update(&id, allowlist).await.unwrap().summary;
    assert_eq!(summary.state, "started");
    assert_eq!(summary.meta.network.mode, NetworkMode::Allowlist);
    assert_ne!(
        proxy_status(&egress, "allowed.invalid:443").await,
        "HTTP/1.1 403"
    );
    assert_eq!(
        proxy_status(&egress, "other.invalid:443").await,
        "HTTP/1.1 403"
    );
    let blocked = serde_json::from_str(r#"{"network":{"mode":"blocked"}}"#).unwrap();
    service.update(&id, blocked).await.unwrap();
    assert_eq!(
        proxy_status(&egress, "allowed.invalid:443").await,
        "HTTP/1.1 403"
    );
    assert_eq!(daemon.last_boot(), boot);
}

#[tokio::test]
async fn a_failed_ca_install_still_starts_blocked_but_keeps_its_network_off() {
    let daemon = crate::testing::Daemon::with_guest();
    let runtime = daemon
        .runtime_tuned(Duration::from_secs(60), |config| {
            config.secret_store = Some(SecretStore::new());
        })
        .await;
    let service = daemon.service(runtime).await;
    let id = created(
        &service,
        r#"{"image":"default","network":{"mode":"blocked"}}"#,
    )
    .await;
    assert_eq!(service.start(&id).await.unwrap().state, "started");
    let open = serde_json::from_str(r#"{"network":{"mode":"open"}}"#).unwrap();
    let error = service.update(&id, open).await.unwrap_err();
    assert_eq!((error.status(), error.code()), (422, "guest_error"));
    let entry = service.entry(&id).await.unwrap();
    let summary = service.summary(&entry).unwrap();
    assert_eq!(summary.state, "started");
    assert_eq!(summary.meta.network.mode, NetworkMode::Blocked);
    let egress = daemon.last_boot().join("egress.sock");
    assert_eq!(
        proxy_status(&egress, "example.com:443").await,
        "HTTP/1.1 403"
    );
    let networked = created(&service, r#"{"image":"default","network":{"mode":"open"}}"#).await;
    assert!(service.start(&networked).await.is_err());
}

async fn created(service: &Service, body: &str) -> String {
    service
        .create(serde_json::from_str(body).unwrap(), false)
        .await
        .unwrap()
        .meta
        .id
}

const BLOCKED: &str = r#"{"image":"default","labels":{"team":"a"},"network":{"mode":"blocked"}}"#;

#[tokio::test]
async fn an_auto_stopped_and_auto_deleted_sandbox_keeps_its_exact_times_in_the_feed() {
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon.service(daemon.runtime().await).await;
    let id = created(
        &service,
        r#"{"image":"default","labels":{"team":"a"},"autoStopMinutes":1,"autoDeleteMinutes":0,"network":{"mode":"blocked"}}"#,
    )
    .await;
    let before_start = now_ms();
    assert_eq!(service.start(&id).await.unwrap().state, "started");
    let after_start = now_ms();
    let entry = service.entry(&id).await.unwrap();
    entry.activity_ms.store(0, Ordering::SeqCst);
    let before_stop = now_ms();
    service.reap().await;
    let after_stop = now_ms();
    let summary = service.summary(&entry).unwrap();
    assert_eq!(summary.state, "stopped");
    let stopped_at = summary
        .meta
        .stopped_at_ms
        .expect("a stopped sandbox has a stop time");
    assert!((before_stop..=after_stop).contains(&stopped_at));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while service.entry(&id).await.is_ok() {
        assert!(tokio::time::Instant::now() < deadline, "never auto-deleted");
        tokio::time::sleep(Duration::from_millis(5)).await;
        service.reap().await;
    }
    let after_delete = now_ms();

    service.events.prune(now_ms() + 24 * 3_600_000).unwrap();
    let events = all_events(&service).await;
    assert_eq!(
        feed(&events),
        [
            (EventKind::Created, id.as_str(), None),
            (EventKind::Started, id.as_str(), None),
            (EventKind::Stopped, id.as_str(), Some(StopReason::AutoStop)),
            (EventKind::Deleted, id.as_str(), None),
        ]
    );
    let labels = BTreeMap::from([("team".to_string(), "a".to_string())]);
    assert!(events.iter().all(|event| event.labels == labels));
    assert!((before_start..=after_start).contains(&events[1].at_ms));
    assert_eq!(events[2].at_ms, stopped_at);
    assert!((after_stop..=after_delete).contains(&events[3].at_ms));
}

async fn holding_proxy() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if client.read_exact(&mut byte).await.is_err() {
                        return;
                    }
                    head.push(byte[0]);
                }
                let established = b"HTTP/1.1 200 Connection Established\r\n\r\n";
                if client.write_all(established).await.is_err() {
                    return;
                }
                let mut sink = [0u8; 256];
                while matches!(client.read(&mut sink).await, Ok(read) if read > 0) {}
            });
        }
    });
    format!("http://127.0.0.1:{port}")
}

async fn held_tunnel(egress: &std::path::Path, target: &str) -> tokio::net::UnixStream {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut client = tokio::net::UnixStream::connect(egress).await.unwrap();
    client
        .write_all(format!("CONNECT {target} HTTP/1.1\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let established = b"HTTP/1.1 200 Connection Established\r\n\r\n";
    let mut answer = vec![0u8; established.len()];
    tokio::time::timeout(Duration::from_secs(10), client.read_exact(&mut answer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer, established);
    client
}

type Records = Arc<std::sync::Mutex<Vec<kumoba::AccessRecord>>>;

fn revoked_records(records: &Records, host: &str) -> usize {
    records
        .lock()
        .unwrap()
        .iter()
        .filter(|record| record.host == host && record.decision == kumoba::AccessDecision::Revoked)
        .count()
}

fn summary_json(service: &Service, entry: &Arc<Entry>) -> serde_json::Value {
    serde_json::to_value(service.summary(entry).unwrap()).unwrap()
}

async fn assert_closed(stream: &mut (impl tokio::io::AsyncRead + Unpin)) {
    use tokio::io::AsyncReadExt;
    let mut byte = [0u8; 1];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), stream.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn narrowing_a_started_sandbox_records_one_network_change_at_the_summary_time() {
    let proxy = holding_proxy().await;
    let records = Records::default();
    let daemon = crate::testing::Daemon::with_guest();
    let runtime = daemon
        .runtime_tuned(Duration::from_secs(60), |config| {
            config.egress = Arc::new(kumoba::EgressConfig::parse("", Some(&proxy), "").unwrap());
            let records = records.clone();
            config.access_sink = Some(kumoba::AccessSink::new(move |_, record| {
                records.lock().unwrap().push(record);
            }));
        })
        .await;
    let service = daemon.service(runtime.clone()).await;
    let id = created(
        &service,
        r#"{"image":"default","labels":{"team":"a"},"network":{"mode":"allowlist","hosts":["93.184.216.34","93.184.216.35"]}}"#,
    )
    .await;
    service.start(&id).await.unwrap();
    let egress = daemon.last_boot().join("egress.sock");
    let mut dropped = held_tunnel(&egress, "93.184.216.34:443").await;
    let mut kept = held_tunnel(&egress, "93.184.216.35:443").await;
    let seen = all_events(&service).await.len();
    let narrower = || {
        serde_json::from_str(r#"{"network":{"mode":"allowlist","hosts":["93.184.216.35"]}}"#)
            .unwrap()
    };

    let before = now_ms();
    let updated = service.update(&id, narrower()).await.unwrap();
    let after = now_ms();
    assert_closed(&mut dropped).await;
    let events = all_events(&service).await;
    assert_eq!(events.len(), seen + 1, "{events:?}");
    let event = serde_json::to_value(&events[seen]).unwrap();
    let at = event["atMs"].as_u64().unwrap();
    assert!((before..=after).contains(&at), "{before} {at} {after}");
    assert_eq!(
        event,
        serde_json::json!({
            "type": "network_changed",
            "sandboxId": id,
            "labels": {"team": "a"},
            "atMs": at,
            "previousMode": "allowlist",
            "mode": "allowlist",
            "revoked": true,
        })
    );
    assert_eq!(
        serde_json::to_value(&updated).unwrap()["networkChangedAtMs"],
        at
    );
    let entry = service.entry(&id).await.unwrap();
    assert_eq!(summary_json(&service, &entry)["networkChangedAtMs"], at);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while revoked_records(&records, "93.184.216.34") == 0 {
        assert!(tokio::time::Instant::now() < deadline, "no revoked record");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(revoked_records(&records, "93.184.216.35"), 0);

    service.update(&id, narrower()).await.unwrap();
    let labels = serde_json::from_str(r#"{"labels":{"team":"b"}}"#).unwrap();
    service.update(&id, labels).await.unwrap();
    assert_eq!(all_events(&service).await.len(), seen + 1);
    assert_eq!(summary_json(&service, &entry)["networkChangedAtMs"], at);

    let blocked = serde_json::from_str(r#"{"network":{"mode":"blocked"}}"#).unwrap();
    let blocked_at = service.update(&id, blocked).await.unwrap().summary.meta;
    assert_closed(&mut kept).await;
    let event = next_event(&service, seen + 1).await;
    assert_eq!(
        (event.kind, event.previous_mode, event.mode, event.revoked),
        (
            EventKind::NetworkChanged,
            Some(NetworkMode::Allowlist),
            Some(NetworkMode::Blocked),
            Some(true)
        )
    );
    assert_eq!(event.labels["team"], "b");
    assert_eq!(blocked_at.network_changed_at_ms, Some(event.at_ms));
    drop(entry);

    let service = reopen(&daemon, &runtime, service).await;
    let entry = service.entry(&id).await.unwrap();
    let summary = summary_json(&service, &entry);
    assert_eq!(summary["state"], "stopped");
    assert_eq!(summary["networkChangedAtMs"], event.at_ms);
    let changes = all_events(&service)
        .await
        .into_iter()
        .filter(|event| event.kind == EventKind::NetworkChanged)
        .count();
    assert_eq!(changes, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn racing_updates_and_a_delete_record_events_in_the_order_they_took_effect() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let update = |id: &str, by: &str, network: &str| {
        let service = service.clone();
        let id = id.to_string();
        let request: UpdateRequest = serde_json::from_str(&format!(
            r#"{{"labels":{{"by":"{by}"}},"network":{network}}}"#
        ))
        .unwrap();
        tokio::spawn(async move { service.update(&id, request).await })
    };
    let open = r#"{"mode":"open"}"#;
    let allowlist = r#"{"mode":"allowlist","hosts":["x.example"]}"#;
    for _ in 0..30 {
        let id = created(&service, BLOCKED).await;
        let (first, second) = tokio::join!(update(&id, "a", open), update(&id, "b", allowlist));
        first.unwrap().unwrap();
        second.unwrap().unwrap();
        let entry = service.entry(&id).await.unwrap();
        let changes: Vec<Event> = all_events(&service)
            .await
            .into_iter()
            .filter(|event| event.sandbox_id == id && event.kind == EventKind::NetworkChanged)
            .collect();
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert_eq!(changes[0].previous_mode, Some(NetworkMode::Blocked));
        assert_eq!(changes[1].previous_mode, changes[0].mode);
        assert_eq!(changes[1].mode, Some(entry.meta().network.mode));
        assert_eq!(entry.meta().network_changed_at_ms, Some(changes[1].at_ms));
        for change in &changes {
            let by = if change.mode == Some(NetworkMode::Open) {
                "a"
            } else {
                "b"
            };
            assert_eq!(change.labels["by"], by, "{changes:?}");
        }

        let patched = update(&id, "c", open);
        let deleted = {
            let service = service.clone();
            let id = id.clone();
            tokio::spawn(async move { service.delete(&id).await })
        };
        let _ = patched.await.unwrap();
        deleted.await.unwrap().unwrap();
        let kinds: Vec<EventKind> = all_events(&service)
            .await
            .into_iter()
            .filter(|event| event.sandbox_id == id)
            .map(|event| event.kind)
            .collect();
        assert_eq!(kinds.last(), Some(&EventKind::Deleted), "{kinds:?}");
    }
}

async fn next_event(service: &Service, seen: usize) -> Event {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let events = all_events(service).await;
        if events.len() > seen {
            return events[seen].clone();
        }
        assert!(tokio::time::Instant::now() < deadline, "no event arrived");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn a_vm_that_ends_on_its_own_is_recorded_when_the_worker_exits() {
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon.service(daemon.runtime().await).await;
    let id = created(&service, BLOCKED).await;
    for (code, reason) in [(0, StopReason::GuestExit), (125, StopReason::Crash)] {
        service.start(&id).await.unwrap();
        let seen = all_events(&service).await.len();
        let ended = now_ms();
        daemon.end_last_boot(code);
        let event = next_event(&service, seen).await;
        let recorded = now_ms();
        assert_eq!(
            (event.kind, event.stop_reason()),
            (EventKind::Stopped, Some(reason))
        );
        assert!(
            (ended..=recorded).contains(&event.at_ms),
            "stamped at {} for an exit between {ended} and {recorded}",
            event.at_ms
        );
        let entry = service.entry(&id).await.unwrap();
        assert_eq!(entry.meta().stopped_at_ms, Some(event.at_ms));
        assert_eq!(entry.snapshot().stopped_at_ms, event.at_ms);
    }
    service.stop(&id).await.unwrap();
    assert_eq!(all_events(&service).await.len(), 5);
}

#[tokio::test]
async fn a_failed_boot_records_no_run() {
    let root = tempfile::tempdir().unwrap();
    let (service, id) = booting_service(root.path(), Duration::from_millis(200)).await;
    assert!(service.start(&id).await.is_err());
    service.stop(&id).await.unwrap();
    assert_eq!(
        feed(&all_events(&service).await),
        [(EventKind::Created, id.as_str(), None)]
    );
    assert_eq!(service.entry(&id).await.unwrap().meta().stopped_at_ms, None);
}

async fn reopen(
    daemon: &crate::testing::Daemon,
    runtime: &Runtime,
    old: Arc<Service>,
) -> Arc<Service> {
    daemon.shut(runtime, old).await;
    daemon.service(runtime.clone()).await
}

fn forget_on_disk(daemon: &crate::testing::Daemon, id: &str, field: &str) {
    let path = daemon.meta_dir().join(format!("{id}.json"));
    let mut meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(meta.as_object_mut().unwrap().remove(field).is_some());
    std::fs::write(path, serde_json::to_vec(&meta).unwrap()).unwrap();
}

#[tokio::test]
async fn stop_times_survive_a_restart_and_a_lost_daemon_closes_its_runs() {
    let daemon = crate::testing::Daemon::with_guest();
    let runtime = daemon.runtime().await;
    let service = daemon.service(runtime.clone()).await;
    let stopped = created(&service, BLOCKED).await;
    let running = created(&service, BLOCKED).await;
    let unsaved = created(&service, BLOCKED).await;
    let idle = created(&service, BLOCKED).await;
    service.start(&stopped).await.unwrap();
    let stopped_at = service
        .stop(&stopped)
        .await
        .unwrap()
        .meta
        .stopped_at_ms
        .unwrap();
    let started_at = service
        .start(&running)
        .await
        .unwrap()
        .meta
        .started_at_ms
        .unwrap();
    service.start(&unsaved).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    daemon.shut(&runtime, service).await;
    let died = started_at + (now_ms() - started_at) / 2;
    std::fs::File::options()
        .write(true)
        .open(
            daemon
                .state_dir()
                .join("sandboxes")
                .join(&running)
                .join("worker.log"),
        )
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_millis(died))
        .unwrap();
    forget_on_disk(&daemon, &stopped, "stoppedAtMs");
    forget_on_disk(&daemon, &unsaved, "startedAtMs");
    let service = daemon.service(runtime.clone()).await;
    let after_restart = now_ms();

    let summary = |id: &str| {
        let service = service.clone();
        let id = id.to_string();
        async move {
            let entry = service.entry(&id).await.unwrap();
            serde_json::to_value(service.summary(&entry).unwrap()).unwrap()
        }
    };
    let kept = summary(&stopped).await;
    assert_eq!(kept["state"], "stopped");
    assert_eq!(kept["stoppedAtMs"], stopped_at);
    assert_eq!(summary(&running).await["stoppedAtMs"], died);
    let unsaved_at = summary(&unsaved).await["stoppedAtMs"].as_u64().unwrap();
    assert!(unsaved_at <= after_restart);
    assert!(summary(&idle).await.get("stoppedAtMs").is_none());

    let events = all_events(&service).await;
    let mut stops: Vec<_> = events
        .iter()
        .filter(|event| event.kind == EventKind::Stopped)
        .map(|event| (event.sandbox_id.as_str(), event.stop_reason(), event.at_ms))
        .collect();
    let mut expected = vec![
        (stopped.as_str(), Some(StopReason::Api), stopped_at),
        (running.as_str(), Some(StopReason::Crash), died),
        (unsaved.as_str(), Some(StopReason::Crash), unsaved_at),
    ];
    stops.sort_by(|left, right| left.0.cmp(right.0));
    expected.sort_by(|left, right| left.0.cmp(right.0));
    assert_eq!(stops, expected);
    let unsaved_start = events
        .iter()
        .find(|event| event.sandbox_id == unsaved && event.kind == EventKind::Started)
        .unwrap();
    assert_eq!(unsaved_at, unsaved_start.at_ms);
    let service = reopen(&daemon, &runtime, service).await;
    assert_eq!(all_events(&service).await, events);
}

#[tokio::test]
async fn a_run_sandbox_left_by_a_restart_is_stopped_and_deleted_in_the_feed() {
    let daemon = crate::testing::Daemon::with_guest();
    let runtime = daemon.runtime().await;
    let service = daemon.service(runtime.clone()).await;
    let id = service
        .create(serde_json::from_str(BLOCKED).unwrap(), true)
        .await
        .unwrap()
        .meta
        .id;
    service.start(&id).await.unwrap();
    let service = reopen(&daemon, &runtime, service).await;
    assert!(service.entry(&id).await.is_err());
    assert_eq!(
        feed(&all_events(&service).await),
        [
            (EventKind::Created, id.as_str(), None),
            (EventKind::Started, id.as_str(), None),
            (EventKind::Stopped, id.as_str(), Some(StopReason::Crash)),
            (EventKind::Deleted, id.as_str(), None),
        ]
    );
}

#[tokio::test]
async fn a_cancelled_or_failing_api_stop_is_still_recorded_as_api() {
    use std::os::unix::fs::PermissionsExt;
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon.service(daemon.runtime().await).await;
    let id = created(&service, BLOCKED).await;
    service.start(&id).await.unwrap();
    let seen = all_events(&service).await.len();
    let _cut_short_or_finished =
        tokio::time::timeout(Duration::from_millis(5), service.stop(&id)).await;
    let event = next_event(&service, seen).await;
    assert_eq!(
        (event.kind, event.stop_reason()),
        (EventKind::Stopped, Some(StopReason::Api))
    );

    service.start(&id).await.unwrap();
    let directory = daemon.state_dir().join("sandboxes").join(&id);
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500)).unwrap();
    let failed = service.stop(&id).await;
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(failed.is_err());
    let events = all_events(&service).await;
    assert_eq!(
        feed(&events[seen + 1..]),
        [
            (EventKind::Started, id.as_str(), None),
            (EventKind::Stopped, id.as_str(), Some(StopReason::Api)),
        ]
    );
    service.start(&id).await.unwrap();
    let seen = all_events(&service).await.len();
    daemon.end_last_boot(0);
    let event = next_event(&service, seen).await;
    assert_eq!(event.stop_reason(), Some(StopReason::GuestExit));
}

#[tokio::test]
async fn an_exit_seen_late_keeps_the_time_the_worker_ended() {
    let daemon = crate::testing::Daemon::with_guest();
    let runtime = daemon.runtime().await;
    daemon.ignore_exits();
    let service = daemon.service(runtime.clone()).await;
    let late = created(&service, BLOCKED).await;
    let before_shutdown = created(&service, BLOCKED).await;
    service.start(&late).await.unwrap();
    daemon.end_last_boot(0);
    let ended = daemon.until_last_boot_ended().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let entry = service.entry(&late).await.unwrap();
    assert_eq!(service.summary(&entry).unwrap().state, "stopped");
    let stop = all_events(&service).await.pop().unwrap();
    assert_eq!(
        (stop.kind, stop.stop_reason()),
        (EventKind::Stopped, Some(StopReason::GuestExit))
    );
    assert!(stop.at_ms <= ended, "{} after {ended}", stop.at_ms);

    service.start(&before_shutdown).await.unwrap();
    daemon.end_last_boot(0);
    daemon.until_last_boot_ended().await;
    service.stop_all().await;
    let stop = all_events(&service).await.pop().unwrap();
    assert_eq!(
        (stop.sandbox_id.as_str(), stop.stop_reason()),
        (before_shutdown.as_str(), Some(StopReason::GuestExit))
    );
    for result in [
        service.start(&late).await.err(),
        service
            .create(serde_json::from_str(BLOCKED).unwrap(), false)
            .await
            .err(),
    ] {
        assert_eq!(result.map(|error| error.status()), Some(503));
    }
}

#[tokio::test]
async fn a_vm_killed_while_kumobad_shuts_down_records_shutdown() {
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon.service(daemon.runtime().await).await;
    let id = created(&service, BLOCKED).await;
    service.start(&id).await.unwrap();
    let entry = service.entry(&id).await.unwrap();
    let held = entry.sandbox.lock().await;
    let stopping = {
        let service = service.clone();
        tokio::spawn(async move { service.stop_all().await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    daemon.end_last_boot(143);
    daemon.until_last_boot_ended().await;
    drop(held);
    stopping.await.unwrap();
    let stop = all_events(&service).await.pop().unwrap();
    assert_eq!(
        (stop.kind, stop.stop_reason()),
        (EventKind::Stopped, Some(StopReason::Shutdown))
    );
}

#[tokio::test]
async fn a_shutdown_past_its_deadline_still_closes_every_run_with_its_intent() {
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon.service(daemon.runtime().await).await;
    let stuck = created(&service, BLOCKED).await;
    let stopping = created(&service, BLOCKED).await;
    service.start(&stuck).await.unwrap();
    service.start(&stopping).await.unwrap();
    let stuck_entry = service.entry(&stuck).await.unwrap();
    let stopping_entry = service.entry(&stopping).await.unwrap();
    let _stuck = stuck_entry.sandbox.lock().await;
    let _stopping = stopping_entry.sandbox.lock().await;
    stopping_entry.intend(Some(StopReason::Api));
    let begun = std::time::Instant::now();
    service.stop_all_within(Duration::from_millis(200)).await;
    assert!(begun.elapsed() < Duration::from_secs(2));
    let mut stops: Vec<_> = all_events(&service)
        .await
        .into_iter()
        .filter(|event| event.kind == EventKind::Stopped)
        .map(|event| (event.sandbox_id.clone(), event.stop_reason()))
        .collect();
    stops.sort_by(|left, right| left.0.cmp(&right.0));
    let mut expected = vec![
        (stuck, Some(StopReason::Shutdown)),
        (stopping, Some(StopReason::Api)),
    ];
    expected.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(stops, expected);
}

#[tokio::test]
async fn a_daemon_lost_with_its_vms_is_stamped_at_its_last_heartbeat() {
    let daemon = crate::testing::Daemon::with_guest();
    let runtime = daemon.runtime().await;
    let service = daemon.service(runtime.clone()).await;
    let id = created(&service, BLOCKED).await;
    service.start(&id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let before_beat = now_ms();
    service.reap().await;
    daemon.shut(&runtime, service).await;
    let started = std::fs::metadata(
        daemon
            .state_dir()
            .join("sandboxes")
            .join(&id)
            .join("worker.log"),
    )
    .unwrap()
    .modified()
    .unwrap();
    assert!(crate::access_log::epoch_ms(started) < before_beat);
    let service = daemon.service(runtime.clone()).await;
    let entry = service.entry(&id).await.unwrap();
    let stopped = entry.meta().stopped_at_ms.unwrap();
    assert!(
        stopped >= before_beat,
        "{stopped} is before the last heartbeat {before_beat}"
    );
}

#[tokio::test]
async fn a_new_run_does_not_report_the_previous_runs_exit() {
    let daemon = crate::testing::Daemon::with_guest();
    let runtime = daemon.runtime().await;
    let mut sandbox = runtime
        .create(SandboxConfig::new(daemon.image()))
        .await
        .unwrap();
    sandbox.start().await.unwrap();
    daemon.end_last_boot(0);
    daemon.until_last_boot_ended().await;
    assert_eq!(sandbox.state().unwrap(), State::Stopped);
    sandbox.start().await.unwrap();
    assert!(sandbox.take_exit().is_none());
    sandbox.stop().await.unwrap();
    assert!(sandbox.take_exit().is_some_and(|exit| exit.clean()));
}

#[tokio::test]
async fn a_shutdown_records_a_stop_for_every_running_sandbox() {
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon.service(daemon.runtime().await).await;
    let first = created(&service, BLOCKED).await;
    let second = created(&service, BLOCKED).await;
    let idle = created(&service, BLOCKED).await;
    service.start(&first).await.unwrap();
    service.start(&second).await.unwrap();
    let before = now_ms();
    service.stop_all().await;
    let after = now_ms();
    let mut stops: Vec<_> = all_events(&service)
        .await
        .into_iter()
        .filter(|event| event.kind == EventKind::Stopped)
        .map(|event| {
            assert!((before..=after).contains(&event.at_ms));
            (event.sandbox_id.clone(), event.stop_reason())
        })
        .collect();
    stops.sort_by(|left, right| left.0.cmp(&right.0));
    let mut expected = vec![
        (first, Some(StopReason::Shutdown)),
        (second, Some(StopReason::Shutdown)),
    ];
    expected.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(stops, expected);
    assert!(
        service
            .entry(&idle)
            .await
            .unwrap()
            .meta()
            .stopped_at_ms
            .is_none()
    );
}

#[tokio::test]
async fn a_second_move_commit_sees_a_deleted_source_as_missing() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let id = created(&service, BLOCKED).await;
    let entry = service.entry(&id).await.unwrap();
    let revision = transfer::revision(&entry.meta());
    let lock = entry.sandbox.lock().await;
    let first = service.delete_unchanged(&id, 0, Some(&revision));
    let second = service.delete_unchanged(&id, 0, Some(&revision));
    tokio::pin!(first, second);
    assert!(futures_util::poll!(&mut first).is_pending());
    assert!(futures_util::poll!(&mut second).is_pending());
    drop(lock);
    first.await.unwrap();
    assert_eq!(second.await.unwrap_err().status(), 404);
}

#[tokio::test]
async fn a_timer_update_queued_behind_deletion_cannot_recreate_metadata() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let id = created(&service, BLOCKED).await;
    let entry = service.entry(&id).await.unwrap();
    let held = entry.sandbox.lock().await;
    let request = serde_json::from_str(r#"{"autoDeleteMinutes":null}"#).unwrap();
    let delete = service.delete(&id);
    let patch = service.update(&id, request);
    tokio::pin!(delete, patch);
    assert!(futures_util::poll!(&mut delete).is_pending());
    assert!(futures_util::poll!(&mut patch).is_pending());
    drop(held);
    delete.await.unwrap();
    let Err(error) = patch.await else {
        panic!("updated a deleted sandbox")
    };
    assert_eq!(error.status(), 404);
    assert!(!service.meta_path(&id).exists());
}

#[tokio::test]
async fn racing_deletes_record_one_deletion() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let id = created(&service, BLOCKED).await;
    let entry = service.entry(&id).await.unwrap();
    let held = entry.sandbox.lock().await;
    let deletes: Vec<_> = (0..2)
        .map(|_| {
            let service = service.clone();
            let id = id.clone();
            tokio::spawn(async move { service.delete(&id).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(held);
    for delete in deletes {
        let _ = delete.await.unwrap();
    }
    service.reap().await;
    assert_eq!(
        feed(&all_events(&service).await),
        [
            (EventKind::Created, id.as_str(), None),
            (EventKind::Deleted, id.as_str(), None),
        ]
    );
}

#[tokio::test]
async fn deleting_a_running_sandbox_records_its_stop_then_its_deletion() {
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon.service(daemon.runtime().await).await;
    let id = created(&service, BLOCKED).await;
    service.start(&id).await.unwrap();
    service.delete(&id).await.unwrap();
    assert_eq!(
        feed(&all_events(&service).await),
        [
            (EventKind::Created, id.as_str(), None),
            (EventKind::Started, id.as_str(), None),
            (EventKind::Stopped, id.as_str(), Some(StopReason::Api)),
            (EventKind::Deleted, id.as_str(), None),
        ]
    );
}

#[tokio::test]
async fn a_restarted_daemon_keeps_native_memory_out_of_moves_and_cold_boots() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime().await;
    let image = tempfile::tempdir().unwrap();
    for name in ["root.raw", "aux.img"] {
        std::fs::write(image.path().join(name), name).unwrap();
    }
    std::fs::write(
        image.path().join("machine.json"),
        br#"{"cpus":1,"memory_mib":512}"#,
    )
    .unwrap();
    let sandbox = runtime
        .create(SandboxConfig::new(image.path()))
        .await
        .unwrap();
    let id = sandbox.id().to_string();
    drop(sandbox);
    let dir = daemon
        .state_dir()
        .join("sandboxes")
        .join(&id)
        .canonicalize()
        .unwrap();
    let path = dir.join("manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest["version"] = 4.into();
    manifest["memory"] = serde_json::json!({"directory":dir.join("memory")});
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let mut adopted = meta(0, None);
    adopted.id = id.clone();
    std::fs::create_dir_all(daemon.meta_dir()).unwrap();
    std::fs::write(
        daemon.meta_dir().join(format!("{id}.json")),
        serde_json::to_vec(&adopted).unwrap(),
    )
    .unwrap();
    let service = daemon.service(runtime).await;
    let entry = service.entry(&id).await.unwrap();
    {
        let _lock = entry.sandbox.lock().await;
        assert!(service.summary(&entry).unwrap().hibernated);
    }
    assert!(service.export(&id).await.is_err());
    assert!(service.delete_unchanged(&id, 0, None).await.is_err());
    assert!(service.resume(&id).await.is_err());
    assert!(service.summary(&entry).unwrap().hibernated);
    assert!(!dir.join("worker.log").exists());
}

fn labeled_open_create(team: &str, env: &str) -> CreateRequest {
    serde_json::from_value(serde_json::json!({
        "image": "default",
        "labels": {"team": team, "env": env},
        "network": {"mode": "open", "hosts": []},
    }))
    .unwrap()
}

fn labels_patch(labels: &serde_json::Value) -> UpdateRequest {
    serde_json::from_value(serde_json::json!({ "labels": labels })).unwrap()
}

async fn run_concurrent_index_mutations(service: Arc<Service>, ids: Vec<String>) {
    let label_svc = service.clone();
    let label_ids = ids.clone();
    let labels_task = tokio::spawn(async move {
        for round in 0..8 {
            for (idx, id) in label_ids.iter().enumerate() {
                let team = if (idx + round) % 2 == 0 {
                    "alpha"
                } else {
                    "beta"
                };
                let patch = if round % 3 == 0 {
                    labels_patch(&serde_json::json!({"team": team}))
                } else {
                    labels_patch(&serde_json::json!({"team": team, "env": "prod", "tier": "hot"}))
                };
                let _ = label_svc.update(id, patch).await;
            }
        }
    });

    let secret_svc = service.clone();
    let secret_ids = ids.clone();
    let secrets_task = tokio::spawn(async move {
        for round in 0..6 {
            for (idx, id) in secret_ids.iter().enumerate() {
                let mut specs = vec![secret("shared-a", "api.example.com", "SHARED_A")];
                if (idx + round) % 2 == 0 {
                    specs.push(secret("shared-b", "other.example.com", "SHARED_B"));
                }
                let _ = secret_svc.put_secrets(id, specs).await;
            }
            let _ = secret_svc.delete_secrets(&["shared-a".to_string()]).await;
            if let Some(id) = secret_ids.first() {
                let _ = secret_svc.update(id, network(&["api.example.com"])).await;
                let _ = secret_svc
                    .update(
                        id,
                        serde_json::from_value(serde_json::json!({
                            "network": {"mode": "open", "hosts": []},
                        }))
                        .unwrap(),
                    )
                    .await;
            }
        }
    });

    let run_svc = service.clone();
    let run_ids = ids[..4].to_vec();
    let lifecycle_task = tokio::spawn(async move {
        for _ in 0..4 {
            for id in &run_ids {
                let _ = run_svc.start(id).await;
                let _ = run_svc.stop(id).await;
            }
        }
    });

    let churn_svc = service.clone();
    let delete_targets = ids[6..].to_vec();
    let churn_task = tokio::spawn(async move {
        let mut extras = Vec::new();
        for idx in 0..4 {
            let team = if idx % 2 == 0 { "alpha" } else { "gamma" };
            if let Ok(summary) = churn_svc
                .create(labeled_open_create(team, "ephemeral"), false)
                .await
            {
                let _ = churn_svc
                    .put_secrets(
                        &summary.meta.id,
                        vec![secret("ephemeral-sec", "api.example.com", "EPHEMERAL_SEC")],
                    )
                    .await;
                extras.push(summary.meta.id);
            }
        }
        for id in delete_targets.into_iter().chain(extras.into_iter().take(2)) {
            let _ = churn_svc.delete(&id).await;
        }
    });

    let verify_svc = service.clone();
    let verify_task = tokio::spawn(async move {
        let filter = vec![("team".to_string(), "alpha".to_string())];
        for _ in 0..25 {
            verify_svc.assert_indexes_consistent().await;
            let _ = verify_svc.list(&[], None, 50).await;
            let _ = verify_svc.list(&filter, None, 50).await;
            tokio::task::yield_now().await;
        }
    });

    labels_task.await.unwrap();
    secrets_task.await.unwrap();
    lifecycle_task.await.unwrap();
    churn_task.await.unwrap();
    verify_task.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn secondary_indexes_stay_consistent_under_concurrent_mutations() {
    let daemon = crate::testing::Daemon::with_trusting_guest();
    let (service, _store) = daemon.service_with_secrets().await;
    let runtime = service.runtime.clone();

    let mut ids = Vec::new();
    for idx in 0..8 {
        let team = if idx % 2 == 0 { "alpha" } else { "beta" };
        let env = if idx % 3 == 0 { "prod" } else { "dev" };
        let summary = service
            .create(labeled_open_create(team, env), false)
            .await
            .unwrap();
        ids.push(summary.meta.id);
    }
    service.assert_indexes_consistent().await;

    run_concurrent_index_mutations(service.clone(), ids).await;
    service.assert_indexes_consistent().await;

    // Verify indexed list queries match a full scan of entries.
    let (all, truncated) = service.list(&[], None, 100).await.unwrap();
    assert!(!truncated);
    let alpha_filter = vec![("team".to_string(), "alpha".to_string())];
    let (alpha_listed, _) = service.list(&alpha_filter, None, 100).await.unwrap();
    let expected_alpha: Vec<String> = all
        .iter()
        .filter(|s| s.meta.labels.get("team").map(String::as_str) == Some("alpha"))
        .map(|s| s.meta.id.clone())
        .collect();
    let actual_alpha: Vec<String> = alpha_listed.iter().map(|s| s.meta.id.clone()).collect();
    assert_eq!(actual_alpha, expected_alpha);

    // Reopen / reconcile from disk and re-verify secondary indexes.
    let expected_ids: Vec<String> = all.iter().map(|s| s.meta.id.clone()).collect();
    let reopened = reopen(&daemon, &runtime, service).await;
    reopened.assert_indexes_consistent().await;
    let (reopened_all, _) = reopened.list(&[], None, 100).await.unwrap();
    let reopened_ids: Vec<String> = reopened_all.iter().map(|s| s.meta.id.clone()).collect();
    assert_eq!(reopened_ids, expected_ids);
}

fn stg1_route_json(proxy: &str, password: &str) -> serde_json::Value {
    serde_json::json!([{
        "name": "stg1",
        "hosts": ["stg.example.com"],
        "action": "proxy",
        "proxy": proxy,
        "auth": { "type": "basic", "username": "stg1", "password": password }
    }])
}

#[tokio::test]
async fn egress_routes_persist_without_passwords_survive_network_patch_and_recover_after_restart() {
    let daemon = crate::testing::Daemon::with_trusting_guest();
    let policy_handle = kumoba::ProxyPolicyHandle::new(
        kumoba::ProxyPolicy::from_json(
            br#"{"proxies":[{"url":"http://proxy1.corp.example:3128","allowByName":["stg.example.com","*.stg.example.com"]}]}"#,
        )
        .unwrap(),
    );
    let policy_for_config = policy_handle.clone();
    let runtime = daemon.runtime_with(Duration::from_millis(300), 4).await;
    let service = daemon
        .open_service_configured(runtime.clone(), SecretStore::new(), |cfg| {
            cfg.proxy_policy = policy_for_config;
        })
        .await;

    // GET /v1/info advertises capability & canonical allowed proxies (no secrets)
    let info = service.info();
    assert!(info.egress.routes);
    assert_eq!(info.egress.allowed_proxies.len(), 1);
    assert_eq!(
        info.egress.allowed_proxies[0].url.to_string(),
        "http://proxy1.corp.example:3128"
    );

    // 1. Disallowed proxy is refused with 422 proxy_not_allowed naming host
    let bad_req: CreateRequest = serde_json::from_value(serde_json::json!({
        "image": "default",
        "egressRoutes": [{
            "name": "bad",
            "hosts": ["stg.example.com"],
            "action": "proxy",
            "proxy": "http://unknown.corp.example:3128"
        }]
    }))
    .unwrap();
    let err = service.create(bad_req, false).await.unwrap_err();
    assert_eq!(err.status(), 422);
    assert_eq!(err.code(), "proxy_not_allowed");

    // 2. Allowed proxy with Basic credentials succeeds; password is never returned or persisted
    let secret_pw = "super-secret-proxy-password-999";
    let ok_req: CreateRequest = serde_json::from_value(serde_json::json!({
        "image": "default",
        "egressRoutes": stg1_route_json("http://PROXY1.CORP.EXAMPLE:3128/", secret_pw)
    }))
    .unwrap();
    let created = service.create(ok_req, false).await.unwrap();
    let id = created.meta.id.clone();
    assert_eq!(created.meta.egress_routes.len(), 1);
    assert_eq!(
        created.egress_route_credentials,
        Some(kumoba::RouteCredentialsStatus::Loaded)
    );
    assert!(!serde_json::to_string(&created).unwrap().contains(secret_pw));
    let meta_bytes = std::fs::read_to_string(service.meta_path(&id)).unwrap();
    assert!(!meta_bytes.contains(secret_pw));
    assert!(meta_bytes.contains("\"passwordRequired\":true"));

    // 3. PATCH network without egressRoutes leaves egressRoutes intact (E4)
    let net_only: UpdateRequest = serde_json::from_value(serde_json::json!({
        "network": { "mode": "allowlist", "hosts": ["stg.example.com"] }
    }))
    .unwrap();
    let updated = service.update(&id, net_only).await.unwrap();
    assert_eq!(updated.summary.meta.egress_routes.len(), 1);
    assert_eq!(
        updated.summary.egress_route_credentials,
        Some(kumoba::RouteCredentialsStatus::Loaded)
    );

    // 4. Simulated daemon restart: routes persist, credentials report Missing until re-sent (E3)
    let policy_reopen = policy_handle.clone();
    drop(service);
    let reopened = daemon
        .open_service_configured(runtime, SecretStore::new(), |cfg| {
            cfg.proxy_policy = policy_reopen;
        })
        .await;
    let entry = reopened.entry(&id).await.unwrap();
    let after_restart = reopened.summary(&entry).unwrap();
    assert_eq!(after_restart.meta.egress_routes.len(), 1);
    assert_eq!(
        after_restart.egress_route_credentials,
        Some(kumoba::RouteCredentialsStatus::Missing)
    );

    // 5. Re-supplying credentials via PATCH restores Loaded; explicit [] clears routes
    let restore: UpdateRequest = serde_json::from_value(serde_json::json!({
        "egressRoutes": stg1_route_json("http://proxy1.corp.example:3128", secret_pw)
    }))
    .unwrap();
    let restored = reopened.update(&id, restore).await.unwrap();
    assert_eq!(
        restored.summary.egress_route_credentials,
        Some(kumoba::RouteCredentialsStatus::Loaded)
    );

    let clear: UpdateRequest = serde_json::from_value(serde_json::json!({
        "egressRoutes": []
    }))
    .unwrap();
    let cleared = reopened.update(&id, clear).await.unwrap();
    assert_eq!(cleared.summary.meta.egress_routes, []);
    assert_eq!(cleared.summary.egress_route_credentials, None);
}
