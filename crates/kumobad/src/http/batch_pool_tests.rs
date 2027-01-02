use crate::{
    http::{Api, Listener},
    listen::Limits,
    service::Service,
    testing::Daemon,
    tls::testing::Authority,
    tokens::Tokens,
};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full};
use hyper::{Request, Version};
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::{Value, json};
use std::{
    os::unix::fs::PermissionsExt,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::net::{TcpStream, UnixStream};

const TOKEN: &str = "test-batch-pool-token";

async fn send_json(service: &Arc<Service>, method: &str, path: &str, body: Value) -> (u16, Value) {
    let (server, client) = UnixStream::pair().unwrap();
    let api = Arc::new(Api {
        service: service.clone(),
        tokens: Arc::new(Tokens::fixed(TOKEN.as_bytes())),
    });
    crate::listen::serve(server, api, Listener::SecureApi, Limits::default());
    let mut sender = crate::dial::handshake(client).await.unwrap();
    let payload = if body.is_null() {
        Bytes::new()
    } else {
        Bytes::from(body.to_string())
    };
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost")
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json")
        .body(Full::new(payload))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

#[tokio::test]
async fn batch_create_256_sandboxes_and_bulk_delete_by_label() {
    let daemon = Daemon::new();
    let runtime = daemon.runtime_with(Duration::from_secs(10), 16).await;
    let service = daemon.service(runtime).await;

    // Create 256 stopped sandboxes with shared + per-item labels in a single batch call.
    let items: Vec<Value> = (0..256)
        .map(|i| json!({"labels": {"shard": format!("s-{i}"), "group": if i < 200 { "a" } else { "b" }}}))
        .collect();
    let (status, created) = send_json(
        &service,
        "POST",
        "/v1/sandboxes/batch",
        json!({
            "action": "create",
            "count": 256,
            "image": "default",
            "labels": {"run_id": "batch-256"},
            "items": items,
            "start": false
        }),
    )
    .await;
    assert_eq!(status, 200, "{created}");
    assert_eq!(created["succeeded"].as_array().unwrap().len(), 256);
    assert_eq!(created["failed"].as_array().unwrap().len(), 0);
    assert_eq!(created["sandboxes"][0]["labels"]["shard"], "s-0");
    assert_eq!(created["sandboxes"][255]["labels"]["shard"], "s-255");

    // DELETE /v1/sandboxes without a label filter MUST be rejected with 400!
    let (status, refused) = send_json(&service, "DELETE", "/v1/sandboxes", Value::Null).await;
    assert_eq!(status, 400, "{refused}");

    // dryRun=true reports matching sandboxes without deleting them.
    let (status, dry) = send_json(
        &service,
        "DELETE",
        "/v1/sandboxes?label=run_id:batch-256&label=group:a&dryRun=true",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{dry}");
    assert_eq!(dry["dryRun"], true);
    assert_eq!(dry["deleted"].as_array().unwrap().len(), 200);

    // Real bulk delete removes only group:a (200) and leaves group:b (56).
    let (status, deleted) = send_json(
        &service,
        "DELETE",
        "/v1/sandboxes?label=run_id:batch-256&label=group:a",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted["dryRun"], false);
    assert_eq!(deleted["deleted"].as_array().unwrap().len(), 200);
    assert_eq!(deleted["failed"].as_array().unwrap().len(), 0);

    let (status, listed) =
        send_json(&service, "GET", "/v1/sandboxes?limit=1000", Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(listed["sandboxes"].as_array().unwrap().len(), 56);
}

#[tokio::test]
async fn batch_lifecycle_start_stop_delete_and_renew_leases() {
    let daemon = Daemon::with_guest();
    let runtime = daemon.runtime_with(Duration::from_secs(10), 8).await;
    let service = daemon.service(runtime).await;

    let (status, created) = send_json(
        &service,
        "POST",
        "/v1/sandboxes/batch",
        json!({
            "action": "create",
            "count": 3,
            "image": "default",
            "labels": {"suite": "eval"},
            "leaseSeconds": 20,
            "maxLifetimeSeconds": 300,
            "deleteOnExpiry": true,
            "start": true
        }),
    )
    .await;
    assert_eq!(status, 200, "{created}");
    let ids: Vec<String> = created["sandboxes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids.len(), 3);
    assert!(created["sandboxes"][0]["expiresAtMs"].is_u64());
    assert!(created["sandboxes"][0]["leaseExpiresAtMs"].is_u64());

    // Renew leases on all 3 sandboxes.
    let (status, renewed) = send_json(
        &service,
        "POST",
        "/v1/sandboxes/renew-leases",
        json!({"ids": ids, "leaseSeconds": 90}),
    )
    .await;
    assert_eq!(status, 200, "{renewed}");
    assert_eq!(renewed["renewed"].as_array().unwrap().len(), 3);
    assert_eq!(renewed["failed"].as_array().unwrap().len(), 0);

    // Batch stop all 3.
    let (status, stopped) = send_json(
        &service,
        "POST",
        "/v1/sandboxes/batch",
        json!({"action": "stop", "ids": ids}),
    )
    .await;
    assert_eq!(status, 200, "{stopped}");
    assert_eq!(stopped["succeeded"].as_array().unwrap().len(), 3);
    assert!(
        stopped["sandboxes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["state"] == "stopped")
    );

    // Batch delete all 3 plus a missing ID to verify partial failure reporting.
    let mut delete_ids = ids.clone();
    delete_ids.push("missing-sbx".into());
    let (status, deleted) = send_json(
        &service,
        "POST",
        "/v1/sandboxes/batch",
        json!({"action": "delete", "ids": delete_ids}),
    )
    .await;
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted["succeeded"].as_array().unwrap().len(), 3);
    assert_eq!(deleted["failed"].as_array().unwrap().len(), 1);
    assert_eq!(deleted["failed"][0]["id"], "missing-sbx");
}

async fn wait_for_pool_ready(service: &Arc<Service>, name: &str, target: u64) -> Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (status, pool) =
            send_json(service, "GET", &format!("/v1/pools/{name}"), Value::Null).await;
        assert_eq!(status, 200, "{pool}");
        if pool["ready"].as_u64().unwrap_or(0) >= target {
            return pool;
        }
        assert!(
            Instant::now() < deadline,
            "pool {name} never reached ready={target}; last={pool}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn warm_pool_create_claim_replenish_and_delete() {
    let daemon = Daemon::with_guest();
    let runtime = daemon.runtime_with(Duration::from_secs(10), 8).await;
    let service = daemon.service(runtime).await;

    let (status, created) = send_json(
        &service,
        "POST",
        "/v1/pools",
        json!({
            "name": "eval-workers",
            "image": "default",
            "cpu": 1,
            "memoryMib": 512,
            "labels": {"pool": "eval-workers", "role": "worker"},
            "maxLifetimeSeconds": 180,
            "leaseSeconds": 45,
            "deleteOnExpiry": true,
            "minWarm": 2,
            "maxWarm": 3,
            "warmState": "running"
        }),
    )
    .await;
    assert_eq!(status, 200, "{created}");
    assert_eq!(created["name"], "eval-workers");
    assert_eq!(created["minWarm"], 2);

    // Wait until background replenisher boots 2 warm sandboxes.
    let pool = wait_for_pool_ready(&service, "eval-workers", 2).await;
    assert_eq!(pool["ready"], 2);

    // /metrics exposes pool gauges.
    let metrics = crate::metrics::host(&service).await.into_string();
    assert!(metrics.contains("kumobad_pool_ready{pool=\"eval-workers\"} 2"));
    assert!(metrics.contains("kumobad_pool_min_warm{pool=\"eval-workers\"} 2"));

    // Claim atomically pops a ready warm sandbox, merges episode labels and starts TTL/lease timers.
    let (status, claimed) = send_json(
        &service,
        "POST",
        "/v1/pools/eval-workers/claim",
        json!({
            "labels": {"episode": "ep-42", "shard": "0"},
            "leaseSeconds": 60
        }),
    )
    .await;
    assert_eq!(status, 200, "{claimed}");
    assert_eq!(claimed["warm"], true);
    assert_eq!(claimed["pool"], "eval-workers");
    assert_eq!(claimed["state"], "started");
    assert_eq!(claimed["labels"]["pool"], "eval-workers");
    assert_eq!(claimed["labels"]["role"], "worker");
    assert_eq!(claimed["labels"]["episode"], "ep-42");
    assert_eq!(claimed["labels"]["shard"], "0");
    assert_eq!(claimed["maxLifetimeSeconds"], 180);
    assert_eq!(claimed["leaseSeconds"], 60);
    assert!(claimed["expiresAtMs"].is_u64());
    assert!(claimed["leaseExpiresAtMs"].is_u64());
    let claimed_id = claimed["id"].as_str().unwrap().to_string();

    // Background replenisher refills back to minWarm == 2!
    let replenished = wait_for_pool_ready(&service, "eval-workers", 2).await;
    assert_eq!(replenished["ready"], 2);

    // List pools returns the pool.
    let (status, list) = send_json(&service, "GET", "/v1/pools", Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(list["pools"].as_array().unwrap().len(), 1);

    // Delete pool tears down its unclaimed warm sandboxes while leaving the claimed sandbox intact!
    let (status, deleted) =
        send_json(&service, "DELETE", "/v1/pools/eval-workers", Value::Null).await;
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted["deleted"], true);
    assert_eq!(deleted["removedWarm"], 2);

    // Claimed sandbox is still alive; pool itself is 404.
    let (status, still_there) = send_json(
        &service,
        "GET",
        &format!("/v1/sandboxes/{claimed_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{still_there}");
    assert_eq!(still_there["state"], "started");
    let (status, _) = send_json(&service, "GET", "/v1/pools/eval-workers", Value::Null).await;
    assert_eq!(status, 404);

    // Empty pool with fallbackCreate: false returns 409 pool_empty, and fallbackCreate: true boots cold.
    let (status, _) = send_json(
        &service,
        "POST",
        "/v1/pools",
        json!({"name": "cold-only", "image": "default", "minWarm": 0}),
    )
    .await;
    assert_eq!(status, 200);
    let (status, empty) = send_json(
        &service,
        "POST",
        "/v1/pools/cold-only/claim",
        json!({"fallbackCreate": false}),
    )
    .await;
    assert_eq!(status, 409, "{empty}");
    assert_eq!(empty["error"], "pool_empty");

    let (status, cold) = send_json(
        &service,
        "POST",
        "/v1/pools/cold-only/claim",
        json!({"fallbackCreate": true, "labels": {"mode": "cold"}}),
    )
    .await;
    assert_eq!(status, 200, "{cold}");
    assert_eq!(cold["warm"], false);
    assert_eq!(cold["labels"]["mode"], "cold");
}

#[tokio::test]
async fn warm_pool_paused_state_pauses_warm_slots_and_resumes_on_claim() {
    // Build a minimal worker that boots the mock guest and answers `pause`/`resume` with `ok`.
    let daemon = Daemon::with_guest();
    let worker_path = daemon.state_dir().parent().unwrap().join("worker");
    let boots = daemon.state_dir().parent().unwrap().join("boots");
    std::fs::write(
        &worker_path,
        format!(
            r#"#!/bin/sh
IFS= read -r config
dir=${{config#*\"socket\":\"}}
dir=${{dir%%/agent.sock\"*}}
printf '%s\n' "$dir" >> '{}'
while IFS= read -r cmd; do
    case "$cmd" in
        pause|resume) echo ok ;;
        *) echo "error unknown" ;;
    esac
done
"#,
            boots.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&worker_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let runtime = daemon.runtime_with(Duration::from_secs(10), 4).await;
    let service = daemon.service(runtime).await;

    let (status, _) = send_json(
        &service,
        "POST",
        "/v1/pools",
        json!({
            "name": "paused-pool",
            "image": "default",
            "minWarm": 1,
            "warmState": "paused"
        }),
    )
    .await;
    assert_eq!(status, 200);
    wait_for_pool_ready(&service, "paused-pool", 1).await;

    // Verify the sitting warm sandbox is paused.
    let (_, listed) = send_json(&service, "GET", "/v1/sandboxes", Value::Null).await;
    assert_eq!(listed["sandboxes"][0]["paused"], true);

    // Claiming resumes it cleanly.
    let (status, claimed) = send_json(
        &service,
        "POST",
        "/v1/pools/paused-pool/claim",
        json!({"labels": {"episode": "p-1"}}),
    )
    .await;
    assert_eq!(status, 200, "{claimed}");
    assert_eq!(claimed["warm"], true);
    assert_eq!(claimed["state"], "started");
    assert!(claimed.get("paused").is_none());

    let (status, _) = send_json(&service, "DELETE", "/v1/pools/paused-pool", Value::Null).await;
    assert_eq!(status, 200);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn http2_multiplexes_4096_concurrent_streams_over_tcp_and_tls() {
    let daemon = Daemon::new();
    let runtime = daemon.runtime_with(Duration::from_secs(5), 4).await;
    let service = daemon.service(runtime).await;
    let dir = tempfile::tempdir().unwrap();
    let authority = Authority::new("kumoba h2 test CA");
    let server_cert = authority.server();

    // 1. Plain TCP HTTP/2 prior knowledge (h2c) with 4,096 concurrent streams!
    let plain_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let plain_addr = plain_listener.local_addr().unwrap();
    let api = Arc::new(Api {
        service: service.clone(),
        tokens: Arc::new(Tokens::fixed(TOKEN.as_bytes())),
    });
    let api_plain = api.clone();
    let accept_plain = tokio::spawn(async move {
        if let Ok((stream, _)) = plain_listener.accept().await {
            crate::listen::serve(
                stream,
                api_plain,
                Listener::Api,
                Limits::for_open_files(131_072),
            );
        }
    });

    let tcp = TcpStream::connect(plain_addr).await.unwrap();
    let (sender, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .handshake::<_, Empty<Bytes>>(TokioIo::new(tcp))
        .await
        .unwrap();
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..4096usize {
        let mut sender = sender.clone();
        tasks.spawn(async move {
            let path = if i % 2 == 0 { "/healthz" } else { "/v1/images" };
            let request = Request::builder()
                .method("GET")
                .uri(path)
                .header("authorization", format!("Bearer {TOKEN}"))
                .body(Empty::<Bytes>::new())
                .unwrap();
            let response = sender.send_request(request).await.unwrap();
            assert_eq!(response.version(), Version::HTTP_2);
            assert_eq!(response.status().as_u16(), 200);
            assert!(response.headers().get(hyper::header::CONNECTION).is_none());
            let _ = response.into_body().collect().await.unwrap();
        });
    }
    let mut completed = 0usize;
    while let Some(res) = tasks.join_next().await {
        res.unwrap();
        completed += 1;
    }
    assert_eq!(completed, 4096);
    drop(sender);
    conn_task.abort();
    accept_plain.abort();

    // 2. TLS with ALPN `h2` negotiation!
    let cert_path = crate::tls::testing::write(dir.path(), "cert.pem", &server_cert.pem);
    let key_path = crate::tls::testing::write(dir.path(), "key.pem", &server_cert.key_pem);
    let tls = crate::tls::Tls::open(crate::tls::TlsFiles {
        prefix: "KUMOBAD",
        cert: cert_path,
        key: key_path,
        client_ca: None,
        pairing: false,
    })
    .unwrap();
    let tls_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls_addr = tls_listener.local_addr().unwrap();
    let acceptor = tls.acceptors().api;
    let accept_tls = tokio::spawn(async move {
        if let Ok((stream, _)) = tls_listener.accept().await
            && let Ok(tls_stream) = acceptor.accept(stream).await
        {
            crate::listen::serve(
                tls_stream,
                api,
                Listener::Api,
                Limits::for_open_files(131_072),
            );
        }
    });

    let mut client_cfg = (*authority.client_config(None)).clone();
    client_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));
    let stream = TcpStream::connect(tls_addr).await.unwrap();
    let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let tls_stream = connector.connect(server_name, stream).await.unwrap();
    assert_eq!(
        tls_stream.get_ref().1.alpn_protocol(),
        Some(b"h2".as_slice())
    );

    let (mut h2_sender, h2_conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .handshake::<_, Empty<Bytes>>(TokioIo::new(tls_stream))
        .await
        .unwrap();
    let h2_task = tokio::spawn(async move {
        let _ = h2_conn.await;
    });
    let request = Request::builder()
        .method("GET")
        .uri("/v1/images")
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Empty::<Bytes>::new())
        .unwrap();
    let response = h2_sender.send_request(request).await.unwrap();
    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(response.status().as_u16(), 200);
    h2_task.abort();
    accept_tls.abort();
}
