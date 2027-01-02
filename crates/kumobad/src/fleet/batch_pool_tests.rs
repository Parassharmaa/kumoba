use super::{
    Fleet,
    health::Registry,
    hosts::{Credentials, NewHost, Store},
};
use crate::{http::Listener, service::Service, testing::Daemon, tokens::Tokens};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::net::{UnixListener, UnixStream};

const HOST_TOKEN: &[u8] = b"fleet-batch-pool-host-token";
const FLEET_TOKEN: &str = "fleet-batch-pool-token";

struct HostNode {
    _daemon: Daemon,
    _runtime: kumoba::Runtime,
    service: Arc<Service>,
    id: String,
    socket: PathBuf,
    accept: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Drop for HostNode {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl HostNode {
    async fn new(max_running: usize, guest: bool) -> Self {
        let daemon = if guest {
            Daemon::with_guest()
        } else {
            Daemon::new()
        };
        let runtime = daemon
            .runtime_with(Duration::from_secs(10), max_running)
            .await;
        let service = daemon
            .service_with(runtime.clone(), BTreeMap::new(), crate::service::Drain::Off)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let api = Arc::new(crate::http::Api {
            service: service.clone(),
            tokens: Arc::new(Tokens::fixed(HOST_TOKEN)),
        });
        let accept = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                crate::listen::serve(
                    stream,
                    api.clone(),
                    Listener::Api,
                    crate::listen::Limits::default(),
                );
            }
        });
        Self {
            id: service.info().host_id,
            _daemon: daemon,
            _runtime: runtime,
            service,
            socket,
            accept,
            _dir: dir,
        }
    }

    fn record(&self) -> NewHost {
        NewHost {
            host_id: self.id.clone(),
            url: format!("unix://{}", self.socket.display()),
            preview_url: None,
            labels: BTreeMap::new(),
            credentials: Credentials {
                token: String::from_utf8(HOST_TOKEN.to_vec()).unwrap(),
                ca_pem: None,
                fingerprint: None,
                cert_pem: None,
                key_pem: None,
            },
        }
    }
}

async fn make_fleet(hosts: &[&HostNode]) -> (Arc<Fleet>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("hosts.json"), &dir.path().join("key")).unwrap();
    for host in hosts {
        store.add(host.record()).unwrap();
    }
    let registry = Registry::open(store).unwrap();
    registry.poll_all().await;
    let mut fleet = Fleet::new(registry, Arc::new(Tokens::fixed(FLEET_TOKEN.as_bytes())), 2);
    fleet.read_timeout = Duration::from_secs(10);
    (Arc::new(fleet), dir)
}

async fn call(fleet: &Arc<Fleet>, method: &str, path: &str, body: Value) -> (u16, Value) {
    let (server, client) = UnixStream::pair().unwrap();
    crate::listen::serve(
        server,
        fleet.clone(),
        Listener::Api,
        crate::listen::Limits::default(),
    );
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
        .header("authorization", format!("Bearer {FLEET_TOKEN}"))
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
async fn fleet_batch_create_distributes_by_capacity_and_fans_out_lifecycle_and_leases() {
    let host_a = HostNode::new(2, true).await;
    let host_b = HostNode::new(6, true).await;
    let (fleet, _dir) = make_fleet(&[&host_a, &host_b]).await;

    // Create 6 started sandboxes across host_a (2 slots) and host_b (6 slots).
    let items: Vec<Value> = (0..6)
        .map(|i| json!({"labels": {"shard": format!("{i}")}}))
        .collect();
    let (status, created) = call(
        &fleet,
        "POST",
        "/v1/sandboxes/batch",
        json!({
            "action": "create",
            "count": 6,
            "image": "default",
            "labels": {"run_id": "fleet-run"},
            "leaseSeconds": 30,
            "start": true,
            "items": items
        }),
    )
    .await;
    assert_eq!(status, 200, "{created}");
    let sandboxes = created["sandboxes"].as_array().unwrap();
    assert_eq!(sandboxes.len(), 6);

    let on_a = sandboxes
        .iter()
        .filter(|s| {
            s["id"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{}.", host_a.id))
        })
        .count();
    let on_b = sandboxes
        .iter()
        .filter(|s| {
            s["id"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{}.", host_b.id))
        })
        .count();
    assert!(
        on_b > on_a,
        "expected host_b (6 slots) to get more than host_a (2 slots): a={on_a}, b={on_b}"
    );
    assert_eq!(on_a + on_b, 6);

    let ids: Vec<String> = sandboxes
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_string())
        .collect();

    // Renew leases across both hosts.
    let (status, renewed) = call(
        &fleet,
        "POST",
        "/v1/sandboxes/renew-leases",
        json!({"ids": ids, "leaseSeconds": 90}),
    )
    .await;
    assert_eq!(status, 200, "{renewed}");
    assert_eq!(renewed["renewed"].as_array().unwrap().len(), 6);
    assert_eq!(renewed["failed"].as_array().unwrap().len(), 0);

    // Batch stop across both hosts.
    let (status, stopped) = call(
        &fleet,
        "POST",
        "/v1/sandboxes/batch",
        json!({"action": "stop", "ids": ids}),
    )
    .await;
    assert_eq!(status, 200, "{stopped}");
    assert_eq!(stopped["succeeded"].as_array().unwrap().len(), 6);

    // DELETE /v1/sandboxes without label filter is rejected with 400.
    let (status, _) = call(&fleet, "DELETE", "/v1/sandboxes", Value::Null).await;
    assert_eq!(status, 400);

    // Bulk label delete fans out across both hosts.
    let (status, deleted) = call(
        &fleet,
        "DELETE",
        "/v1/sandboxes?label=run_id:fleet-run",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted["deleted"].as_array().unwrap().len(), 6);
    assert_eq!(deleted["failed"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn fleet_warm_pools_distribute_claim_and_teardown_across_hosts() {
    let host_a = HostNode::new(4, true).await;
    let host_b = HostNode::new(4, true).await;
    let (fleet, _dir) = make_fleet(&[&host_a, &host_b]).await;

    let (status, created) = call(
        &fleet,
        "POST",
        "/v1/pools",
        json!({
            "name": "fleet-eval",
            "image": "default",
            "labels": {"pool": "fleet-eval"},
            "maxLifetimeSeconds": 120,
            "leaseSeconds": 30,
            "minWarm": 2,
            "warmState": "running"
        }),
    )
    .await;
    assert_eq!(status, 200, "{created}");
    assert_eq!(created["minWarm"], 2);
    assert_eq!(created["hosts"].as_array().unwrap().len(), 2);

    // Wait until aggregated ready == 2 across both hosts.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (status, pool) = call(&fleet, "GET", "/v1/pools/fleet-eval", Value::Null).await;
        assert_eq!(status, 200, "{pool}");
        if pool["ready"].as_u64().unwrap_or(0) >= 2 {
            break;
        }
        assert!(Instant::now() < deadline, "fleet pool never warmed: {pool}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Claim pops a warm sandbox and returns a host-tagged id!
    let (status, claimed) = call(
        &fleet,
        "POST",
        "/v1/pools/fleet-eval/claim",
        json!({"labels": {"episode": "f-1"}}),
    )
    .await;
    assert_eq!(status, 200, "{claimed}");
    assert_eq!(claimed["warm"], true);
    let claimed_id = claimed["id"].as_str().unwrap();
    assert!(
        claimed_id.starts_with(&format!("{}.", host_a.id))
            || claimed_id.starts_with(&format!("{}.", host_b.id)),
        "expected host-prefixed id, got {claimed_id}"
    );
    assert_eq!(claimed["labels"]["episode"], "f-1");

    // List pools aggregates across hosts into one entry.
    let (status, listed) = call(&fleet, "GET", "/v1/pools", Value::Null).await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(listed["pools"].as_array().unwrap().len(), 1);

    // Delete pool tears down warm sandboxes on both hosts.
    let (status, deleted) = call(&fleet, "DELETE", "/v1/pools/fleet-eval", Value::Null).await;
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted["deleted"], true);

    // Ensure pools shut down cleanly before dropping hosts.
    host_a.service.pools().shutdown();
    host_b.service.pools().shutdown();
}

#[tokio::test]
async fn fleet_pool_update_clears_draining_host_and_never_claims_stale_revision() {
    let host_a = HostNode::new(4, true).await;
    let host_b = HostNode::new(4, true).await;
    let (fleet, _dir) = make_fleet(&[&host_a, &host_b]).await;

    // Create pool across both hosts with 512 MiB and minWarm 2.
    let (status, created) = call(
        &fleet,
        "POST",
        "/v1/pools",
        json!({
            "name": "rev-pool",
            "image": "default",
            "memoryMib": 512,
            "minWarm": 2,
            "warmState": "running"
        }),
    )
    .await;
    assert_eq!(status, 200, "{created}");

    // Drain host_a, re-poll so fleet sees host_a draining, and update pool to 1024 MiB.
    host_a
        .service
        .set_drain(crate::service::Drain::On { strict: false });
    fleet.registry.poll_all().await;

    let (status, updated) = call(
        &fleet,
        "POST",
        "/v1/pools",
        json!({
            "name": "rev-pool",
            "image": "default",
            "memoryMib": 1024,
            "minWarm": 2,
            "warmState": "running"
        }),
    )
    .await;
    assert_eq!(status, 200, "{updated}");
    assert_eq!(updated["minWarm"], 2);
    assert_eq!(updated["memoryMib"], 1024);
    assert_eq!(updated["hosts"].as_array().unwrap().len(), 1);
    assert_eq!(updated["hosts"][0]["hostId"], host_b.id);

    // host_a must no longer hold the stale pool.
    assert!(host_a.service.pools().get("rev-pool").is_err());

    // Wait for host_b to warm 1024 MiB sandboxes and verify claim returns 1024 MiB from host_b.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        fleet.registry.poll_all().await;
        let (status, pool) = call(&fleet, "GET", "/v1/pools/rev-pool", Value::Null).await;
        assert_eq!(status, 200, "{pool}");
        assert_eq!(pool["minWarm"], 2);
        if pool["ready"].as_u64().unwrap_or(0) >= 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "updated pool never warmed: {pool}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let (status, claimed) = call(&fleet, "POST", "/v1/pools/rev-pool/claim", json!({})).await;
    assert_eq!(status, 200, "{claimed}");
    assert_eq!(claimed["memoryMib"], 1024);
    assert!(
        claimed["id"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{}.", host_b.id))
    );

    let (status, _) = call(&fleet, "DELETE", "/v1/pools/rev-pool", Value::Null).await;
    assert_eq!(status, 200);
    host_a.service.pools().shutdown();
    host_b.service.pools().shutdown();
}
