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
use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};
use tokio::net::{UnixListener, UnixStream};

const HOST_TOKEN: &[u8] = b"host-token-of-the-test-daemons";
const FLEET_TOKEN: &str = "fleet-token";

struct TestHost {
    daemon: Daemon,
    runtime: kumoba::Runtime,
    service: Arc<Service>,
    id: String,
    socket: PathBuf,
    serving: ApiServer,
    _dir: tempfile::TempDir,
}

impl TestHost {
    async fn new(max_running: usize, labels: &[(&str, &str)]) -> Self {
        Self::within(max_running, labels, None).await
    }

    async fn within(
        max_running: usize,
        labels: &[(&str, &str)],
        memory_budget_mib: Option<u64>,
    ) -> Self {
        Self::tuned(labels, |config| {
            config.max_running = max_running;
            config.memory_budget_mib = memory_budget_mib;
        })
        .await
    }

    async fn tuned(labels: &[(&str, &str)], tune: impl FnOnce(&mut kumoba::RuntimeConfig)) -> Self {
        let daemon = Daemon::new();
        let runtime = daemon.runtime_tuned(Duration::from_millis(300), tune).await;
        let labels = labels
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        let service = daemon
            .service_with(runtime.clone(), labels, crate::service::Drain::Off)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("api.sock");
        let serving = serve_api(&socket, &service);
        Self {
            id: service.info().host_id,
            daemon,
            runtime,
            service,
            socket,
            serving,
            _dir: dir,
        }
    }

    async fn pruning_on_disk_pressure() -> (Self, Arc<std::sync::atomic::AtomicU64>) {
        let daemon = Daemon::new();
        let (runtime, budget) = daemon.runtime_with_disk_budget().await;
        let service = daemon
            .service_pruning_on_disk_pressure(runtime.clone(), 0)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("api.sock");
        let serving = serve_api(&socket, &service);
        let host = Self {
            id: service.info().host_id,
            daemon,
            runtime,
            service,
            socket,
            serving,
            _dir: dir,
        };
        (host, budget)
    }

    async fn with_proxy_policy(policy_json: &[u8]) -> Self {
        let daemon = Daemon::new();
        let policy =
            kumoba::ProxyPolicyHandle::new(kumoba::ProxyPolicy::from_json(policy_json).unwrap());
        let policy_for_runtime = policy.clone();
        let runtime = daemon
            .runtime_tuned(Duration::from_millis(300), |config| {
                let mut egress = (*config.egress).clone();
                egress.proxy_policy = policy_for_runtime;
                config.egress = Arc::new(egress);
            })
            .await;
        let service = daemon
            .open_service_configured(runtime.clone(), kumoba::SecretStore::new(), |cfg| {
                cfg.proxy_policy = policy;
            })
            .await;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("api.sock");
        let serving = serve_api(&socket, &service);
        Self {
            id: service.info().host_id,
            daemon,
            runtime,
            service,
            socket,
            serving,
            _dir: dir,
        }
    }

    async fn with_guest(max_running: usize) -> Self {
        let daemon = Daemon::with_guest();
        let runtime = daemon
            .runtime_with(Duration::from_secs(10), max_running)
            .await;
        let service = daemon.service(runtime.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("api.sock");
        let serving = serve_api(&socket, &service);
        Self {
            id: service.info().host_id,
            daemon,
            runtime,
            service,
            socket,
            serving,
            _dir: dir,
        }
    }

    async fn with_secrets() -> Self {
        let daemon = Daemon::new();
        let store = kumoba::SecretStore::new();
        let runtime = daemon
            .runtime_tuned(Duration::from_millis(300), |config| {
                config.secret_store = Some(store.clone());
            })
            .await;
        let service = daemon.service_sharing(runtime.clone(), store).await;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("api.sock");
        let serving = serve_api(&socket, &service);
        Self {
            id: service.info().host_id,
            daemon,
            runtime,
            service,
            socket,
            serving,
            _dir: dir,
        }
    }

    fn new_host(&self, preview_url: Option<String>) -> NewHost {
        NewHost {
            host_id: self.id.clone(),
            url: format!("unix://{}", self.socket.display()),
            preview_url,
            labels: BTreeMap::new(),
            credentials: Credentials {
                token: String::from_utf8(HOST_TOKEN.to_vec()).unwrap(),
                ..Credentials::default()
            },
        }
    }

    fn stop(&self) {
        self.serving.abort();
        let _ = std::fs::remove_file(&self.socket);
    }

    fn resume(&mut self) {
        self.serving = serve_api(&self.socket, &self.service);
    }

    fn sandboxes(&self) -> usize {
        std::fs::read_dir(self.daemon.state_dir().join("sandboxes"))
            .unwrap()
            .filter(|entry| {
                !entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with('.')
            })
            .count()
    }
}

struct ApiServer {
    accept: tokio::task::JoinHandle<()>,
    connections: Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>,
}

impl ApiServer {
    fn abort(&self) {
        self.accept.abort();
        for handle in self.connections.lock().unwrap().drain(..) {
            handle.abort();
        }
    }
}

fn serve_api(socket: &std::path::Path, service: &Arc<Service>) -> ApiServer {
    serve_api_on(socket, service, Listener::Api)
}

fn serve_api_on(
    socket: &std::path::Path,
    service: &Arc<Service>,
    listener_kind: Listener,
) -> ApiServer {
    let listener = UnixListener::bind(socket).unwrap();
    let api = Arc::new(crate::http::Api {
        service: service.clone(),
        tokens: Arc::new(Tokens::fixed(HOST_TOKEN)),
    });
    let connections = Arc::new(std::sync::Mutex::new(Vec::<tokio::task::AbortHandle>::new()));
    let active = connections.clone();
    let accept = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let api = api.clone();
            let handle = tokio::spawn(async move {
                let handler = hyper::service::service_fn(move |request| {
                    let api = api.clone();
                    async move {
                        Ok::<_, std::convert::Infallible>(
                            crate::listen::Handler::handle(api, request, listener_kind).await,
                        )
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .timer(hyper_util::rt::TokioTimer::new())
                    .header_read_timeout(crate::listen::Limits::default().header_timeout)
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), handler)
                    .with_upgrades()
                    .await;
            });
            let mut list = active.lock().unwrap();
            list.retain(|each| !each.is_finished());
            list.push(handle.abort_handle());
        }
    });
    ApiServer {
        accept,
        connections,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{byte:02x}"));
            out
        })
}

struct TestFleet {
    fleet: Arc<Fleet>,
    sender: hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    dir: tempfile::TempDir,
}

impl TestFleet {
    async fn new(hosts: &[NewHost]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("hosts.json"), &dir.path().join("key")).unwrap();
        for host in hosts {
            store
                .add(NewHost {
                    host_id: host.host_id.clone(),
                    url: host.url.clone(),
                    preview_url: host.preview_url.clone(),
                    labels: host.labels.clone(),
                    credentials: host.credentials.clone(),
                })
                .unwrap();
        }
        let registry = Registry::open(store).unwrap();
        registry.poll_all().await;
        let mut fleet = Fleet::new(registry, Arc::new(Tokens::fixed(FLEET_TOKEN.as_bytes())), 2);
        fleet.read_timeout = Duration::from_millis(500);
        let fleet = Arc::new(fleet);
        *fleet.public_url.write().unwrap() = Some("https://fleet.example:7799".into());
        let sender = connect(fleet.clone(), Listener::Api).await;
        Self { fleet, sender, dir }
    }

    async fn poll(&self) {
        self.fleet.registry.poll_all().await;
    }

    async fn call(
        &mut self,
        method: &str,
        path: &str,
        body: Value,
    ) -> (u16, Option<String>, Value) {
        let body = if body.is_null() {
            Bytes::new()
        } else {
            Bytes::from(body.to_string())
        };
        let request = || {
            Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", format!("Bearer {FLEET_TOKEN}"))
                .header("content-type", "application/json")
                .body(Full::new(body.clone()))
                .unwrap()
        };
        read(self.send(request).await).await
    }

    async fn send(
        &mut self,
        request: impl Fn() -> Request<Full<Bytes>>,
    ) -> hyper::Response<hyper::body::Incoming> {
        if self.sender.ready().await.is_err() {
            self.sender = connect(self.fleet.clone(), Listener::Api).await;
        }
        match self.sender.send_request(request()).await {
            Ok(response) => response,
            Err(error) if error.is_canceled() => {
                self.sender = connect(self.fleet.clone(), Listener::Api).await;
                self.sender.send_request(request()).await.unwrap()
            }
            Err(error) => panic!("{error}"),
        }
    }
}

async fn connect(
    fleet: Arc<Fleet>,
    listener: Listener,
) -> hyper::client::conn::http1::SendRequest<Full<Bytes>> {
    let (server, client) = UnixStream::pair().unwrap();
    crate::listen::serve(server, fleet, listener, crate::listen::Limits::default());
    crate::dial::handshake(client).await.unwrap()
}

async fn reply(
    sender: &mut hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    request: Request<Full<Bytes>>,
) -> (u16, Option<String>, Value) {
    read(sender.send_request(request).await.unwrap()).await
}

async fn read(response: hyper::Response<hyper::body::Incoming>) -> (u16, Option<String>, Value) {
    let status = response.status().as_u16();
    let retry = response
        .headers()
        .get(hyper::header::RETRY_AFTER)
        .map(|value| value.to_str().unwrap().to_string());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, retry, value)
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn hold(host: &TestHost, slots: usize) -> Vec<kumoba::Reservation> {
    (0..slots)
        .map(|_| {
            futures_block(host.runtime.reserve(
                &kumoba::SandboxConfig::new(host.daemon.image()),
                Duration::ZERO,
            ))
            .unwrap()
        })
        .collect()
}

fn futures_block<F: Future>(future: F) -> F::Output {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(future))
}

const STOPPED: &str = r#"{"image":"default"}"#;

#[tokio::test(flavor = "multi_thread")]
async fn ids_carry_their_host_and_every_call_on_one_goes_there() {
    let small = TestHost::new(1, &[]).await;
    let large = TestHost::new(3, &[]).await;
    let mut fleet = TestFleet::new(&[small.new_host(None), large.new_host(None)]).await;
    let (status, _, created) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            serde_json::from_str(STOPPED).unwrap(),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let (host_id, sandbox_id) = id.split_once('.').unwrap();
    assert_eq!(
        host_id, large.id,
        "a create without start goes to the most free slots"
    );
    assert!(large.service.entry(sandbox_id).await.is_ok());
    let (status, _, got) = fleet
        .call("GET", &format!("/v1/sandboxes/{id}"), Value::Null)
        .await;
    assert_eq!((status, got["id"].as_str()), (200, Some(id.as_str())));
    let (status, _, updated) = fleet
        .call(
            "PATCH",
            &format!("/v1/sandboxes/{id}"),
            json!({"labels": {"team": "qa"}}),
        )
        .await;
    assert_eq!((status, &updated["labels"]), (200, &json!({"team": "qa"})));
    assert_eq!(updated["id"], id);
    for missing in [
        format!("/v1/sandboxes/{sandbox_id}"),
        format!("/v1/sandboxes/nohost.{sandbox_id}"),
        format!("/v1/sandboxes/{}.{sandbox_id}", small.id),
    ] {
        let (status, _, body) = fleet.call("GET", &missing, Value::Null).await;
        assert_eq!(
            (status, body["error"].as_str(), body["reason"].as_str()),
            (404, Some("not_found"), Some("sandbox_not_found")),
            "{missing}"
        );
        assert!(
            body["message"].as_str().unwrap().contains(sandbox_id),
            "{body}"
        );
    }
    let (status, _, body) = fleet
        .call(
            "POST",
            &format!("/v1/sandboxes/{id}/exec"),
            json!({"argv": ["true"]}),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str(), body["reason"].as_str()),
        (409, Some("conflict"), Some("not_started")),
        "the host's reason is relayed: {body}"
    );
    let (status, _, _) = fleet
        .call("DELETE", &format!("/v1/sandboxes/{id}"), Value::Null)
        .await;
    assert_eq!(status, 200);
    assert_eq!(large.sandboxes(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_fleet_takes_its_own_token_and_not_a_hosts() {
    let host = TestHost::new(1, &[]).await;
    let fleet = TestFleet::new(&[host.new_host(None)]).await;
    for token in [None, Some(String::from_utf8(HOST_TOKEN.to_vec()).unwrap())] {
        let mut sender = connect(fleet.fleet.clone(), Listener::Api).await;
        let mut request = Request::get("/v1/sandboxes");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let (status, _, _) =
            reply(&mut sender, request.body(Full::new(Bytes::new())).unwrap()).await;
        assert_eq!(status, 401);
    }
}

#[tokio::test]
async fn mixed_fleet_places_auto_hibernation_only_on_x86_linux() {
    let mut hosts = Vec::new();
    let mut dirs = Vec::new();
    for (id, os, arch, slots) in [
        ("arm", "linux", "aarch64", 8),
        ("mac", "macos", "x86_64", 6),
        ("linux", "linux", "x86_64", 1),
    ] {
        let (socket, dir) = scripted_host(
            json!({
                "hostId": id, "version": super::health::VERSION,
                "images": [{"name": "default", "kind": "linux"}],
                "labels": {"zone": id}, "platform": {"os": os, "arch": arch}
            }),
            json!({"running": 0, "maxRunning": slots}),
            200,
            json!({"id": "sbx"}),
        );
        dirs.push(dir);
        hosts.push(NewHost {
            host_id: id.into(),
            url: format!("unix://{}", socket.display()),
            preview_url: None,
            labels: BTreeMap::new(),
            credentials: Credentials {
                token: "t".into(),
                ..Credentials::default()
            },
        });
    }
    let mut fleet = TestFleet::new(&hosts).await;
    for (minutes, id) in [(0, "arm.sbx"), (2, "linux.sbx")] {
        let (status, _, created) = fleet
            .call(
                "POST",
                "/v1/sandboxes",
                json!({"image":"default", "autoHibernateMinutes":minutes}),
            )
            .await;
        assert_eq!(status, 200, "{created}");
        assert_eq!(created["id"], id);
    }
    let (status, _, error) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({"image":"default", "autoHibernateMinutes":1,"placement":{"zone":"arm"}}),
        )
        .await;
    assert_eq!(status, 409, "{error}");
    assert_eq!(error["reason"], "no_matching_host");
}

#[tokio::test]
async fn fleet_forwards_auto_hibernation_settings_and_the_idle_guard() {
    let host = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[host.new_host(None)]).await;
    let supported = cfg!(all(target_os = "linux", target_arch = "x86_64"));
    let (status, _, created) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({"image":"default", "autoHibernateMinutes": 2}),
        )
        .await;
    let created = if supported {
        assert_eq!(status, 200, "{created}");
        assert_eq!(created["autoHibernateMinutes"], 2);
        created
    } else {
        assert_eq!(status, 409, "{created}");
        assert_eq!(created["reason"], "no_matching_host");
        assert!(
            created["message"]
                .as_str()
                .unwrap()
                .contains("x86_64 Linux")
        );
        assert_eq!(host.sandboxes(), 0);
        fleet
            .call("POST", "/v1/sandboxes", json!({"image":"default"}))
            .await
            .2
    };
    let id = created["id"].as_str().unwrap();
    let path = format!("/v1/sandboxes/{id}");
    let (status, _, updated) = fleet
        .call("PATCH", &path, json!({"autoHibernateMinutes": 3}))
        .await;
    if supported {
        assert_eq!(status, 200, "{updated}");
        assert_eq!(updated["autoHibernateMinutes"], 3);
        assert_eq!(updated["id"], id);
    } else {
        assert_eq!(status, 400, "{updated}");
    }
    let (status, _, disabled) = fleet
        .call("PATCH", &path, json!({"autoHibernateMinutes": 0}))
        .await;
    assert_eq!(status, 200, "{disabled}");
    assert_eq!(disabled["autoHibernateMinutes"], 0);
    let (status, _, invalid) = fleet
        .call(
            "POST",
            &format!("{path}/hibernate?ifIdleForMs=-1"),
            Value::Null,
        )
        .await;
    assert_eq!(status, 400, "{invalid}");
    assert!(
        invalid["message"]
            .as_str()
            .unwrap()
            .contains("whole number")
    );
    let (status, _, stopped) = fleet
        .call(
            "POST",
            &format!("{path}/hibernate?ifIdleForMs=0"),
            Value::Null,
        )
        .await;
    assert_eq!(status, 409, "{stopped}");
    assert_eq!(stopped["reason"], "not_started");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_at_its_limit_sends_a_create_with_start_to_the_next() {
    let first = TestHost::new(2, &[]).await;
    let second = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[first.new_host(None), second.new_host(None)]).await;
    let _full = hold(&first, 2);
    let gate = second.service.copy_gate.write().await;
    let fleet_call = {
        let mut sender = connect(fleet.fleet.clone(), Listener::Api).await;
        tokio::spawn(async move {
            let request = Request::post("/v1/sandboxes")
                .header("authorization", format!("Bearer {FLEET_TOKEN}"))
                .body(Full::new(Bytes::from(
                    r#"{"image":"default","start":true,"network":{"mode":"blocked"}}"#,
                )))
                .unwrap();
            let begun = std::time::Instant::now();
            let answer = reply(&mut sender, request).await;
            (answer, begun.elapsed())
        })
    };
    until("the create never reached the second host", || {
        second.runtime.capacity().running == 1
    })
    .await;
    assert_eq!(first.sandboxes(), 0, "the full host copied a disk");
    drop(gate);
    let ((status, _, body), _) = fleet_call.await.unwrap();
    assert_eq!(
        status, 500,
        "the test worker never boots, so the boot fails: {body}"
    );
    let _second_full = hold(&second, 1);
    let begun = std::time::Instant::now();
    let (status, retry, body) = fleet
        .call(
            "POST",
            "/v1/run",
            json!({"argv": ["true"], "network": {"mode": "blocked"}}),
        )
        .await;
    assert!(begun.elapsed() < Duration::from_secs(1));
    assert_eq!(
        (status, body["error"].as_str()),
        (429, Some("capacity")),
        "{body}"
    );
    assert_eq!(retry.as_deref(), Some("5"));
    assert_eq!(first.sandboxes() + second.sandboxes(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sandbox_goes_to_a_host_whose_memory_budget_can_hold_it() {
    let small = TestHost::within(8, &[], Some(4096)).await;
    let large = TestHost::within(1, &[], Some(8192)).await;
    let mut fleet = TestFleet::new(&[small.new_host(None), large.new_host(None)]).await;
    for body in [
        json!({"image": "default", "memoryMib": 6144}),
        json!({"image": "default", "memoryMib": 6144, "start": true, "network": {"mode": "blocked"}}),
    ] {
        let (status, _, created) = fleet.call("POST", "/v1/sandboxes", body).await;
        assert!(
            status == 200 || created["error"] == "internal",
            "{status}: {created}"
        );
        assert_eq!(small.sandboxes(), 0, "{created}");
    }
    let mut fleet = TestFleet::new(&[small.new_host(None)]).await;
    let begun = std::time::Instant::now();
    let (status, retry, body) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({"image": "default", "memoryMib": 6144, "start": true, "waitMs": 60000}),
        )
        .await;
    assert!(begun.elapsed() < Duration::from_secs(1));
    assert_eq!(
        (status, body["error"].as_str(), retry),
        (422, Some("exceeds_host_memory"), None),
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_refuses_the_memory_passes_the_create_to_the_next_one() {
    let (socket, _dir) = scripted_host(
        json!({
            "hostId": "tiny", "version": super::health::VERSION, "labels": {}, "draining": false,
            "images": [{"name": "default", "kind": "linux"}]
        }),
        json!({"running": 0, "maxRunning": 10}),
        422,
        json!({"error": "exceeds_host_memory", "message": "too big"}),
    );
    let tiny = || NewHost {
        host_id: "tiny".into(),
        url: format!("unix://{}", socket.display()),
        preview_url: None,
        labels: BTreeMap::new(),
        credentials: Credentials {
            token: "t".into(),
            ..Credentials::default()
        },
    };
    let roomy = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[tiny(), roomy.new_host(None)]).await;
    let (status, _, created) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            serde_json::from_str(STOPPED).unwrap(),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    assert!(created["id"].as_str().unwrap().starts_with(&roomy.id));
    let mut fleet = TestFleet::new(&[tiny()]).await;
    let (status, _, body) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            serde_json::from_str(STOPPED).unwrap(),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (422, Some("exceeds_host_memory")),
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn hosts_rank_by_the_smaller_of_free_slots_and_free_memory() {
    let crowded = TestHost::within(8, &[], Some(8192)).await;
    let spare = TestHost::within(2, &[], Some(8192)).await;
    let _held = futures_block(crowded.runtime.reserve(
        &{
            let mut config = kumoba::SandboxConfig::new(crowded.daemon.image());
            config.memory_mib = 6144;
            config
        },
        Duration::ZERO,
    ))
    .unwrap();
    let fleet = TestFleet::new(&[crowded.new_host(None), spare.new_host(None)]).await;
    let order: Vec<String> = super::place::candidates(
        &fleet.fleet.registry.hosts(),
        2,
        "default",
        &BTreeMap::new(),
        4096,
        false,
    )
    .unwrap()
    .iter()
    .map(|host| host.record.host_id.clone())
    .collect();
    assert_eq!(order, [spare.id.clone(), crowded.id.clone()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_short_of_disk_passes_the_create_to_the_next_one() {
    let short = TestHost::tuned(&[], |config| {
        config.max_running = 8;
        config.min_free_disk_bytes = u64::MAX >> 1;
    })
    .await;
    let roomy = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[short.new_host(None), roomy.new_host(None)]).await;
    let (status, _, created) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            serde_json::from_str(STOPPED).unwrap(),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    assert!(created["id"].as_str().unwrap().starts_with(&roomy.id));
    assert_eq!(short.sandboxes(), 0);
    let mut fleet = TestFleet::new(&[short.new_host(None)]).await;
    let begun = std::time::Instant::now();
    let (status, _, body) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({"image": "default", "start": true, "waitMs": 60000, "network": {"mode": "blocked"}}),
        )
        .await;
    assert!(begun.elapsed() < Duration::from_secs(5));
    assert_eq!(
        (status, body["error"].as_str()),
        (507, Some("disk_full")),
        "{body}"
    );
    let gone = TestHost::new(8, &[]).await;
    let mut fleet = TestFleet::new(&[short.new_host(None), gone.new_host(None)]).await;
    gone.stop();
    let (status, _, body) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            serde_json::from_str(STOPPED).unwrap(),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (503, Some("host_unavailable")),
        "a host that may have room did not answer: {body}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_with_start_waits_for_a_slot_on_any_host() {
    let first = TestHost::new(1, &[]).await;
    let second = TestHost::new(1, &[]).await;
    let fleet = TestFleet::new(&[first.new_host(None), second.new_host(None)]).await;
    let _first_full = hold(&first, 1);
    let second_full = hold(&second, 1);
    let gate = second.service.copy_gate.write().await;
    let mut sender = connect(fleet.fleet.clone(), Listener::Api).await;
    let waiting = tokio::spawn(async move {
        let request = Request::post("/v1/sandboxes")
            .header("authorization", format!("Bearer {FLEET_TOKEN}"))
            .body(Full::new(Bytes::from(
                r#"{"image":"default","start":true,"waitMs":10000,"network":{"mode":"blocked"}}"#,
            )))
            .unwrap();
        reply(&mut sender, request).await
    });
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!waiting.is_finished());
    drop(second_full);
    until("the waiting create never took the freed slot", || {
        second.runtime.capacity().running == 1
    })
    .await;
    drop(gate);
    let (status, _, body) = waiting.await.unwrap();
    assert_eq!(status, 500, "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn placement_follows_labels_images_and_drains() {
    let zone_a = TestHost::new(1, &[("zone", "a")]).await;
    let zone_b = TestHost::new(4, &[("zone", "b")]).await;
    let mut fleet = TestFleet::new(&[zone_a.new_host(None), zone_b.new_host(None)]).await;
    let (status, _, created) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({"image": "default", "placement": {"zone": "a"}}),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    assert!(created["id"].as_str().unwrap().starts_with(&zone_a.id));
    let (status, _, body) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({"image": "default", "placement": {"zone": "c"}}),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str(), body["reason"].as_str()),
        (409, Some("conflict"), Some("no_matching_host")),
        "{body}"
    );
    let (status, _, body) = fleet
        .call("POST", "/v1/sandboxes", json!({"image": "missing"}))
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("invalid_request")),
        "{body}"
    );
    zone_b
        .service
        .set_drain(crate::service::Drain::On { strict: false });
    fleet.poll().await;
    let (status, _, created) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            serde_json::from_str(STOPPED).unwrap(),
        )
        .await;
    assert_eq!(status, 200);
    assert!(
        created["id"].as_str().unwrap().starts_with(&zone_a.id),
        "a draining host took a new sandbox"
    );
    zone_a
        .service
        .set_drain(crate::service::Drain::On { strict: false });
    fleet.poll().await;
    let (status, _, body) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            serde_json::from_str(STOPPED).unwrap(),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (409, Some("draining")),
        "{body}"
    );
    let (_, _, hosts) = fleet.call("GET", "/v1/fleet/hosts", Value::Null).await;
    let host_states: Vec<&str> = hosts["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|host| host["state"].as_str().unwrap())
        .collect();
    assert_eq!(host_states, ["draining", "draining"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_stops_answering_is_host_unavailable_while_the_other_works() {
    let lost = TestHost::new(4, &[]).await;
    let kept = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[lost.new_host(None), kept.new_host(None)]).await;
    let (_, _, created) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            serde_json::from_str(STOPPED).unwrap(),
        )
        .await;
    let id = created["id"].as_str().unwrap().to_string();
    assert!(id.starts_with(&lost.id));
    lost.stop();
    let (status, _, body) = fleet
        .call("GET", &format!("/v1/sandboxes/{id}"), Value::Null)
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (503, Some("host_unavailable")),
        "{body}"
    );
    fleet.poll().await;
    fleet.poll().await;
    let (_, _, hosts) = fleet.call("GET", "/v1/fleet/hosts", Value::Null).await;
    let lost_entry = hosts["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|host| host["hostId"] == lost.id.as_str())
        .unwrap()
        .clone();
    assert_eq!(lost_entry["state"], "unhealthy");
    assert!(lost_entry["lastError"].is_string());
    let (status, _, body) = fleet
        .call("GET", &format!("/v1/sandboxes/{id}"), Value::Null)
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (503, Some("host_unavailable"))
    );
    let (status, _, created) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            serde_json::from_str(STOPPED).unwrap(),
        )
        .await;
    assert_eq!(status, 200);
    assert!(created["id"].as_str().unwrap().starts_with(&kept.id));
    let (status, _, sandboxes) = fleet.call("GET", "/v1/sandboxes", Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(sandboxes["truncated"], true);
    assert_eq!(sandboxes["unavailableHosts"], json!([lost.id]));
    assert_eq!(sandboxes["sandboxes"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn capacity_sums_memory_budgets_only_when_every_host_has_one() {
    let small = TestHost::within(4, &[], Some(4096)).await;
    let large = TestHost::within(4, &[], Some(8192)).await;
    let unbounded = TestHost::new(4, &[]).await;
    let _held = (hold(&small, 1), hold(&unbounded, 1));
    let mut fleet = TestFleet::new(&[small.new_host(None), large.new_host(None)]).await;
    let (_, _, capacity) = fleet.call("GET", "/v1/capacity", Value::Null).await;
    assert_eq!(
        (
            capacity["memoryMibInUse"].clone(),
            capacity["memoryMibBudget"].clone()
        ),
        (512.into(), 12288.into())
    );
    let mut fleet = TestFleet::new(&[small.new_host(None), unbounded.new_host(None)]).await;
    let (_, _, capacity) = fleet.call("GET", "/v1/capacity", Value::Null).await;
    assert_eq!(capacity["memoryMibInUse"], 1024);
    assert!(capacity.get("memoryMibBudget").is_none(), "{capacity}");
    let listed = capacity["hosts"].as_array().unwrap();
    assert!(listed.iter().any(|host| host["memoryMibBudget"] == 4096));
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_merge_across_hosts() {
    let first = TestHost::new(2, &[]).await;
    let second = TestHost::new(3, &[]).await;
    let mut fleet = TestFleet::new(&[first.new_host(None), second.new_host(None)]).await;
    let mut ids = Vec::new();
    for host in [&first, &second, &first] {
        let summary = host
            .service
            .create(serde_json::from_str(STOPPED).unwrap(), false)
            .await
            .unwrap();
        ids.push(format!("{}.{}", host.id, summary.meta.id));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (status, _, list) = fleet.call("GET", "/v1/sandboxes", Value::Null).await;
    assert_eq!(status, 200);
    let listed: Vec<&str> = list["sandboxes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|sandbox| sandbox["id"].as_str().unwrap())
        .collect();
    let newest_first: Vec<&str> = ids.iter().rev().map(String::as_str).collect();
    assert_eq!(listed, newest_first);
    assert_eq!(list["truncated"], false);
    let (_, _, page) = fleet
        .call("GET", "/v1/sandboxes?limit=2", Value::Null)
        .await;
    assert_eq!(page["sandboxes"].as_array().unwrap().len(), 2);
    assert_eq!(page["truncated"], true);
    let _held = hold(&second, 1);
    let (_, _, capacity) = fleet.call("GET", "/v1/capacity", Value::Null).await;
    assert_eq!(
        (capacity["running"].clone(), capacity["maxRunning"].clone()),
        (1.into(), 5.into())
    );
    assert_eq!(capacity["memoryMibInUse"], 512);
    assert!(capacity.get("memoryMibBudget").is_none(), "{capacity}");
    assert_eq!(capacity["draining"], false);
    assert_eq!(capacity["hosts"].as_array().unwrap().len(), 2);
    let (_, _, images) = fleet.call("GET", "/v1/images", Value::Null).await;
    assert_eq!(images, json!({"images": ["default"]}));
    let (status, _, log) = fleet.call("GET", "/v1/access-log", Value::Null).await;
    assert_eq!(status, 200, "{log}");
    assert_eq!(
        (log["truncated"].clone(), log["nextCursor"].clone()),
        (false.into(), Value::Null)
    );
    let (status, _, body) = fleet
        .call("GET", "/v1/access-log?cursor=nope", Value::Null)
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("invalid_request"))
    );
    let (status, _, body) = fleet.call("POST", "/v1/drain", Value::Null).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("invalid_request"))
    );
    let (_, _, list) = fleet.call("GET", "/v1/sandboxes", Value::Null).await;
    assert_eq!(list["sandboxes"].as_array().unwrap().len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_whose_state_was_replaced_is_refused() {
    let host = TestHost::new(1, &[]).await;
    let mut impostor = host.new_host(None);
    impostor.host_id = "someone-else".into();
    let mut fleet = TestFleet::new(&[impostor]).await;
    let (_, _, hosts) = fleet.call("GET", "/v1/fleet/hosts", Value::Null).await;
    let entry = &hosts["hosts"][0];
    assert_eq!(entry["state"], "refused");
    assert!(
        entry["lastError"].as_str().unwrap().contains(&host.id),
        "{entry}"
    );
    let (status, _, body) = fleet
        .call("GET", "/v1/sandboxes/someone-else.x", Value::Null)
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (503, Some("host_unavailable"))
    );
    let (status, _, _) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            serde_json::from_str(STOPPED).unwrap(),
        )
        .await;
    assert_eq!(status, 503);
}

async fn fake_preview() -> (String, tokio::sync::mpsc::UnboundedReceiver<(String, bool)>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (seen, requests) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(
                    move |mut request: Request<hyper::body::Incoming>| {
                        let seen = seen.clone();
                        async move {
                            let _ = seen.send((
                                request.uri().to_string(),
                                request.headers().contains_key("authorization"),
                            ));
                            if request.headers().contains_key("upgrade") {
                                let upgrade = hyper::upgrade::on(&mut request);
                                tokio::spawn(async move {
                                    let upgraded = upgrade.await.unwrap();
                                    let mut io = hyper_util::rt::TokioIo::new(upgraded);
                                    let (mut read, mut write) = tokio::io::split(&mut io);
                                    let _ = tokio::io::copy(&mut read, &mut write).await;
                                });
                                return hyper::Response::builder()
                                    .status(101)
                                    .header("connection", "upgrade")
                                    .header("upgrade", "websocket")
                                    .body(Full::new(Bytes::new()));
                            }
                            if std::path::Path::new(request.uri().path())
                                .extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("html"))
                            {
                                return hyper::Response::builder()
                                    .status(200)
                                    .header("content-type", "text/html")
                                    .header("set-cookie", "guest=1")
                                    .body(Full::new(Bytes::from_static(
                                        b"<script>steal()</script>",
                                    )));
                            }
                            hyper::Response::builder()
                                .status(302)
                                .header("location", "/v1/preview/tok/next?x=1")
                                .body(Full::new(Bytes::from_static(b"moved")))
                        }
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .with_upgrades()
                    .await;
            });
        }
    });
    (format!("http://{address}"), requests)
}

async fn assert_websocket_echo(fleet: Arc<Fleet>, host_id: &str) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (server, mut client) = UnixStream::pair().unwrap();
    crate::listen::serve(
        server,
        fleet,
        Listener::Browser,
        crate::listen::Limits::default(),
    );
    client
        .write_all(
            format!(
                "GET /v1/preview/{host_id}/tok/stream HTTP/1.1\r\nhost: fleet\r\nconnection: upgrade\r\nupgrade: websocket\r\nsec-websocket-version: 13\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        client.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    assert!(
        head.starts_with(b"HTTP/1.1 101"),
        "{}",
        String::from_utf8_lossy(&head)
    );
    client.write_all(b"frame").await.unwrap();
    let mut echoed = [0u8; 5];
    tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut echoed))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&echoed, b"frame");
}

#[tokio::test(flavor = "multi_thread")]
async fn previews_go_to_their_host_with_websockets_and_redirects() {
    let host = TestHost::new(1, &[]).await;
    let (preview_url, mut requests) = fake_preview().await;
    let mut fleet = TestFleet::new(&[host.new_host(Some(preview_url))]).await;
    let mut browser = connect(fleet.fleet.clone(), Listener::Browser).await;
    let request = Request::get(format!("/v1/preview/{}/tok/page?q=2", host.id))
        .header("authorization", format!("Bearer {FLEET_TOKEN}"))
        .body(Full::new(Bytes::new()))
        .unwrap();
    let response = browser.send_request(request).await.unwrap();
    assert_eq!(response.status(), 302);
    assert_eq!(
        response.headers()["location"],
        format!("/v1/preview/{}/tok/next?x=1", host.id).as_str()
    );
    assert_eq!(
        requests.recv().await.unwrap(),
        ("/v1/preview/tok/page?q=2".to_string(), false),
        "the host saw another path, or the fleet token"
    );
    assert_websocket_echo(fleet.fleet.clone(), &host.id).await;
    let (status, _, body) = fleet
        .call("GET", "/v1/preview/nohost/tok/", Value::Null)
        .await;
    assert_eq!(status, 404, "{body}");

    let mut browser = connect(fleet.fleet.clone(), Listener::Browser).await;
    let page_path = format!("/v1/preview/{}/tok/app.html", host.id);
    let get = |path: &str| {
        Request::get(path)
            .header("authorization", format!("Bearer {FLEET_TOKEN}"))
            .body(Full::new(Bytes::new()))
            .unwrap()
    };
    let rendered = browser.send_request(get(&page_path)).await.unwrap();
    assert_eq!(rendered.headers()["content-type"], "text/html");
    assert!(rendered.headers().get("set-cookie").is_none());
    assert!(rendered.headers().get("content-disposition").is_none());
    let _ = rendered.into_body().collect().await;
    let neutral = fleet.send(|| get(&page_path)).await;
    assert_eq!(neutral.status(), 200);
    assert_eq!(
        neutral.headers()["content-type"],
        "application/octet-stream"
    );
    assert_eq!(neutral.headers()["content-security-policy"], "sandbox");
    assert_eq!(neutral.headers()["content-disposition"], "attachment");
    assert!(neutral.headers().get("set-cookie").is_none());
    assert_eq!(
        neutral.into_body().collect().await.unwrap().to_bytes(),
        Bytes::from_static(b"<script>steal()</script>")
    );
    let redirect = fleet
        .send(|| get(&format!("/v1/preview/{}/tok/page", host.id)))
        .await;
    assert_eq!(redirect.status(), 302);
    assert!(
        redirect.headers().get("location").is_none(),
        "the API listener drops redirect targets as kumobad does"
    );
    let _ = redirect.into_body().collect().await;

    let summary = host
        .service
        .create(serde_json::from_str(STOPPED).unwrap(), false)
        .await
        .unwrap();
    let id = format!("{}.{}", host.id, summary.meta.id);
    let (status, _, link) = fleet
        .call(
            "POST",
            &format!("/v1/sandboxes/{id}/preview"),
            json!({"port": 3000, "ttlSeconds": 60}),
        )
        .await;
    assert_eq!(status, 200, "{link}");
    let path = link["path"].as_str().unwrap();
    assert!(
        path.starts_with(&format!("/v1/preview/{}/", host.id)),
        "{path}"
    );
    assert_eq!(link["url"], format!("https://fleet.example:7799{path}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn hosts_file_changes_reach_a_running_fleet() {
    let first = TestHost::new(1, &[]).await;
    let second = TestHost::new(1, &[]).await;
    let fleet = TestFleet::new(&[first.new_host(None)]).await;
    let store = Store::open(
        fleet.dir.path().join("hosts.json"),
        &fleet.dir.path().join("key"),
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    store.add(second.new_host(None)).unwrap();
    fleet.poll().await;
    let ids: Vec<String> = fleet
        .fleet
        .registry
        .hosts()
        .iter()
        .map(|host| host.record.host_id.clone())
        .collect();
    assert_eq!(ids, [first.id.clone(), second.id.clone()]);
    store.remove(&first.id).unwrap();
    fleet.poll().await;
    assert_eq!(fleet.fleet.registry.hosts().len(), 1);
}

struct TlsHost {
    service: Arc<Service>,
    id: String,
    url: String,
    server: crate::tls::testing::Leaf,
    _serving: crate::listen::Serving,
    _daemon: Daemon,
    _dir: tempfile::TempDir,
}

impl TlsHost {
    async fn new(authority: &crate::tls::testing::Authority, mutual: bool) -> Self {
        use crate::tls::testing::write;
        let daemon = Daemon::new();
        let service = daemon.service(daemon.runtime().await).await;
        let dir = tempfile::tempdir().unwrap();
        let server = authority.server();
        let network = crate::listen::Network {
            socket: None,
            listen: Some("127.0.0.1:0".into()),
            listen_is_default: false,
            preview_listen: None,
            preview_url: None,
            preview_wildcard_domain: None,
            tls: Some(crate::tls::TlsFiles {
                prefix: "KUMOBAD",
                cert: write(dir.path(), "cert.pem", &server.pem),
                key: write(dir.path(), "key.pem", &server.key_pem),
                client_ca: mutual.then(|| write(dir.path(), "ca.pem", &authority.pem())),
                pairing: false,
            }),
        };
        let listening = crate::listen::prepare(network)
            .unwrap()
            .bind()
            .await
            .unwrap();
        let [api, _] = listening.addresses();
        let serving = listening.serve(
            Arc::new(crate::http::Api {
                service: service.clone(),
                tokens: Arc::new(Tokens::fixed(HOST_TOKEN)),
            }),
            crate::listen::Limits::default(),
        );
        Self {
            id: service.info().host_id,
            url: format!("https://127.0.0.1:{}", api.unwrap().port()),
            service,
            server,
            _serving: serving,
            _daemon: daemon,
            _dir: dir,
        }
    }

    fn fingerprint(&self) -> String {
        use rustls::pki_types::{CertificateDer, pem::PemObject};
        use sha2::Digest;
        let der = CertificateDer::from_pem_slice(self.server.pem.as_bytes()).unwrap();
        hex(&sha2::Sha256::digest(der.as_ref()))
    }

    fn new_host(&self, credentials: Credentials) -> NewHost {
        NewHost {
            host_id: self.id.clone(),
            url: self.url.clone(),
            preview_url: None,
            labels: BTreeMap::new(),
            credentials: Credentials {
                token: String::from_utf8(HOST_TOKEN.to_vec()).unwrap(),
                ..credentials
            },
        }
    }
}

async fn host_state(fleet: &mut TestFleet) -> (String, Value) {
    let (_, _, hosts) = fleet.call("GET", "/v1/fleet/hosts", Value::Null).await;
    let host = hosts["hosts"][0].clone();
    (
        host["state"].as_str().unwrap().to_string(),
        host["lastError"].clone(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn hosts_over_tls_are_pinned_by_fingerprint_or_verified_by_their_ca() {
    let authority = crate::tls::testing::Authority::new("kumoba host CA");
    let host = TlsHost::new(&authority, false).await;
    let pinned = Credentials {
        fingerprint: Some(host.fingerprint()),
        ..Credentials::default()
    };
    let mut fleet = TestFleet::new(&[host.new_host(pinned)]).await;
    assert_eq!(host_state(&mut fleet).await.0, "active");
    let summary = host
        .service
        .create(serde_json::from_str(STOPPED).unwrap(), false)
        .await
        .unwrap();
    let id = format!("{}.{}", host.id, summary.meta.id);
    let (status, _, got) = fleet
        .call("GET", &format!("/v1/sandboxes/{id}"), Value::Null)
        .await;
    assert_eq!((status, got["id"].as_str()), (200, Some(id.as_str())));

    let wrong = Credentials {
        fingerprint: Some("ab".repeat(32)),
        ..Credentials::default()
    };
    let mut fleet = TestFleet::new(&[host.new_host(wrong)]).await;
    let (state, error) = host_state(&mut fleet).await;
    assert_eq!(state, "unhealthy");
    assert!(error.as_str().unwrap().contains("fingerprint"), "{error}");
    let (status, _, body) = fleet
        .call("GET", &format!("/v1/sandboxes/{id}"), Value::Null)
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (503, Some("host_unavailable"))
    );

    let other = crate::tls::testing::Authority::new("someone else's CA");
    let stranger = Credentials {
        ca_pem: Some(other.pem()),
        ..Credentials::default()
    };
    let mut fleet = TestFleet::new(&[host.new_host(stranger)]).await;
    assert_eq!(host_state(&mut fleet).await.0, "unhealthy");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mutual_tls_host_takes_the_fleets_client_certificate() {
    let authority = crate::tls::testing::Authority::new("kumoba host CA");
    let host = TlsHost::new(&authority, true).await;
    let client = authority.client();
    let paired = Credentials {
        ca_pem: Some(authority.pem()),
        cert_pem: Some(client.pem.clone()),
        key_pem: Some(client.key_pem.clone()),
        ..Credentials::default()
    };
    let mut fleet = TestFleet::new(&[host.new_host(paired)]).await;
    assert_eq!(host_state(&mut fleet).await.0, "active");
    let unpaired = Credentials {
        ca_pem: Some(authority.pem()),
        ..Credentials::default()
    };
    let mut fleet = TestFleet::new(&[host.new_host(unpaired)]).await;
    assert_eq!(host_state(&mut fleet).await.0, "unhealthy");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_access_log_pages_through_every_host_with_one_cursor() {
    let mut first = TestHost::new(1, &[]).await;
    let second = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[first.new_host(None), second.new_host(None)]).await;
    let now = crate::service::now_ms() - 1_000;
    for host in [&first, &second] {
        for index in 0..2 {
            host.service
                .access_log
                .append(&crate::access_log::AccessEntry::dropped_marker(
                    format!("sandbox-{index}"),
                    BTreeMap::new(),
                    now,
                    1,
                ))
                .unwrap();
        }
    }
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..5 {
        let path = match &cursor {
            Some(cursor) => format!("/v1/access-log?limit=1&cursor={cursor}"),
            None => "/v1/access-log?limit=1".into(),
        };
        let (status, _, page) = fleet.call("GET", &path, Value::Null).await;
        assert_eq!(status, 200, "{page}");
        for entry in page["entries"].as_array().unwrap() {
            seen.push(entry["sandboxId"].as_str().unwrap().to_string());
        }
        cursor = page["nextCursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            assert_eq!(page["truncated"], false);
            break;
        }
    }
    assert!(cursor.is_none(), "paging did not end");
    seen.sort();
    let mut expected: Vec<String> = [&first, &second]
        .iter()
        .flat_map(|host| (0..2).map(|index| format!("{}.sandbox-{index}", host.id)))
        .collect();
    expected.sort();
    assert_eq!(seen, expected);

    first.stop();
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    let mut last = Value::Null;
    for _ in 0..5 {
        let path = match &cursor {
            Some(cursor) => format!("/v1/access-log?limit=1&cursor={cursor}"),
            None => "/v1/access-log?limit=1".into(),
        };
        let (status, _, page) = fleet.call("GET", &path, Value::Null).await;
        assert_eq!(status, 200);
        assert_eq!(page["unavailableHosts"], json!([first.id]));
        for entry in page["entries"].as_array().unwrap() {
            seen.push(entry["sandboxId"].as_str().unwrap().to_string());
        }
        cursor = page["nextCursor"].as_str().map(str::to_string);
        last = page;
        if last["truncated"] == false {
            break;
        }
    }
    assert_eq!(
        last["truncated"], false,
        "paging past the answering host never ended"
    );
    let resume = cursor.expect("the lost host's place was dropped from the cursor");
    first.resume();
    let mut cursor = Some(resume);
    for _ in 0..5 {
        let Some(at) = cursor else { break };
        let (_, _, page) = fleet
            .call(
                "GET",
                &format!("/v1/access-log?limit=1&cursor={at}"),
                Value::Null,
            )
            .await;
        for entry in page["entries"].as_array().unwrap() {
            seen.push(entry["sandboxId"].as_str().unwrap().to_string());
        }
        cursor = page["nextCursor"].as_str().map(str::to_string);
    }
    assert!(
        cursor.is_none(),
        "paging did not end once the host was back"
    );
    seen.sort();
    assert_eq!(
        seen, expected,
        "entries were lost or repeated around the outage"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shell_is_forwarded_as_an_upgrade() {
    let host = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[host.new_host(None)]).await;
    let summary = host
        .service
        .create(serde_json::from_str(STOPPED).unwrap(), false)
        .await
        .unwrap();
    let id = format!("{}.{}", host.id, summary.meta.id);
    let request = || {
        Request::post(format!("/v1/sandboxes/{id}/shell"))
            .header("authorization", format!("Bearer {FLEET_TOKEN}"))
            .header("connection", "upgrade")
            .header("upgrade", crate::terminal::PROTOCOL)
            .body(Full::new(Bytes::from_static(b"{}")))
            .unwrap()
    };
    let (status, _, body) = read(fleet.send(request).await).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (422, Some("guest_error")),
        "the host answers 426 when the upgrade does not reach it: {body}"
    );
}

fn old_host(info: Option<Value>) -> (PathBuf, tempfile::TempDir) {
    fake_host(info, 404)
}

fn fake_host(info: Option<Value>, create_status: u16) -> (PathBuf, tempfile::TempDir) {
    fake_host_serving(info, create_status, None)
}

fn fake_host_serving(
    info: Option<Value>,
    create_status: u16,
    metrics: Option<(&'static str, &'static str)>,
) -> (PathBuf, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("old.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let info = info.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(
                    move |request: Request<hyper::body::Incoming>| {
                        let info = info.clone();
                        async move {
                            if let ("/metrics", Some((content_type, body))) =
                                (request.uri().path(), metrics)
                            {
                                return hyper::Response::builder()
                                    .status(200)
                                    .header("content-type", content_type)
                                    .body(Full::new(Bytes::from_static(body.as_bytes())));
                            }
                            let (status, body) = match (request.uri().path(), &info) {
                                ("/healthz", _) => (200, json!({"ok": true})),
                                ("/v1/capacity", _) => {
                                    (200, json!({"running": 0, "maxRunning": 4}))
                                }
                                ("/v1/info", Some(info)) => (200, info.clone()),
                                ("/v1/sandboxes", _) => (
                                    create_status,
                                    json!({"error": "unavailable", "message": "kumobad is shutting down"}),
                                ),
                                _ => (
                                    404,
                                    json!({"error": "not_found", "message": "route not found"}),
                                ),
                            };
                            hyper::Response::builder()
                                .status(status)
                                .body(Full::new(Bytes::from(body.to_string())))
                        }
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (socket, dir)
}

#[tokio::test(flavor = "multi_thread")]
async fn hosts_outside_the_version_window_are_refused_with_the_versions() {
    let (socket, _dir) = old_host(None);
    let credentials = Credentials {
        token: "t".into(),
        ..Credentials::default()
    };
    let url = format!("unix://{}", socket.display());
    let error = super::identify(&url, None, &credentials).await.unwrap_err();
    assert!(error.contains("404 for GET /v1/info"), "{error}");
    let mut fleet = TestFleet::new(&[NewHost {
        host_id: "old".into(),
        url: url.clone(),
        preview_url: None,
        labels: BTreeMap::new(),
        credentials: credentials.clone(),
    }])
    .await;
    let (state, error) = host_state(&mut fleet).await;
    assert_eq!(state, "refused");
    assert!(
        error.as_str().unwrap().contains(super::health::VERSION),
        "{error}"
    );

    let (socket, _dir) = old_host(Some(json!({
        "hostId": "ancient", "version": "0.1.0", "images": [{"name": "default"}], "labels": {}
    })));
    let url = format!("unix://{}", socket.display());
    let error = super::identify(&url, None, &credentials).await.unwrap_err();
    assert!(
        error.starts_with("host runs kumoba 0.1.0; this fleet"),
        "{error}"
    );
    let mut fleet = TestFleet::new(&[NewHost {
        host_id: "ancient".into(),
        url,
        preview_url: None,
        labels: BTreeMap::new(),
        credentials,
    }])
    .await;
    assert_eq!(host_state(&mut fleet).await.0, "refused");
    let (status, _, _) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            serde_json::from_str(STOPPED).unwrap(),
        )
        .await;
    assert_eq!(status, 503, "a refused host took a placement");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_shutting_down_sends_the_create_to_the_next() {
    let (socket, _dir) = fake_host(
        Some(json!({
            "hostId": "closing", "version": super::health::VERSION,
            "images": [{"name": "default"}], "labels": {}, "draining": false
        })),
        503,
    );
    let kept = TestHost::new(1, &[]).await;
    let closing = NewHost {
        host_id: "closing".into(),
        url: format!("unix://{}", socket.display()),
        preview_url: None,
        labels: BTreeMap::new(),
        credentials: Credentials {
            token: "t".into(),
            ..Credentials::default()
        },
    };
    let mut fleet = TestFleet::new(&[closing, kept.new_host(None)]).await;
    let (_, _, hosts) = fleet.call("GET", "/v1/fleet/hosts", Value::Null).await;
    assert_eq!(hosts["hosts"][0]["state"], "active", "{hosts}");
    let (status, _, created) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            serde_json::from_str(STOPPED).unwrap(),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    assert!(created["id"].as_str().unwrap().starts_with(&kept.id));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_event_feed_reads_every_host_with_one_cursor() {
    let first = TestHost::new(1, &[]).await;
    let second = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[first.new_host(None), second.new_host(None)]).await;
    let mut created = Vec::new();
    for host in [&first, &second] {
        let summary = host
            .service
            .create(serde_json::from_str(STOPPED).unwrap(), false)
            .await
            .unwrap();
        created.push(format!("{}.{}", host.id, summary.meta.id));
    }
    let (status, _, page) = fleet.call("GET", "/v1/events", Value::Null).await;
    assert_eq!(status, 200, "{page}");
    let mut seen: Vec<String> = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["sandboxId"].as_str().unwrap().to_string())
        .collect();
    seen.sort();
    created.sort();
    assert_eq!(seen, created);
    let cursor = page["nextCursor"].as_str().unwrap().to_string();
    let (_, _, idle) = fleet
        .call("GET", &format!("/v1/events?cursor={cursor}"), Value::Null)
        .await;
    assert_eq!(idle["events"], json!([]));
    assert_eq!(
        idle["nextCursor"],
        cursor.as_str(),
        "an idle page keeps the cursor"
    );
    let summary = second
        .service
        .create(serde_json::from_str(STOPPED).unwrap(), false)
        .await
        .unwrap();
    first.stop();
    let (_, _, next) = fleet
        .call("GET", &format!("/v1/events?cursor={cursor}"), Value::Null)
        .await;
    let ids: Vec<&str> = next["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["sandboxId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [format!("{}.{}", second.id, summary.meta.id)]);
    assert_eq!(next["unavailableHosts"], json!([first.id]));
    assert!(next.get("removedHosts").is_none());
    let positions = super::merge::positions(next["nextCursor"].as_str().unwrap());
    assert_eq!(
        positions[&first.id],
        super::merge::positions(&cursor)[&first.id],
        "the unavailable host must keep its position"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_macos_image_goes_to_the_host_with_a_free_macos_slot() {
    let host = |id: &str, kind: Option<&str>, running: u64, max: u64, macos_running: u64| {
        let mut image = json!({"name": "macos"});
        if let Some(kind) = kind {
            image["kind"] = kind.into();
        }
        (
            id.to_string(),
            json!({
                "hostId": id, "version": super::health::VERSION, "labels": {}, "draining": false,
                "images": [image]
            }),
            json!({
                "running": running, "maxRunning": max,
                "macosRunning": macos_running, "macosMaxRunning": 2
            }),
        )
    };
    let mut hosts = Vec::new();
    let mut dirs = Vec::new();
    for (id, info, capacity) in [
        host("busy", Some("macos"), 2, 10, 2),
        host("roomy", Some("macos"), 1, 10, 1),
        host("idle", Some("macos"), 0, 3, 0),
        host("older", None, 0, 1, 2),
    ] {
        let (socket, dir) = macos_host(info, capacity);
        dirs.push(dir);
        hosts.push(NewHost {
            host_id: id,
            url: format!("unix://{}", socket.display()),
            preview_url: None,
            labels: BTreeMap::new(),
            credentials: Credentials {
                token: "t".into(),
                ..Credentials::default()
            },
        });
    }
    let fleet = TestFleet::new(&hosts).await;
    let candidates = super::place::candidates(
        &fleet.fleet.registry.hosts(),
        2,
        "macos",
        &BTreeMap::new(),
        4096,
        false,
    )
    .unwrap();
    let order: Vec<&str> = candidates
        .iter()
        .map(|host| host.record.host_id.as_str())
        .collect();
    assert_eq!(
        order,
        ["idle", "older", "roomy"],
        "busy has no free macOS slot; idle has 2, roomy 1; older reports no kind, so its own 429 decides"
    );
}

async fn reporting_fleet(hosts: Vec<(&str, Value, Value)>) -> (TestFleet, Vec<tempfile::TempDir>) {
    let mut added = Vec::new();
    let mut dirs = Vec::new();
    for (id, image, capacity) in hosts {
        let info = json!({
            "hostId": id, "version": super::health::VERSION, "labels": {}, "draining": false,
            "images": [image]
        });
        let (socket, dir) = macos_host(info, capacity);
        dirs.push(dir);
        added.push(NewHost {
            host_id: id.to_string(),
            url: format!("unix://{}", socket.display()),
            preview_url: None,
            labels: BTreeMap::new(),
            credentials: Credentials {
                token: "t".into(),
                ..Credentials::default()
            },
        });
    }
    (TestFleet::new(&added).await, dirs)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_reporting_numbers_past_the_integer_range_never_ranks_ahead() {
    let linux = json!({"name": "default"});
    let macos = json!({"name": "macos", "kind": "macos"});
    let (fleet, _dirs) = reporting_fleet(vec![
        (
            "honest",
            linux.clone(),
            json!({"running": 0, "maxRunning": 2}),
        ),
        (
            "slots",
            linux.clone(),
            json!({"running": 1, "maxRunning": i64::MIN}),
        ),
        (
            "disk",
            linux.clone(),
            json!({
                "running": 0, "maxRunning": 2,
                "disk": {"freeBytes": i64::MIN, "minFreeBytes": 1}
            }),
        ),
        (
            "memory",
            linux,
            json!({
                "running": 0, "maxRunning": 1,
                "memoryMibBudget": i64::MAX, "memoryMibInUse": -1
            }),
        ),
        (
            "mac-honest",
            macos.clone(),
            json!({"running": 0, "maxRunning": 4, "macosRunning": 0, "macosMaxRunning": 2}),
        ),
        (
            "mac-slots",
            macos,
            json!({
                "running": 0, "maxRunning": 4,
                "macosRunning": 1, "macosMaxRunning": i64::MIN
            }),
        ),
    ])
    .await;
    let order = |image: &str| {
        super::place::candidates(
            &fleet.fleet.registry.hosts(),
            2,
            image,
            &BTreeMap::new(),
            4096,
            false,
        )
        .unwrap()
        .iter()
        .map(|host| host.record.host_id.clone())
        .collect::<Vec<_>>()
    };
    assert_eq!(order("default"), ["honest", "memory", "slots", "disk"]);
    assert_eq!(order("macos"), ["mac-honest"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_fleet_capacity_total_stops_at_the_largest_number() {
    let image = json!({"name": "default"});
    let (mut fleet, _dirs) = reporting_fleet(vec![
        (
            "a",
            image.clone(),
            json!({"running": u64::MAX, "maxRunning": u64::MAX}),
        ),
        ("b", image, json!({"running": 1, "maxRunning": 2})),
    ])
    .await;
    let (status, _, capacity) = fleet.call("GET", "/v1/capacity", Value::Null).await;
    assert_eq!(status, 200, "{capacity}");
    assert_eq!(
        (capacity["running"].clone(), capacity["maxRunning"].clone()),
        (u64::MAX.into(), u64::MAX.into())
    );
}

fn macos_host(info: Value, capacity: Value) -> (PathBuf, tempfile::TempDir) {
    scripted_host(info, capacity, 200, json!({"ok": true}))
}

fn scripted_host(
    info: Value,
    capacity: Value,
    create_status: u16,
    create: Value,
) -> (PathBuf, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("mac.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (info, capacity, create) = (info.clone(), capacity.clone(), create.clone());
            tokio::spawn(async move {
                let service =
                    hyper::service::service_fn(move |request: Request<hyper::body::Incoming>| {
                        let (status, body) = match request.uri().path() {
                            "/v1/info" => (200, info.clone()),
                            "/v1/capacity" => (200, capacity.clone()),
                            "/v1/sandboxes" => (create_status, create.clone()),
                            _ => (200, json!({"ok": true})),
                        };
                        async move {
                            hyper::Response::builder()
                                .status(status)
                                .body(Full::new(Bytes::from(body.to_string())))
                        }
                    });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (socket, dir)
}

struct PairingHost {
    url: String,
    fingerprint: String,
    tokens: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    previews: Arc<std::sync::Mutex<Vec<bool>>>,
}

fn build_pairing_tls() -> (
    String,
    Arc<rcgen::CertifiedIssuer<'static, rcgen::KeyPair>>,
    tokio_rustls::TlsAcceptor,
) {
    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair,
        KeyUsagePurpose, SanType,
    };
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use sha2::Digest;
    let server_key = KeyPair::generate().unwrap();
    let mut server_params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    server_params
        .subject_alt_names
        .push(SanType::IpAddress([127, 0, 0, 1].into()));
    let server = server_params.self_signed(&server_key).unwrap();
    let fingerprint = hex(&sha2::Sha256::digest(server.der().as_ref()));
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "client CA");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    let ca =
        Arc::new(CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap());
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca.der().clone()).unwrap();
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        crate::dial::provider(),
    )
    .allow_unauthenticated()
    .build()
    .unwrap();
    let mut config = rustls::ServerConfig::builder_with_provider(crate::dial::provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![server.der().clone()],
            PrivateKeyDer::from(PrivatePkcs8KeyDer::from(server_key.serialize_der())),
        )
        .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    (
        fingerprint,
        ca,
        tokio_rustls::TlsAcceptor::from(Arc::new(config)),
    )
}

fn handle_pair_body(
    body: &Value,
    unused: &std::sync::Mutex<std::collections::HashSet<String>>,
    ca: &rcgen::CertifiedIssuer<'static, rcgen::KeyPair>,
    id: &str,
) -> (u16, Value) {
    use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa};
    let token = body["pairingToken"].as_str().unwrap_or("").to_string();
    if unused.lock().unwrap().remove(&token) {
        let csr = rcgen::CertificateSigningRequestParams::from_pem(body["csr"].as_str().unwrap())
            .unwrap();
        let mut params = CertificateParams::default();
        params.distinguished_name.push(
            DnType::CommonName,
            body["name"].as_str().unwrap_or("kumobad-fleet"),
        );
        params.is_ca = IsCa::ExplicitNoCa;
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let cert = params.signed_by(&csr.public_key, ca).unwrap();
        (
            200,
            json!({
                "certificate": cert.pem(), "caCertificate": ca.pem(),
                "token": "paired-token", "hostId": id,
                "name": body["name"], "notAfterMs": 1_900_000_000_000u64
            }),
        )
    } else {
        (
            403,
            json!({"error": "forbidden", "message": "pairing token is invalid, used or expired"}),
        )
    }
}

impl PairingHost {
    async fn new(host_id: &str) -> Self {
        Self::running(host_id, super::health::VERSION).await
    }

    async fn running(host_id: &str, version: &'static str) -> Self {
        let (fingerprint, ca, acceptor) = build_pairing_tls();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let tokens = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let (unused, id) = (tokens.clone(), host_id.to_string());
        let previews = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = previews.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let Ok(stream) = acceptor.accept(stream).await else {
                    continue;
                };
                let verified = stream.get_ref().1.peer_certificates().is_some();
                let seen = seen.clone();
                let (ca, unused, id) = (ca.clone(), unused.clone(), id.clone());
                let service =
                    hyper::service::service_fn(move |request: Request<hyper::body::Incoming>| {
                        let (ca, unused, id) = (ca.clone(), unused.clone(), id.clone());
                        let seen = seen.clone();
                        async move {
                            let path = request.uri().path().to_string();
                            if path.starts_with("/v1/preview/") {
                                seen.lock().unwrap().push(verified);
                                return hyper::Response::builder()
                                    .status(200)
                                    .body(Full::new(Bytes::from_static(b"page")));
                            }
                            let bearer = request
                                .headers()
                                .get("authorization")
                                .is_some_and(|value| value == "Bearer paired-token");
                            let (status, body) = if path == "/v1/pair" {
                                let body: Value = serde_json::from_slice(
                                    &request.into_body().collect().await.unwrap().to_bytes(),
                                )
                                .unwrap();
                                handle_pair_body(&body, &unused, &ca, &id)
                            } else if !verified || !bearer {
                                (401, json!({"error": "unauthorized"}))
                            } else {
                                match path.as_str() {
                                    "/v1/info" => (
                                        200,
                                        json!({
                                            "hostId": id, "version": version,
                                            "images": [{"name": "default", "kind": "linux"}],
                                            "labels": {}, "draining": false
                                        }),
                                    ),
                                    "/v1/capacity" => (200, json!({"running": 0, "maxRunning": 2})),
                                    _ => (200, json!({"ok": true})),
                                }
                            };
                            hyper::Response::builder()
                                .status(status)
                                .body(Full::new(Bytes::from(body.to_string())))
                        }
                    });
                tokio::spawn(
                    hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service),
                );
            }
        });
        Self {
            url: format!("https://127.0.0.1:{port}"),
            fingerprint,
            tokens,
            previews,
        }
    }

    fn code(&self) -> String {
        let token: String = format!("token-{}", self.tokens.lock().unwrap().len());
        self.tokens.lock().unwrap().insert(token.clone());
        super::pairing::encode(&json!({
            "url": self.url, "previewUrl": null,
            "fingerprint": self.fingerprint, "pairingToken": token
        }))
    }
}

fn pairing_options(code: String) -> super::AddOptions {
    super::AddOptions {
        code: Some(code),
        ..super::AddOptions::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pairing_code_adds_a_host_that_is_then_reached_over_mutual_tls() {
    let host = PairingHost::new("paired-host").await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("hosts.json"), &dir.path().join("key")).unwrap();
    let code = host.code();
    let added = super::add_host(&store, pairing_options(code.clone()))
        .await
        .unwrap();
    assert_eq!(added["added"], "paired-host");
    assert_eq!(added["clientCertificateExpiresAtMs"], 1_900_000_000_000u64);
    let record = store.load().unwrap().remove(0);
    let credentials = store.credentials(&record).unwrap();
    assert_eq!(credentials.token, "paired-token");
    assert_eq!(
        credentials.fingerprint.as_deref(),
        Some(host.fingerprint.as_str())
    );
    assert!(credentials.cert_pem.unwrap().contains("BEGIN CERTIFICATE"));
    assert!(credentials.key_pem.unwrap().contains("PRIVATE KEY"));
    let text = std::fs::read_to_string(dir.path().join("hosts.json")).unwrap();
    assert!(!text.contains("paired-token") && !text.contains("PRIVATE KEY"));
    let registry = Registry::open(
        Store::open(dir.path().join("hosts.json"), &dir.path().join("key")).unwrap(),
    )
    .unwrap();
    registry.poll_all().await;
    assert_eq!(
        registry.describe(1)[0]["state"],
        "active",
        "{}",
        registry.describe(1)[0]
    );

    let reused = super::add_host(&store, pairing_options(code))
        .await
        .unwrap_err();
    assert!(reused.contains("already in this fleet"), "{reused}");
    let unspent = host.code();
    let duplicate = super::add_host(&store, pairing_options(unspent))
        .await
        .unwrap_err();
    assert!(
        duplicate.contains("kumobad fleet repair paired-host")
            && duplicate.contains("nothing was paired"),
        "{duplicate}"
    );
    assert_eq!(
        host.tokens.lock().unwrap().len(),
        1,
        "a code for a known host was spent"
    );
    host.tokens.lock().unwrap().clear();

    let before = store.credentials(&store.load().unwrap()[0]).unwrap();
    let repaired = super::repair_host(&store, "paired-host", pairing_options(host.code()))
        .await
        .unwrap();
    assert_eq!(repaired["repaired"], "paired-host");
    let after = store.credentials(&store.load().unwrap()[0]).unwrap();
    assert_ne!(
        before.key_pem, after.key_pem,
        "repair kept the old client key"
    );
    let other = PairingHost::new("someone-else").await;
    let error = super::repair_host(&store, "paired-host", pairing_options(other.code()))
        .await
        .unwrap_err();
    assert!(error.contains("pairs host someone-else"), "{error}");
    assert!(
        error.contains("client certificate CN=kumobad-fleet serial"),
        "the issued certificate is not named: {error}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn checks_that_need_no_pairing_run_before_the_code_is_spent() {
    let host = PairingHost::new("checked").await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("hosts.json"), &dir.path().join("key")).unwrap();
    for (url, preview) in [
        (Some("http://127.0.0.1:1"), None),
        (Some("unix:///tmp/kumobad.sock"), None),
        (None, Some("http://10.0.0.9:7789")),
        (None, Some("ftp://nowhere")),
    ] {
        let options = super::AddOptions {
            code: Some(host.code()),
            url: url.map(str::to_string),
            preview_url: preview.map(str::to_string),
            ..super::AddOptions::default()
        };
        let error = super::add_host(&store, options).await.unwrap_err();
        assert!(
            error.contains("https://") || error.contains("preview URL"),
            "{url:?} {preview:?}: {error}"
        );
    }
    assert_eq!(
        host.tokens.lock().unwrap().len(),
        4,
        "a refused code was spent"
    );
    let old = PairingHost::running("old", "0.1.0").await;
    let error = super::add_host(&store, pairing_options(old.code()))
        .await
        .unwrap_err();
    assert!(error.starts_with("host runs kumoba 0.1.0"), "{error}");
    assert!(
        error.contains("client certificate CN=kumobad-fleet serial"),
        "{error}"
    );
}

#[test]
fn explicit_flags_then_the_new_code_then_the_saved_entry_set_a_repairs_urls() {
    let code = super::pairing::Code {
        url: "https://new:7788".into(),
        preview_url: None,
        fingerprint: "ab".repeat(32),
        pairing_token: "t".into(),
    };
    let saved: super::hosts::HostRecord = serde_json::from_value(json!({
        "hostId": "h", "url": "https://old:7788", "previewUrl": "https://old:7789",
        "labels": {}, "addedAtMs": 0, "sealed": ""
    }))
    .unwrap();
    let options = |url: Option<&str>, preview: Option<&str>| super::AddOptions {
        url: url.map(str::to_string),
        preview_url: preview.map(str::to_string),
        ..super::AddOptions::default()
    };
    assert_eq!(
        super::endpoints(&options(None, None), &code, Some(&saved)),
        (
            "https://new:7788".to_string(),
            Some("https://old:7789".to_string())
        )
    );
    let with_preview = super::pairing::Code {
        preview_url: Some("https://new:7789".into()),
        ..code
    };
    assert_eq!(
        super::endpoints(&options(None, None), &with_preview, Some(&saved))
            .1
            .as_deref(),
        Some("https://new:7789")
    );
    assert_eq!(
        super::endpoints(
            &options(Some("https://flag:1"), Some("https://flag:2")),
            &with_preview,
            Some(&saved)
        ),
        (
            "https://flag:1".to_string(),
            Some("https://flag:2".to_string())
        )
    );
}

async fn slow_pairing_host(reply: &'static [u8], stall: bool) -> (String, String) {
    use rcgen::{CertificateParams, KeyPair, SanType};
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use sha2::Digest;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    params
        .subject_alt_names
        .push(SanType::IpAddress([127, 0, 0, 1].into()));
    let cert = params.self_signed(&key).unwrap();
    let fingerprint = hex(&sha2::Sha256::digest(cert.der().as_ref()));
    let mut config = rustls::ServerConfig::builder_with_provider(crate::dial::provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let Ok(mut stream) = acceptor.accept(stream).await else {
                continue;
            };
            tokio::spawn(async move {
                let mut chunk = [0u8; 4096];
                let _ = stream.read(&mut chunk).await;
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                    reply.len() + usize::from(stall)
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(reply).await;
                if stall {
                    tokio::time::sleep(Duration::from_secs(600)).await;
                }
            });
        }
    });
    (format!("https://127.0.0.1:{port}"), fingerprint)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_or_oversized_pairing_reply_is_refused() {
    static HUGE: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| vec![b' '; 200 * 1024]);
    for (reply, stall, expected) in [
        (&b"{"[..], true, "did not finish answering"),
        (&HUGE[..], false, "too large"),
    ] {
        let (url, fingerprint) = slow_pairing_host(reply, stall).await;
        let code = super::pairing::Code {
            url: url.clone(),
            preview_url: None,
            fingerprint,
            pairing_token: "t".into(),
        };
        let error = super::pairing::pair_within(&code, &url, None, Duration::from_millis(500))
            .await
            .unwrap_err();
        assert!(error.contains(expected), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pairing_code_whose_fingerprint_does_not_match_spends_nothing() {
    let host = PairingHost::new("pinned").await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("hosts.json"), &dir.path().join("key")).unwrap();
    let code = host.code();
    let decoded = super::pairing::decode(&code).unwrap();
    let forged = super::pairing::encode(&json!({
        "url": decoded.url, "previewUrl": null,
        "fingerprint": "00".repeat(32), "pairingToken": decoded.pairing_token
    }));
    let error = super::add_host(&store, pairing_options(forged))
        .await
        .unwrap_err();
    assert!(error.contains("fingerprint"), "{error}");
    assert_eq!(
        host.tokens.lock().unwrap().len(),
        1,
        "the token was spent on the wrong host"
    );
    assert_eq!(store.load().unwrap(), Vec::new());
    super::add_host(&store, pairing_options(code))
        .await
        .unwrap();
}

#[test]
fn a_code_takes_no_hand_copied_credentials() {
    let args = |list: &[&str]| {
        list.iter()
            .map(|each| (*each).to_string())
            .collect::<Vec<_>>()
    };
    let code = super::pairing::encode(&json!({
        "url": "https://h:1", "previewUrl": null, "fingerprint": "ab".repeat(32), "pairingToken": "t"
    }));
    let error = super::parse_add(&args(&[&code, "--token-file", "t"]), true)
        .err()
        .unwrap();
    assert!(error.contains("does not go with a pairing code"), "{error}");
    assert!(
        super::parse_add(
            &args(&[&code, "--url", "https://other:7788", "--label", "a=b"]),
            true
        )
        .is_ok()
    );
    assert!(
        super::parse_add(
            &args(&["--name", "x", "--url", "u", "--token-file", "t"]),
            true
        )
        .is_err()
    );
    assert!(super::parse_add(&args(&[&code, "--label", "a=b"]), false).is_err());
    let error = super::parse_add(&args(&[]), true).err().unwrap();
    assert!(error.contains("pairing code"), "{error}");
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Misbehave {
    Hang,
    ReadAndDrop,
    NotJson,
    HeadersOnly,
    Late,
    Contrary,
}

fn prune_reply(dry_run: bool, freed_bytes: u64) -> String {
    let body = json!({"dryRun": dry_run, "sandboxes": [], "freedBytes": freed_bytes}).to_string();
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

struct RawHost {
    socket: PathBuf,
    healthy: Arc<std::sync::atomic::AtomicBool>,
    posts: Arc<std::sync::atomic::AtomicUsize>,
    targets: Arc<std::sync::Mutex<Vec<String>>>,
    _dir: tempfile::TempDir,
}

async fn read_raw_head(stream: &mut UnixStream) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let count = stream.read(&mut chunk).await.ok()?;
        if count == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..count]);
        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
    let length: usize = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buffer.len() < head_end + length {
        let count = stream.read(&mut chunk).await.ok()?;
        if count == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..count]);
    }
    Some(head)
}

async fn serve_raw_connection(
    mut stream: UnixStream,
    state: Arc<std::sync::atomic::AtomicBool>,
    counted: Arc<std::sync::atomic::AtomicUsize>,
    recorded: Arc<std::sync::Mutex<Vec<String>>>,
    id: String,
    misbehave: Misbehave,
    on: &'static str,
) {
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncWriteExt;
    let Some(head) = read_raw_head(&mut stream).await else {
        return;
    };
    let mut words = head.split_whitespace();
    let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    let target = path.to_string();
    let path = path.split('?').next().unwrap_or("");
    if path == on {
        recorded.lock().unwrap().push(target.clone());
        if method == "POST" {
            counted.fetch_add(1, Ordering::SeqCst);
        }
        match misbehave {
            Misbehave::Hang => {
                tokio::time::sleep(Duration::from_secs(600)).await;
                return;
            }
            Misbehave::ReadAndDrop => return,
            Misbehave::NotJson => {
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 8\r\nconnection: close\r\n\r\nnot json")
                    .await;
                return;
            }
            Misbehave::HeadersOnly => {
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 64\r\n\r\n{")
                    .await;
                tokio::time::sleep(Duration::from_secs(600)).await;
                return;
            }
            Misbehave::Late => {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                let asked = target.contains("dryRun=true");
                let _ = stream.write_all(prune_reply(asked, 7).as_bytes()).await;
                return;
            }
            Misbehave::Contrary => {
                let asked = target.contains("dryRun=true");
                let _ = stream.write_all(prune_reply(!asked, 0).as_bytes()).await;
                return;
            }
        }
    }
    let body = match path {
        "/healthz" if !state.load(Ordering::SeqCst) => {
            let _ = stream
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}")
                .await;
            return;
        }
        "/v1/info" => json!({
            "hostId": id, "version": super::health::VERSION, "labels": {},
            "draining": false,
            "images": [{"name": "default", "kind": "linux"}, {"name": "special", "kind": "linux"}]
        }),
        "/v1/capacity" => json!({"running": 0, "maxRunning": 50}),
        _ => json!({"ok": true}),
    }
    .to_string();
    let reply = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
}

impl RawHost {
    fn new(id: &str, misbehave: Misbehave, on: &'static str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("raw.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let healthy = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let targets = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (state, counted, id) = (healthy.clone(), posts.clone(), id.to_string());
        let recorded = targets.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve_raw_connection(
                    stream,
                    state.clone(),
                    counted.clone(),
                    recorded.clone(),
                    id.clone(),
                    misbehave,
                    on,
                ));
            }
        });
        Self {
            socket,
            healthy,
            posts,
            targets,
            _dir: dir,
        }
    }

    fn new_host(&self, id: &str) -> NewHost {
        NewHost {
            host_id: id.into(),
            url: format!("unix://{}", self.socket.display()),
            preview_url: None,
            labels: BTreeMap::new(),
            credentials: Credentials {
                token: "t".into(),
                ..Credentials::default()
            },
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_hangs_on_a_merged_read_is_left_out_after_the_read_timeout() {
    let hung = RawHost::new("hung", Misbehave::Hang, "/v1/sandboxes");
    let kept = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[hung.new_host("hung"), kept.new_host(None)]).await;
    let (status, _, list) = tokio::time::timeout(
        Duration::from_secs(5),
        fleet.call("GET", "/v1/sandboxes", Value::Null),
    )
    .await
    .expect("the merged list waited on the hung host");
    assert_eq!(status, 200);
    assert_eq!(list["unavailableHosts"], json!(["hung"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_waiting_on_a_host_ends_once_the_host_turns_unhealthy() {
    let hung = RawHost::new("hung", Misbehave::Hang, "/v1/sandboxes");
    let fleet = TestFleet::new(&[hung.new_host("hung")]).await;
    let mut sender = connect(fleet.fleet.clone(), Listener::Api).await;
    let creating = tokio::spawn(async move {
        let request = Request::post("/v1/sandboxes")
            .header("authorization", format!("Bearer {FLEET_TOKEN}"))
            .body(Full::new(Bytes::from(
                r#"{"image":"default","start":true}"#,
            )))
            .unwrap();
        reply(&mut sender, request).await
    });
    until("the create never reached the host", || {
        hung.posts.load(std::sync::atomic::Ordering::SeqCst) == 1
    })
    .await;
    hung.healthy
        .store(false, std::sync::atomic::Ordering::SeqCst);
    fleet.poll().await;
    fleet.poll().await;
    let (status, _, body) = tokio::time::timeout(Duration::from_secs(5), creating)
        .await
        .expect("the create kept waiting on a host that stopped answering")
        .unwrap();
    assert_eq!(
        (status, body["error"].as_str()),
        (503, Some("host_unavailable")),
        "{body}"
    );
    assert!(body["message"].as_str().unwrap().contains("hung"), "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_the_host_read_but_never_answered_is_not_placed_again() {
    let dropping = RawHost::new("dropping", Misbehave::ReadAndDrop, "/v1/sandboxes");
    let other = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[dropping.new_host("dropping"), other.new_host(None)]).await;
    let (status, _, body) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            serde_json::from_str(STOPPED).unwrap(),
        )
        .await;
    assert_eq!(dropping.posts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        (status, body["error"].as_str()),
        (503, Some("host_unavailable")),
        "{body}"
    );
    assert!(
        body["message"].as_str().unwrap().contains("dropping"),
        "{body}"
    );
    assert_eq!(
        (&body["mayExist"], body["reason"].as_str()),
        (&Value::Bool(true), Some("may_exist")),
        "{body}"
    );
    assert_eq!(other.sandboxes(), 0, "the create ran on a second host");

    let mut alone = TestFleet::new(&[other.new_host(None)]).await;
    other.stop();
    let (status, _, body) = alone
        .call(
            "POST",
            "/v1/sandboxes",
            serde_json::from_str(STOPPED).unwrap(),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (503, Some("host_unavailable")),
        "{body}"
    );
    assert!(
        body.get("mayExist").is_none() && body.get("reason").is_none(),
        "a create that never left the fleet: {body}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forwarded_call_the_host_read_but_never_answered_may_have_run() {
    let start = RawHost::new(
        "dropping",
        Misbehave::ReadAndDrop,
        "/v1/sandboxes/sbx-1/start",
    );
    let mut fleet = TestFleet::new(&[start.new_host("dropping")]).await;
    let (status, _, body) = fleet
        .call("POST", "/v1/sandboxes/dropping.sbx-1/start", Value::Null)
        .await;
    assert_eq!(
        (status, body["error"].as_str(), body["reason"].as_str()),
        (503, Some("host_unavailable"), Some("outcome_unknown")),
        "{body}"
    );
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("may have taken effect"),
        "{body}"
    );

    let read = RawHost::new("reading", Misbehave::ReadAndDrop, "/v1/sandboxes/sbx-1");
    let mut fleet = TestFleet::new(&[read.new_host("reading")]).await;
    let (status, _, body) = fleet
        .call("GET", "/v1/sandboxes/reading.sbx-1", Value::Null)
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (503, Some("host_unavailable")),
        "{body}"
    );
    assert!(
        body.get("reason").is_none(),
        "a read is safe to retry: {body}"
    );

    let stalling = RawHost::new(
        "stalling",
        Misbehave::HeadersOnly,
        "/v1/sandboxes/sbx-1/stop",
    );
    let fleet = TestFleet::new(&[stalling.new_host("stalling")]).await;
    let mut sender = connect(fleet.fleet.clone(), Listener::Api).await;
    let stopping = tokio::spawn(async move {
        let request = Request::post("/v1/sandboxes/stalling.sbx-1/stop")
            .header("authorization", format!("Bearer {FLEET_TOKEN}"))
            .body(Full::new(Bytes::new()))
            .unwrap();
        reply(&mut sender, request).await
    });
    until("the stop never reached the host", || {
        stalling.posts.load(std::sync::atomic::Ordering::SeqCst) == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    stalling
        .healthy
        .store(false, std::sync::atomic::Ordering::SeqCst);
    fleet.poll().await;
    fleet.poll().await;
    let (status, _, body) = tokio::time::timeout(Duration::from_secs(5), stopping)
        .await
        .expect("the stop kept reading a body that never finished")
        .unwrap();
    assert_eq!(
        (status, body["reason"].as_str()),
        (503, Some("outcome_unknown")),
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_the_host_answered_with_something_other_than_json_may_have_run() {
    let start = RawHost::new("garbled", Misbehave::NotJson, "/v1/sandboxes/sbx-1/start");
    let mut fleet = TestFleet::new(&[start.new_host("garbled")]).await;
    let (status, _, body) = fleet
        .call("POST", "/v1/sandboxes/garbled.sbx-1/start", Value::Null)
        .await;
    assert_eq!(
        (status, body["error"].as_str(), body["reason"].as_str()),
        (503, Some("host_unavailable"), Some("outcome_unknown")),
        "{body}"
    );
    let read = RawHost::new("garbled", Misbehave::NotJson, "/v1/sandboxes/sbx-1");
    let mut fleet = TestFleet::new(&[read.new_host("garbled")]).await;
    let (status, _, body) = fleet
        .call("GET", "/v1/sandboxes/garbled.sbx-1", Value::Null)
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (502, Some("bad_gateway")),
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_import_the_host_read_but_never_answered_may_exist() {
    let dropping = RawHost::new("dropping", Misbehave::ReadAndDrop, "/v1/sandboxes/import");
    let mut fleet = TestFleet::new(&[dropping.new_host("dropping")]).await;
    let (status, _, body) = fleet.call("POST", "/v1/sandboxes/import", json!({})).await;
    assert_eq!(
        (status, body["reason"].as_str(), &body["mayExist"]),
        (503, Some("may_exist"), &json!(true)),
        "{body}"
    );
}

struct Gate {
    port: u16,
    stall: Arc<std::sync::atomic::AtomicBool>,
    bridges: Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>,
}

impl Gate {
    async fn new(target: std::net::SocketAddr) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let stall = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stalling = stall.clone();
        let bridges = Arc::new(std::sync::Mutex::new(Vec::<tokio::task::AbortHandle>::new()));
        let active = bridges.clone();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut client, _)) = listener.accept().await {
                if stalling.load(std::sync::atomic::Ordering::SeqCst) {
                    if held.is_empty() {
                        held.push(client);
                    }
                    continue;
                }
                let handle = tokio::spawn(async move {
                    if let Ok(mut host) = tokio::net::TcpStream::connect(target).await {
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut host).await;
                    }
                });
                let mut list = active.lock().unwrap();
                list.retain(|each| !each.is_finished());
                list.push(handle.abort_handle());
            }
        });
        Self {
            port,
            stall,
            bridges,
        }
    }

    fn begin_stall(&self) {
        self.stall.store(true, std::sync::atomic::Ordering::SeqCst);
        for handle in self.bridges.lock().unwrap().drain(..) {
            handle.abort();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_whose_tls_handshake_never_finished_never_left_the_fleet() {
    for (path, body) in [
        ("/v1/sandboxes/<id>/start", ""),
        ("/v1/sandboxes", STOPPED),
        ("/v1/sandboxes/import", "{}"),
    ] {
        let authority = crate::tls::testing::Authority::new("kumoba host CA");
        let host = TlsHost::new(&authority, false).await;
        let target: std::net::SocketAddr = host.url.trim_start_matches("https://").parse().unwrap();
        let gate = Gate::new(target).await;
        let mut entry = host.new_host(Credentials {
            fingerprint: Some(host.fingerprint()),
            ..Credentials::default()
        });
        entry.url = format!("https://127.0.0.1:{}", gate.port);
        let fleet = TestFleet::new(&[entry]).await;
        let mut sender = connect(fleet.fleet.clone(), Listener::Api).await;
        gate.begin_stall();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let path = path.replace("<id>", &format!("{}.sbx-1", host.id));
        let calling = tokio::spawn(async move {
            let request = Request::post(path)
                .header("authorization", format!("Bearer {FLEET_TOKEN}"))
                .header("content-length", body.len())
                .body(Full::new(Bytes::from(body)))
                .unwrap();
            reply(&mut sender, request).await
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        fleet.poll().await;
        fleet.poll().await;
        let (status, _, answer) = tokio::time::timeout(Duration::from_secs(3), calling)
            .await
            .expect("the call kept waiting on a stalled handshake")
            .unwrap();
        assert_eq!(
            (status, answer["error"].as_str()),
            (503, Some("host_unavailable")),
            "{body}: {answer}"
        );
        assert!(
            answer.get("reason").is_none() && answer.get("mayExist").is_none(),
            "{body}: it never reached the host: {answer}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_or_import_answered_with_something_other_than_json_may_exist() {
    for (on, body) in [("/v1/sandboxes", STOPPED), ("/v1/sandboxes/import", "{}")] {
        let garbled = RawHost::new("garbled", Misbehave::NotJson, on);
        let mut fleet = TestFleet::new(&[garbled.new_host("garbled")]).await;
        let (status, _, answer) = fleet
            .call("POST", on, serde_json::from_str(body).unwrap())
            .await;
        assert_eq!(
            (
                status,
                answer["error"].as_str(),
                answer["reason"].as_str(),
                &answer["mayExist"]
            ),
            (
                503,
                Some("host_unavailable"),
                Some("may_exist"),
                &json!(true)
            ),
            "{on}: {answer}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_whose_answer_stalls_after_its_headers_ends_and_may_exist() {
    let stalling = RawHost::new("stalling", Misbehave::HeadersOnly, "/v1/sandboxes");
    let fleet = TestFleet::new(&[stalling.new_host("stalling")]).await;
    let mut sender = connect(fleet.fleet.clone(), Listener::Api).await;
    let creating = tokio::spawn(async move {
        let request = Request::post("/v1/sandboxes")
            .header("authorization", format!("Bearer {FLEET_TOKEN}"))
            .body(Full::new(Bytes::from(STOPPED)))
            .unwrap();
        reply(&mut sender, request).await
    });
    until("the create never reached the host", || {
        stalling.posts.load(std::sync::atomic::Ordering::SeqCst) == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    stalling
        .healthy
        .store(false, std::sync::atomic::Ordering::SeqCst);
    fleet.poll().await;
    fleet.poll().await;
    let (status, _, body) = tokio::time::timeout(Duration::from_secs(5), creating)
        .await
        .expect("the create kept reading a body that never finished")
        .unwrap();
    assert_eq!(
        (status, body["mayExist"].clone()),
        (503, json!(true)),
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_refuses_the_fleets_certificate_was_never_reached() {
    let authority = crate::tls::testing::Authority::new("kumoba host CA");
    let host = TlsHost::new(&authority, true).await;
    let stranger = crate::tls::testing::Authority::new("someone else").client();
    let credentials = Credentials {
        token: "t".into(),
        ca_pem: Some(authority.pem()),
        cert_pem: Some(stranger.pem.clone()),
        key_pem: Some(stranger.key_pem.clone()),
        ..Credentials::default()
    };
    let upstream = super::upstream::Upstream::new("tls", &host.url, None, &credentials).unwrap();
    let request = Request::post("/v1/sandboxes")
        .body(Full::new(Bytes::from(STOPPED)))
        .unwrap();
    let failure = upstream.send_tracked(request).await.err().unwrap();
    assert!(
        !failure.reached,
        "a request the host's TLS refused counted as delivered: {}",
        failure.error
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn merged_cursors_forget_a_host_removed_from_the_fleet() {
    let first = TestHost::new(1, &[]).await;
    let second = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[first.new_host(None), second.new_host(None)]).await;
    let now = crate::service::now_ms() - 1_000;
    for host in [&first, &second] {
        host.service
            .create(serde_json::from_str(STOPPED).unwrap(), false)
            .await
            .unwrap();
        for index in 0..3 {
            host.service
                .access_log
                .append(&crate::access_log::AccessEntry::dropped_marker(
                    format!("sandbox-{index}"),
                    BTreeMap::new(),
                    now,
                    1,
                ))
                .unwrap();
        }
    }
    let (_, _, page) = fleet
        .call("GET", "/v1/access-log?limit=1", Value::Null)
        .await;
    let cursor = page["nextCursor"].as_str().unwrap().to_string();
    let (_, _, events) = fleet.call("GET", "/v1/events", Value::Null).await;
    assert_eq!(events["events"].as_array().unwrap().len(), 2);
    let events_cursor = events["nextCursor"].as_str().unwrap();
    let mut expected = super::merge::positions(events_cursor);
    assert!(expected[&first.id].is_some());
    assert!(expected.remove(&second.id).flatten().is_some());
    let store = Store::open(
        fleet.dir.path().join("hosts.json"),
        &fleet.dir.path().join("key"),
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    store.remove(&second.id).unwrap();
    fleet.poll().await;
    let (_, _, page) = fleet
        .call(
            "GET",
            &format!("/v1/access-log?limit=1&cursor={cursor}"),
            Value::Null,
        )
        .await;
    assert_eq!(page["removedHosts"], json!([second.id]));
    let mut cursor = page["nextCursor"].as_str().map(str::to_string);
    for _ in 0..5 {
        let Some(at) = cursor else { break };
        assert!(!super::merge::positions(&at).contains_key(&second.id));
        let (_, _, page) = fleet
            .call(
                "GET",
                &format!("/v1/access-log?limit=1&cursor={at}"),
                Value::Null,
            )
            .await;
        assert!(page.get("removedHosts").is_none());
        cursor = page["nextCursor"].as_str().map(str::to_string);
    }
    assert!(
        cursor.is_none(),
        "paging never ended after a host was removed"
    );
    let (_, _, resumed) = fleet
        .call(
            "GET",
            &format!("/v1/events?cursor={events_cursor}"),
            Value::Null,
        )
        .await;
    assert_eq!(resumed["removedHosts"], json!([second.id]));
    assert_eq!(resumed["events"], json!([]));
    let next = resumed["nextCursor"].as_str().unwrap();
    assert_eq!(super::merge::positions(next), expected);
    let (_, _, idle) = fleet
        .call("GET", &format!("/v1/events?cursor={next}"), Value::Null)
        .await;
    assert!(idle.get("removedHosts").is_none());
    assert_eq!(idle["nextCursor"], next);

    tokio::time::sleep(Duration::from_millis(20)).await;
    store.remove(&first.id).unwrap();
    fleet.poll().await;
    let (_, _, empty) = fleet
        .call("GET", &format!("/v1/events?cursor={next}"), Value::Null)
        .await;
    assert_eq!(empty["removedHosts"], json!([first.id]));
    assert_eq!(empty["nextCursor"], Value::Null);
    let (_, _, idle) = fleet.call("GET", "/v1/events", Value::Null).await;
    assert!(idle.get("removedHosts").is_none());
    assert_eq!(idle["nextCursor"], Value::Null);
}

#[test]
fn desktop_links_through_the_fleet_reach_both_viewers() {
    let vnc = json!({
        "path": "/v1/preview/tok/vnc.html?autoconnect=1&resize=remote&path=v1%2Fpreview%2Ftok%2F",
        "viewer": "vnc"
    });
    let rewritten = super::preview::relinked("h1", &vnc, None);
    assert_eq!(
        rewritten["path"],
        "/v1/preview/h1/tok/vnc.html?autoconnect=1&resize=remote&path=v1%2Fpreview%2Fh1%2Ftok%2F"
    );
    let stream =
        json!({"path": "/v1/preview/tok/", "watchPath": "/v1/preview/w/", "viewer": "stream"});
    let rewritten = super::preview::relinked("h1", &stream, Some("https://fleet:7799"));
    assert_eq!(rewritten["path"], "/v1/preview/h1/tok/");
    assert_eq!(rewritten["url"], "https://fleet:7799/v1/preview/h1/tok/");
    assert_eq!(rewritten["watchUrl"], "https://fleet:7799/v1/preview/h1/w/");
}

#[test]
fn a_hosts_file_edit_cannot_send_a_hosts_token_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("hosts.json"), &dir.path().join("key")).unwrap();
    store
        .add(NewHost {
            host_id: "h1".into(),
            url: "https://h1.example:7788".into(),
            preview_url: Some("https://h1.example:7789".into()),
            labels: BTreeMap::new(),
            credentials: Credentials {
                token: "secret".into(),
                ..Credentials::default()
            },
        })
        .unwrap();
    for (field, value) in [
        ("url", "unix:///tmp/evil.sock"),
        ("previewUrl", "https://evil:1"),
    ] {
        let mut file: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("hosts.json")).unwrap()).unwrap();
        file["hosts"][0][field] = value.into();
        let record: super::hosts::HostRecord =
            serde_json::from_value(file["hosts"][0].clone()).unwrap();
        assert!(
            store.credentials(&record).is_err(),
            "credentials opened after {field} was changed"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn previews_reach_a_paired_host_without_the_fleets_client_certificate() {
    let host = PairingHost::new("paired").await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("hosts.json"), &dir.path().join("key")).unwrap();
    super::add_host(&store, pairing_options(host.code()))
        .await
        .unwrap();
    let record = store.load().unwrap().remove(0);
    let credentials = store.credentials(&record).unwrap();
    assert!(credentials.cert_pem.is_some());
    let fleet = TestFleet::new(&[NewHost {
        host_id: record.host_id.clone(),
        url: record.url.clone(),
        preview_url: Some(host.url.clone()),
        labels: BTreeMap::new(),
        credentials,
    }])
    .await;
    assert_eq!(fleet.fleet.registry.describe(2)[0]["state"], "active");
    let mut browser = connect(fleet.fleet.clone(), Listener::Browser).await;
    let response = browser
        .send_request(
            Request::get("/v1/preview/paired/tok/")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        *host.previews.lock().unwrap(),
        [false],
        "the preview listener got the fleet's client certificate"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shell_reaches_101_through_the_fleet_and_relays_frames() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("shell.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let service = hyper::service::service_fn(
                    |mut request: Request<hyper::body::Incoming>| async move {
                        if request.uri().path().ends_with("/shell") {
                            let upgrade = hyper::upgrade::on(&mut request);
                            tokio::spawn(async move {
                                let mut io = hyper_util::rt::TokioIo::new(upgrade.await.unwrap());
                                let (mut read, mut write) = tokio::io::split(&mut io);
                                let _ = tokio::io::copy(&mut read, &mut write).await;
                            });
                            return hyper::Response::builder()
                                .status(101)
                                .header("connection", "upgrade")
                                .header("upgrade", crate::terminal::PROTOCOL)
                                .body(Full::new(Bytes::new()));
                        }
                        let body = match request.uri().path() {
                            "/v1/info" => json!({
                                "hostId": "shell", "version": super::health::VERSION, "labels": {},
                                "draining": false, "images": [{"name": "default", "kind": "linux"}]
                            }),
                            "/v1/capacity" => json!({"running": 0, "maxRunning": 1}),
                            _ => json!({"ok": true}),
                        };
                        hyper::Response::builder().body(Full::new(Bytes::from(body.to_string())))
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .with_upgrades()
                    .await;
            });
        }
    });
    let fleet = TestFleet::new(&[NewHost {
        host_id: "shell".into(),
        url: format!("unix://{}", socket.display()),
        preview_url: None,
        labels: BTreeMap::new(),
        credentials: Credentials {
            token: "t".into(),
            ..Credentials::default()
        },
    }])
    .await;
    let (server, mut client) = UnixStream::pair().unwrap();
    crate::listen::serve(
        server,
        fleet.fleet.clone(),
        Listener::Api,
        crate::listen::Limits::default(),
    );
    client
        .write_all(
            format!(
                "POST /v1/sandboxes/shell.s1/shell HTTP/1.1\r\nhost: fleet\r\nauthorization: Bearer {FLEET_TOKEN}\r\nconnection: upgrade\r\nupgrade: {}\r\ncontent-length: 2\r\n\r\n{{}}",
                crate::terminal::PROTOCOL
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        client.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    assert!(
        head.starts_with(b"HTTP/1.1 101"),
        "{}",
        String::from_utf8_lossy(&head)
    );
    client.write_all(b"keys").await.unwrap();
    let mut echoed = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut echoed))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&echoed, b"keys");
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_secrets_says_which_hosts_did_and_did_not() {
    let hung = RawHost::new("hung", Misbehave::Hang, "/v1/secrets/delete");
    let kept = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[hung.new_host("hung"), kept.new_host(None)]).await;
    let (status, _, body) = fleet
        .call("POST", "/v1/secrets/delete", json!({"names": ["API_KEY"]}))
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (503, Some("host_unavailable")),
        "{body}"
    );
    assert_eq!(body["deletedOnHosts"], json!([kept.id]));
    assert_eq!(body["failedHosts"][0]["hostId"], "hung");
    assert_eq!(body["deletedNames"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_image_only_an_unhealthy_host_serves_is_host_unavailable() {
    let lost = RawHost::new("lost", Misbehave::Hang, "/never");
    let kept = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[lost.new_host("lost"), kept.new_host(None)]).await;
    lost.healthy
        .store(false, std::sync::atomic::Ordering::SeqCst);
    fleet.poll().await;
    fleet.poll().await;
    let (status, _, body) = fleet
        .call("POST", "/v1/sandboxes", json!({"image": "special"}))
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (503, Some("host_unavailable")),
        "{body}"
    );
    let (status, _, body) = fleet
        .call("POST", "/v1/sandboxes", json!({"image": "nowhere"}))
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("invalid_request")),
        "{body}"
    );
}

fn assert_fleet_metrics(text: &str, full_id: &str, gone_id: &str) {
    crate::metrics::tests::check_format(text);
    let samples: BTreeMap<&str, &str> = text
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| line.rsplit_once(' ').unwrap())
        .collect();
    for (series, value) in [
        (
            format!("kumobad_fleet_host_state{{host=\"{full_id}\",state=\"active\"}}"),
            "1",
        ),
        (
            format!("kumobad_fleet_host_state{{host=\"{full_id}\",state=\"unhealthy\"}}"),
            "0",
        ),
        (
            format!("kumobad_fleet_host_state{{host=\"{gone_id}\",state=\"unhealthy\"}}"),
            "1",
        ),
        (
            "kumobad_fleet_host_state{host=\"older\",state=\"active\"}".into(),
            "1",
        ),
        (
            format!("kumobad_fleet_host_running{{host=\"{full_id}\"}}"),
            "1",
        ),
        (
            format!("kumobad_fleet_host_max_running{{host=\"{full_id}\"}}"),
            "1",
        ),
        (
            format!("kumobad_fleet_host_draining{{host=\"{full_id}\"}}"),
            "0",
        ),
        ("kumobad_fleet_host_max_running{host=\"older\"}".into(), "4"),
        (
            format!("kumobad_fleet_host_metrics_up{{host=\"{full_id}\"}}"),
            "1",
        ),
        ("kumobad_fleet_host_metrics_up{host=\"older\"}".into(), "0"),
        (
            format!("kumobad_fleet_host_metrics_up{{host=\"{gone_id}\"}}"),
            "0",
        ),
        ("kumobad_fleet_capacity_refusals_total".into(), "1"),
        (format!("kumobad_running{{host=\"{full_id}\"}}"), "1"),
        (
            format!("kumobad_capacity_refusals_total{{host=\"{full_id}\"}}"),
            "2",
        ),
        (
            format!("kumobad_sandboxes_stopped_total{{host=\"{full_id}\",reason=\"crash\"}}"),
            "0",
        ),
        (
            format!("kumobad_boot_seconds_bucket{{host=\"{full_id}\",le=\"+Inf\"}}"),
            "0",
        ),
    ] {
        assert_eq!(
            samples.get(series.as_str()),
            Some(&value),
            "{series} in {text}"
        );
    }
    for series in [
        "kumobad_running{host=\"older\"}".to_string(),
        format!("kumobad_running{{host=\"{gone_id}\"}}"),
        format!("kumobad_fleet_host_running{{host=\"{gone_id}\"}}"),
        format!("kumobad_fleet_host_max_running{{host=\"{gone_id}\"}}"),
    ] {
        assert!(!samples.contains_key(series.as_str()), "{series} in {text}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn fleet_metrics_show_each_host_and_relay_what_the_hosts_report() {
    let full = TestHost::new(1, &[]).await;
    let gone = TestHost::new(1, &[]).await;
    let (socket, _dir) = fake_host(
        Some(json!({
            "hostId": "older", "version": super::health::VERSION,
            "images": [{"name": "default"}], "labels": {}, "draining": false
        })),
        503,
    );
    let older = NewHost {
        host_id: "older".into(),
        url: format!("unix://{}", socket.display()),
        preview_url: None,
        labels: BTreeMap::new(),
        credentials: Credentials {
            token: "t".into(),
            ..Credentials::default()
        },
    };
    let mut fleet = TestFleet::new(&[full.new_host(None), older, gone.new_host(None)]).await;
    gone.stop();
    fleet.poll().await;
    fleet.poll().await;
    let _slot = full
        .runtime
        .reserve(
            &kumoba::SandboxConfig::new(full.daemon.image()),
            Duration::ZERO,
        )
        .await
        .unwrap();
    fleet.poll().await;
    let (status, _, refused) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({"image": "default", "start": true}),
        )
        .await;
    assert_eq!(status, 429, "{refused}");
    let stopped = full
        .service
        .create(serde_json::from_str(STOPPED).unwrap(), false)
        .await
        .unwrap();
    let (status, _, forwarded) = fleet
        .call(
            "POST",
            &format!("/v1/sandboxes/{}.{}/start", full.id, stopped.meta.id),
            Value::Null,
        )
        .await;
    assert_eq!(status, 429, "{forwarded}");

    let mut stranger = connect(fleet.fleet.clone(), Listener::Api).await;
    let unauthorized = Request::get("/metrics")
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(reply(&mut stranger, unauthorized).await.0, 401);
    let (status, _, text) = fleet.call("GET", "/metrics", Value::Null).await;
    assert_eq!(status, 200);
    assert_fleet_metrics(text.as_str().unwrap(), &full.id, &gone.id);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_with_a_broken_metrics_body_is_dropped_and_the_fleet_scrape_still_parses() {
    let good = TestHost::new(1, &[]).await;
    let text = "text/plain; version=0.0.4";
    let mut hosts = vec![good.new_host(None)];
    let mut held = Vec::new();
    for (host_id, content_type, body) in [
        (
            "html",
            "text/html",
            "<html><body>bad gateway</body></html>\n",
        ),
        (
            "injects",
            text,
            "# TYPE kumobad_fleet_host_state gauge\nkumobad_fleet_host_state{host=\"x\",state=\"active\"} 1\n",
        ),
        (
            "truncated",
            text,
            "# TYPE kumobad_running gauge\nkumobad_running 1\nkumobad_runn",
        ),
        (
            "labelled",
            text,
            "# TYPE kumobad_running gauge\nkumobad_running{host=\"spoofed\"} 3\n",
        ),
    ] {
        let (socket, dir) = fake_host_serving(
            Some(json!({
                "hostId": host_id, "version": super::health::VERSION,
                "images": [{"name": "default"}], "labels": {}, "draining": false
            })),
            503,
            Some((content_type, body)),
        );
        held.push(dir);
        hosts.push(NewHost {
            host_id: host_id.into(),
            url: format!("unix://{}", socket.display()),
            preview_url: None,
            labels: BTreeMap::new(),
            credentials: Credentials {
                token: "t".into(),
                ..Credentials::default()
            },
        });
    }
    let mut fleet = TestFleet::new(&hosts).await;
    let (status, _, body) = fleet.call("GET", "/metrics", Value::Null).await;
    assert_eq!(status, 200);
    let body = body.as_str().unwrap().to_string();
    crate::metrics::tests::check_format(&body);
    let good_id = good.id.as_str();
    for (series, present) in [
        (
            format!("kumobad_fleet_host_metrics_up{{host=\"{good_id}\"}} 1"),
            true,
        ),
        (
            "kumobad_fleet_host_metrics_up{host=\"html\"} 0".into(),
            true,
        ),
        (
            "kumobad_fleet_host_metrics_up{host=\"injects\"} 0".into(),
            true,
        ),
        (
            "kumobad_fleet_host_metrics_up{host=\"truncated\"} 0".into(),
            true,
        ),
        (
            "kumobad_fleet_host_metrics_up{host=\"labelled\"} 1".into(),
            true,
        ),
        (
            "kumobad_running{host=\"labelled\",exported_host=\"spoofed\"} 3".into(),
            true,
        ),
        (format!("kumobad_running{{host=\"{good_id}\"}} 0"), true),
        ("kumobad_running{host=\"truncated\"}".into(), false),
        ("bad gateway".into(), false),
        (
            "state=\"active\"} 1\nkumobad_fleet_host_state{host=\"x\"".into(),
            false,
        ),
    ] {
        assert_eq!(body.contains(&series), present, "{series} in {body}");
    }
    assert_eq!(body.matches("# TYPE kumobad_fleet_host_state ").count(), 1);
}

#[test]
fn a_host_change_is_routine_while_it_serves_and_a_warning_when_it_does_not() {
    use super::{health::State, host_level};
    use crate::stderr::Level;
    for (state, level) in [
        (State::Active, Level::Info),
        (State::Draining, Level::Info),
        (State::Unhealthy, Level::Warn),
        (State::Refused, Level::Warn),
    ] {
        assert_eq!(host_level(state), level, "{state:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stopped_sandboxes_move_between_hosts_with_their_labels() {
    let first = TestHost::new(4, &[]).await;
    let second = TestHost::new(4, &[]).await;
    let mut fleet = TestFleet::new(&[first.new_host(None), second.new_host(None)]).await;
    let mut ids = Vec::new();
    for team in ["a", "b"] {
        let created = first
            .service
            .create(
                serde_json::from_value(json!({"image": "default", "labels": {"team": team}}))
                    .unwrap(),
                false,
            )
            .await
            .unwrap();
        ids.push(created.meta.id);
    }
    assert_eq!(first.sandboxes(), 2);

    let request = || {
        Request::get(format!("/v1/sandboxes/{}.{}/export", first.id, ids[0]))
            .header("authorization", format!("Bearer {FLEET_TOKEN}"))
            .body(Full::new(Bytes::new()))
            .unwrap()
    };
    let response = fleet.send(request).await;
    assert_eq!(response.status(), 200);
    let archive = response.into_body().collect().await.unwrap().to_bytes();
    let request = || {
        Request::post(format!("/v1/sandboxes/import?host={}", second.id))
            .header("authorization", format!("Bearer {FLEET_TOKEN}"))
            .body(Full::new(archive.clone()))
            .unwrap()
    };
    let (status, _, copied) = read(fleet.send(request).await).await;
    assert_eq!(status, 200, "{copied}");
    assert!(
        copied["id"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{}.", second.id))
    );
    assert_eq!(copied["labels"], json!({"team": "a"}));
    assert_eq!((first.sandboxes(), second.sandboxes()), (2, 1));

    for id in &ids {
        let moved = super::relocate(
            &fleet.fleet.registry,
            &first.id,
            id,
            None,
            &mut BTreeMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(moved["from"], format!("{}.{id}", first.id));
        assert!(
            moved["to"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{}.", second.id))
        );
    }
    assert_eq!((first.sandboxes(), second.sandboxes()), (0, 3));
    let (status, _, listed) = fleet.call("GET", "/v1/sandboxes", Value::Null).await;
    assert_eq!(status, 200);
    let mut teams: Vec<&str> = listed["sandboxes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|sandbox| sandbox["labels"]["team"].as_str().unwrap())
        .collect();
    teams.sort_unstable();
    assert_eq!(teams, ["a", "a", "b"]);

    let missing = super::relocate(
        &fleet.fleet.registry,
        &first.id,
        &ids[0],
        None,
        &mut BTreeMap::new(),
    )
    .await;
    assert!(missing.unwrap_err().contains("would not export"));
    let onto_itself = super::relocate(
        &fleet.fleet.registry,
        &second.id,
        "anything",
        Some(&second.id),
        &mut BTreeMap::new(),
    )
    .await;
    assert!(onto_itself.unwrap_err().contains("already on"));
}

async fn exported(host: &TestHost, id: &str) -> Vec<u8> {
    let (mut export, _operation, _) = host.service.export(id).await.unwrap();
    let mut bytes = Vec::new();
    while let Some(chunk) = export.next().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    bytes
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_keeps_the_original_when_it_changed_and_finds_a_lost_copy() {
    let first = TestHost::new(4, &[]).await;
    let second = TestHost::new(4, &[]).await;
    let fleet = TestFleet::new(&[first.new_host(None), second.new_host(None)]).await;
    let registry = &fleet.fleet.registry;
    let created = first
        .service
        .create(serde_json::from_str(STOPPED).unwrap(), false)
        .await
        .unwrap();
    let revision = crate::service::transfer::revision(&created.meta);
    let id = created.meta.id;
    let key = format!("disk:{}.{id}@{revision}", first.id);
    let source = registry.host(&first.id).unwrap();
    let destination = registry.host(&second.id).unwrap();
    let archive = exported(&first, &id).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let copy = second
        .service
        .import(&archive[..], Some(key.clone()))
        .await
        .unwrap();
    assert_eq!(
        super::find_copy(std::slice::from_ref(&destination), &source, &id, &key).await,
        Some(format!("{}.{}", second.id, copy.meta.id))
    );
    // A conflict cannot authorize deleting a published destination. Another
    // attempt may already be committing the same receipt.
    let changed = super::settle(&source, &id, 1, &revision, &destination, &json!(copy)).await;
    assert!(changed.unwrap_err().contains("stays on"));
    assert_eq!((first.sandboxes(), second.sandboxes()), (1, 1));

    let moved = super::relocate(registry, &first.id, &id, None, &mut BTreeMap::new())
        .await
        .unwrap();
    assert_eq!(moved["to"], format!("{}.{}", second.id, copy.meta.id));
    assert_eq!((first.sandboxes(), second.sandboxes()), (0, 1));
}

#[test]
fn a_disk_copy_must_preserve_the_idle_hibernation_timer() {
    let legacy = json!({});
    let disabled = json!({"autoHibernateMinutes": 0});
    let enabled = json!({"autoHibernateMinutes": 5});
    assert!(super::same_disk_settings(&legacy, &disabled));
    assert!(super::same_disk_settings(&disabled, &legacy));
    assert!(super::same_disk_settings(&enabled, &enabled));
    assert!(!super::same_disk_settings(&enabled, &legacy));
    assert!(!super::same_disk_settings(&enabled, &disabled));
    assert!(!super::same_disk_settings(
        &enabled,
        &json!({"autoHibernateMinutes": 6})
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disk_move_ignores_memory_receipts_forged_archives_and_other_destinations() {
    let source = TestHost::new(4, &[]).await;
    let old = TestHost::new(4, &[]).await;
    let target = TestHost::new(4, &[]).await;
    let fleet = TestFleet::new(&[
        source.new_host(None),
        old.new_host(None),
        target.new_host(None),
    ])
    .await;
    let registry = &fleet.fleet.registry;
    let original = source
        .service
        .create(serde_json::from_str(STOPPED).unwrap(), false)
        .await
        .unwrap();
    let id = &original.meta.id;
    let from = format!("{}.{id}", source.id);
    let archive = exported(&source, id).await;
    // A failed memory move followed by stop can keep the stopped marker.
    // Neither that receipt nor its old unqualified predecessor may authorize deletion.
    for key in [
        format!("{from}@0"),
        format!(
            "memory:{from}@{}",
            crate::service::transfer::revision(&original.meta)
        ),
    ] {
        old.service.import(&archive[..], Some(key)).await.unwrap();
    }
    let updated = source
        .service
        .update(
            id,
            serde_json::from_value(json!({"labels":{"team":"updated"},"autoStopMinutes":30}))
                .unwrap(),
        )
        .await
        .unwrap()
        .summary;
    let revision = crate::service::transfer::revision(&updated.meta);
    let key = format!("disk:{from}@{revision}");
    let current = exported(&source, id).await;
    old.service
        .import(&current[..], Some(key.clone()))
        .await
        .unwrap();
    let forged = target
        .service
        .import(&archive[..], Some(key))
        .await
        .unwrap();
    let moved = super::relocate(
        registry,
        &source.id,
        id,
        Some(&target.id),
        &mut BTreeMap::new(),
    )
    .await
    .unwrap();
    let (host, local) = super::route::split(moved["to"].as_str().unwrap()).unwrap();
    assert_eq!(host, target.id);
    assert_ne!(local, forged.meta.id);
    assert_eq!(
        target.service.entry(local).await.unwrap().meta().labels["team"],
        "updated"
    );
    assert_eq!(
        (source.sandboxes(), old.sandboxes(), target.sandboxes()),
        (0, 3, 2)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_draining_host_is_emptied_of_stopped_sandboxes_across_the_others() {
    let first = TestHost::new(4, &[]).await;
    let second = TestHost::new(4, &[]).await;
    let third = TestHost::new(4, &[]).await;
    let fleet = TestFleet::new(&[
        first.new_host(None),
        second.new_host(None),
        third.new_host(None),
    ])
    .await;
    for _ in 0..4 {
        first
            .service
            .create(serde_json::from_str(STOPPED).unwrap(), false)
            .await
            .unwrap();
    }
    first
        .service
        .set_drain(crate::service::Drain::On { strict: false });
    fleet.poll().await;
    let (lines, failed) = super::move_stopped_off(&fleet.fleet.registry, &first.id)
        .await
        .unwrap();
    assert!(!failed, "{lines:?}");
    assert_eq!(lines.len(), 4);
    assert_eq!(first.sandboxes(), 0);
    assert_eq!(second.sandboxes() + third.sandboxes(), 4);
    assert!(
        second.sandboxes() > 0 && third.sandboxes() > 0,
        "the moves all went to one host"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_with_no_host_to_take_it_leaves_the_original() {
    let first = TestHost::new(4, &[]).await;
    let second = TestHost::new(4, &[]).await;
    let fleet = TestFleet::new(&[first.new_host(None), second.new_host(None)]).await;
    let created = first
        .service
        .create(serde_json::from_str(STOPPED).unwrap(), false)
        .await
        .unwrap();
    second
        .service
        .set_drain(crate::service::Drain::On { strict: false });
    fleet.poll().await;
    let refused = super::relocate(
        &fleet.fleet.registry,
        &first.id,
        &created.meta.id,
        None,
        &mut BTreeMap::new(),
    )
    .await;
    assert!(refused.is_err());
    let named = super::relocate(
        &fleet.fleet.registry,
        &first.id,
        &created.meta.id,
        Some(&second.id),
        &mut BTreeMap::new(),
    )
    .await;
    assert!(named.unwrap_err().contains("stays on"));
    assert_eq!((first.sandboxes(), second.sandboxes()), (1, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn import_targets_skip_the_source_and_drained_hosts_and_spread_by_room() {
    let first = TestHost::new(4, &[]).await;
    let second = TestHost::new(4, &[]).await;
    let third = TestHost::new(4, &[]).await;
    let fleet = TestFleet::new(&[
        first.new_host(None),
        second.new_host(None),
        third.new_host(None),
    ])
    .await;
    let source = fleet.fleet.registry.host(&first.id).unwrap();
    let ids = |assigned: &BTreeMap<String, u64>| -> Option<Vec<String>> {
        let hosts = fleet.fleet.registry.hosts();
        super::place::import_targets(&hosts, 1, Some(source.as_ref()), assigned, 0)
            .ok()
            .map(|targets| {
                targets
                    .iter()
                    .map(|host| host.record.host_id.clone())
                    .collect()
            })
    };
    let open = ids(&BTreeMap::new()).unwrap();
    assert_eq!(open.len(), 2);
    assert!(!open.contains(&first.id));
    let assigned = BTreeMap::from([(open[0].clone(), 1)]);
    assert_eq!(ids(&assigned).unwrap(), [open[1].clone(), open[0].clone()]);
    let full = BTreeMap::from([(open[0].clone(), u64::MAX >> 2)]);
    assert_eq!(ids(&full).unwrap(), [open[1].clone()]);
    for host in [&second, &third] {
        host.service
            .set_drain(crate::service::Drain::On { strict: false });
    }
    fleet.poll().await;
    assert_eq!(ids(&BTreeMap::new()), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_import_the_fleet_refuses_answers_while_the_body_is_still_coming() {
    let first = TestHost::new(4, &[]).await;
    let mut fleet = TestFleet::new(&[first.new_host(None)]).await;
    first
        .service
        .set_drain(crate::service::Drain::On { strict: false });
    fleet.poll().await;
    for path in [
        format!("/v1/sandboxes/import?host={}", first.id),
        "/v1/sandboxes/import".to_string(),
    ] {
        let request = || {
            Request::post(path.as_str())
                .header("authorization", format!("Bearer {FLEET_TOKEN}"))
                .body(Full::new(Bytes::from(vec![7u8; 8 * 1024 * 1024])))
                .unwrap()
        };
        let (status, _, body) = read(fleet.send(request).await).await;
        assert_eq!(
            (status, body["error"].as_str()),
            (409, Some("draining")),
            "{path}"
        );
        fleet.sender = connect(fleet.fleet.clone(), Listener::Api).await;
    }
    assert_eq!(first.sandboxes(), 0);
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|each| (*each).to_string()).collect()
}

#[test]
fn a_code_file_takes_the_place_of_the_code_argument_and_not_both() {
    let code = super::pairing::encode(&json!({
        "url": "https://h:1", "previewUrl": null, "fingerprint": "ab".repeat(32), "pairingToken": "t"
    }));
    for labels_allowed in [true, false] {
        let options = super::parse_add(
            &strings(&[
                "--code-file",
                "-",
                "--url",
                "https://other:7788",
                "--name",
                "n",
            ]),
            labels_allowed,
        )
        .unwrap();
        assert_eq!(options.code_file, Some(PathBuf::from("-")));
        assert_eq!(options.code, None);
        assert_eq!(options.url.as_deref(), Some("https://other:7788"));
        assert_eq!(options.name.as_deref(), Some("n"));
        for args in [
            [code.as_str(), "--code-file", "-"],
            ["--code-file", "code.txt", code.as_str()],
        ] {
            let error = super::parse_add(&strings(&args), labels_allowed)
                .err()
                .unwrap();
            assert!(error.contains("not both"), "{args:?}: {error}");
        }
        let error = super::parse_add(
            &strings(&["--code-file", "-", "--token-file", "t"]),
            labels_allowed,
        )
        .err()
        .unwrap();
        assert!(error.contains("does not go with a pairing code"), "{error}");
    }
    let options =
        super::parse_add(&strings(&["--code-file", "-", "--label", "a=b"]), true).unwrap();
    assert_eq!(options.labels.get("a").map(String::as_str), Some("b"));
    assert!(super::parse_add(&strings(&["--code-file", "-", "--label", "a=b"]), false).is_err());
    let error = super::parse_add(&strings(&["--code-file"]), true)
        .err()
        .unwrap();
    assert!(error.contains("needs a value"), "{error}");
    for labels_allowed in [true, false] {
        let error = super::parse_add(&strings(&["--code-file", &code]), labels_allowed)
            .err()
            .unwrap();
        assert!(error.contains("--code-file -"), "{error}");
        assert!(!error.contains("kfp1."), "the code was echoed: {error}");
    }
}

#[test]
fn a_code_file_or_stdin_gives_its_text_without_a_bom_or_surrounding_space() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("code");
    std::fs::write(&file, "\u{feff}  kfp1.from-file\r\n").unwrap();
    let options = |path: &std::path::Path| super::AddOptions {
        code_file: Some(path.to_path_buf()),
        ..super::AddOptions::default()
    };
    let read = |path: &std::path::Path, stdin: &str| {
        super::read_code(
            options(path),
            std::io::Cursor::new(stdin.to_string()),
            false,
        )
    };
    let stdin = std::path::Path::new("-");
    let from_stdin = read(stdin, "\u{feff}\nkfp1.from-stdin\n\n").unwrap();
    assert_eq!(from_stdin.code.as_deref(), Some("kfp1.from-stdin"));
    assert_eq!(from_stdin.code_file, None);
    assert_eq!(
        read(&file, "kfp1.ignored").unwrap().code.as_deref(),
        Some("kfp1.from-file")
    );
    assert_eq!(read(stdin, "").unwrap().code.as_deref(), Some(""));
    let missing = read(&dir.path().join("missing"), "").err().unwrap();
    assert!(missing.starts_with("cannot read"), "{missing}");
    let untouched = super::read_code(
        super::AddOptions {
            code: Some("kfp1.argument".into()),
            ..super::AddOptions::default()
        },
        std::io::Cursor::new("kfp1.stdin"),
        false,
    )
    .unwrap();
    assert_eq!(untouched.code.as_deref(), Some("kfp1.argument"));
}

async fn assert_bad_codes_rejected(
    lookup: &impl Fn(&str) -> Option<std::ffi::OsString>,
    hosts: &std::path::Path,
    key: &std::path::Path,
    file: &std::path::Path,
    code: &str,
    host: &PairingHost,
) {
    let stdin = std::io::Cursor::new;
    for bad in ["", "\n", "\u{feff}", "not-a-code\n", "kfp1.!!!\n"] {
        let error = super::add(
            lookup,
            &strings(&["--code-file", "-"]),
            stdin(bad.to_string()),
            false,
        )
        .await
        .unwrap_err();
        assert!(error.contains("not a pairing code"), "{bad:?}: {error}");
    }
    let error = super::add(lookup, &strings(&["kfp1.!!!"]), std::io::empty(), false)
        .await
        .unwrap_err();
    assert!(error.contains("not a pairing code"), "{error}");
    let oversized = format!("{code}{}", " ".repeat(64 * 1024));
    let error = super::add(
        lookup,
        &strings(&["--code-file", "-"]),
        stdin(oversized),
        false,
    )
    .await
    .unwrap_err();
    assert!(error.contains("too large"), "{error}");
    std::fs::write(file, " ".repeat(64 * 1024 + 1)).unwrap();
    let error = super::add(
        lookup,
        &strings(&["--code-file", file.to_str().unwrap()]),
        std::io::empty(),
        false,
    )
    .await
    .unwrap_err();
    assert!(error.contains("too large"), "{error}");
    assert!(!key.exists(), "a bad code created the fleet key");
    assert!(!hosts.exists(), "a bad code created the hosts file");
    let error = super::add(
        lookup,
        &strings(&["--code-file", "-", "--url", "http://127.0.0.1:1"]),
        stdin(code.to_string()),
        false,
    )
    .await
    .unwrap_err();
    assert!(error.contains("https://"), "{error}");
    assert_eq!(
        host.tokens.lock().unwrap().len(),
        1,
        "a refused code was spent"
    );
    assert_eq!(
        Store::open(hosts.to_path_buf(), key)
            .unwrap()
            .load()
            .unwrap(),
        Vec::new()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_code_from_stdin_or_a_file_pairs_and_repairs_as_the_argument_does() {
    let host = PairingHost::new("piped").await;
    let dir = tempfile::tempdir().unwrap();
    let (hosts, key) = (dir.path().join("hosts.json"), dir.path().join("key"));
    let lookup = |name: &str| match name {
        "KUMOBA_FLEET_HOSTS" => Some(hosts.clone().into_os_string()),
        "KUMOBA_FLEET_KEY_FILE" => Some(key.clone().into_os_string()),
        _ => None,
    };
    let store = || Store::open(hosts.clone(), &key).unwrap();
    let stdin = std::io::Cursor::new;

    let code = host.code();
    let file = dir.path().join("code");
    assert_bad_codes_rejected(&lookup, &hosts, &key, &file, &code, &host).await;

    let added = super::add(
        &lookup,
        &strings(&[
            "--code-file",
            "-",
            "--url",
            &host.url,
            "--name",
            "piped-fleet",
            "--label",
            "rack=r1",
        ]),
        stdin(format!("\u{feff}{code}\n")),
        false,
    )
    .await
    .unwrap();
    assert_eq!(added, 0);
    assert!(host.tokens.lock().unwrap().is_empty());
    let record = store().load().unwrap().remove(0);
    assert_eq!(record.host_id, "piped");
    assert_eq!(record.url, host.url);
    assert_eq!(record.labels.get("rack").map(String::as_str), Some("r1"));
    let issued = |record: &super::hosts::HostRecord| super::pairing::Paired {
        host_id: record.host_id.clone(),
        credentials: store().credentials(record).unwrap(),
        not_after_ms: 0,
    };
    assert!(
        issued(&record).describe().contains("CN=piped-fleet "),
        "{}",
        issued(&record).describe()
    );

    let before = store().load().unwrap().remove(0);
    let before_credentials = store().credentials(&before).unwrap();
    for bad in ["", "kfp1.\n"] {
        std::fs::write(&file, bad).unwrap();
        let error = super::repair(
            &lookup,
            &strings(&["piped", "--code-file", file.to_str().unwrap()]),
            std::io::empty(),
            false,
        )
        .await
        .unwrap_err();
        assert!(error.contains("not a pairing code"), "{bad:?}: {error}");
    }
    let unchanged = store().load().unwrap().remove(0);
    assert_eq!(unchanged, before);
    assert_eq!(store().credentials(&unchanged).unwrap(), before_credentials);
    std::fs::write(&file, host.code()).unwrap();
    let repaired = super::repair(
        &lookup,
        &strings(&[
            "piped",
            "--code-file",
            file.to_str().unwrap(),
            "--name",
            "renamed",
        ]),
        std::io::empty(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(repaired, 0);
    assert!(host.tokens.lock().unwrap().is_empty());
    let record = store().load().unwrap().remove(0);
    assert_eq!(record.labels.get("rack").map(String::as_str), Some("r1"));
    let after = store().credentials(&record).unwrap();
    assert_ne!(
        before_credentials.key_pem, after.key_pem,
        "repair kept the old client key"
    );
    assert!(issued(&record).describe().contains("CN=renamed "));
}

const PRUNE: &str = "/v1/sandboxes/prune-stopped";

fn pruned_ids(body: &Value) -> Vec<String> {
    body["sandboxes"]
        .as_array()
        .unwrap_or_else(|| panic!("{body}"))
        .iter()
        .map(|sandbox| sandbox["id"].as_str().unwrap().to_string())
        .collect()
}

fn failed(body: &Value, host_id: &str) -> Value {
    body["failedHosts"]
        .as_array()
        .unwrap_or_else(|| panic!("{body}"))
        .iter()
        .find(|entry| entry["hostId"] == host_id)
        .cloned()
        .unwrap_or_else(|| panic!("{host_id} is not in failedHosts: {body}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fleet_prunes_through_each_hosts_own_prune() {
    let first = TestHost::new(1, &[("zone", "a")]).await;
    let second = TestHost::new(1, &[("zone", "b")]).await;
    let mut fleet = TestFleet::new(&[first.new_host(None), second.new_host(None)]).await;
    let mut ids: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for zone in ["a", "a", "b"] {
        let (status, _, created) = fleet
            .call(
                "POST",
                "/v1/sandboxes",
                json!({"image": "default", "placement": {"zone": zone}}),
            )
            .await;
        assert_eq!(status, 200, "{created}");
        ids.entry(zone)
            .or_default()
            .push(created["id"].as_str().unwrap().to_string());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let on_first = format!("{PRUNE}?olderThanMs=0&dryRun=true&host={}", first.id);
    let (status, _, dry) = fleet.call("POST", &on_first, Value::Null).await;
    assert_eq!(status, 200, "{dry}");
    assert_eq!(dry["dryRun"], true);
    assert_eq!(pruned_ids(&dry), ids["a"]);
    assert_eq!(
        dry["hosts"],
        json!([{"hostId": first.id, "freedBytes": dry["freedBytes"]}])
    );
    assert_eq!((first.sandboxes(), second.sandboxes()), (2, 1));
    let recent = format!("{PRUNE}?olderThanMs=3600000&host={}", first.id);
    let (status, _, kept) = fleet.call("POST", &recent, Value::Null).await;
    assert_eq!(status, 200, "{kept}");
    assert!(pruned_ids(&kept).is_empty(), "{kept}");
    let (status, _, pruned) = fleet
        .call(
            "POST",
            &format!("{PRUNE}?olderThanMs=0&host={}", first.id),
            Value::Null,
        )
        .await;
    assert_eq!(status, 200, "{pruned}");
    assert_eq!(pruned["dryRun"], false);
    assert_eq!(pruned_ids(&pruned), ids["a"]);
    assert_eq!(pruned["freedBytes"], dry["freedBytes"]);
    assert_eq!((first.sandboxes(), second.sandboxes()), (0, 1));
    let (status, _, every) = fleet
        .call("POST", &format!("{PRUNE}?olderThanMs=0"), Value::Null)
        .await;
    assert_eq!(status, 200, "{every}");
    assert_eq!(pruned_ids(&every), ids["b"]);
    let mut reported: Vec<String> = every["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|host| host["hostId"].as_str().unwrap().to_string())
        .collect();
    reported.sort();
    let mut expected = vec![first.id.clone(), second.id.clone()];
    expected.sort();
    assert_eq!(reported, expected);
    assert!(every.get("failedHosts").is_none(), "{every}");
    assert_eq!(second.sandboxes(), 0);
    for (query, why) in [
        (String::new(), "olderThanMs is required"),
        ("?olderThanMs=soon".into(), "olderThanMs is a number"),
        ("?olderThanMs=0&dryRun=maybe".into(), "dryRun is a boolean"),
        (
            "?olderThanMs=0&host=nowhere".into(),
            "the host is in the fleet",
        ),
    ] {
        let (status, _, body) = fleet
            .call("POST", &format!("{PRUNE}{query}"), Value::Null)
            .await;
        assert_eq!(
            (status, body["error"].as_str()),
            (400, Some("invalid_request")),
            "{why}: {body}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disk_full_create_names_the_hosts_to_prune() {
    let short = TestHost::tuned(&[], |config| {
        config.max_running = 8;
        config.min_free_disk_bytes = u64::MAX >> 1;
    })
    .await;
    let mut fleet = TestFleet::new(&[short.new_host(None)]).await;
    let (status, _, body) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({"image": "default", "start": true, "network": {"mode": "blocked"}}),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (507, Some("disk_full")),
        "{body}"
    );
    assert_eq!(body["diskFullHosts"], json!([short.id]));
    let host = body["diskFullHosts"][0].as_str().unwrap();
    let (status, _, pruned) = fleet
        .call(
            "POST",
            &format!("{PRUNE}?olderThanMs=0&host={host}"),
            Value::Null,
        )
        .await;
    assert_eq!(status, 200, "{pruned}");
    assert_eq!(pruned["hosts"][0]["hostId"], short.id);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_host_that_prunes_on_disk_pressure_takes_the_create() {
    let (host, budget) = TestHost::pruning_on_disk_pressure().await;
    let mut fleet = TestFleet::new(&[host.new_host(None)]).await;
    let stopped = json!({"image": "default", "network": {"mode": "blocked"}});
    let (status, _, old) = fleet.call("POST", "/v1/sandboxes", stopped.clone()).await;
    assert_eq!(status, 200, "{old}");
    host.daemon.fill_disk(&budget);
    let (status, _, created) = fleet.call("POST", "/v1/sandboxes", stopped).await;
    assert_eq!(status, 200, "{created}");
    let (status, _, page) = fleet.call("GET", "/v1/events", Value::Null).await;
    assert_eq!(status, 200, "{page}");
    let deleted: Vec<(&Value, &Value)> = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["type"] == "deleted")
        .map(|event| (&event["sandboxId"], &event["reason"]))
        .collect();
    assert_eq!(deleted, [(&old["id"], &json!("disk_pressure"))]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_goes_to_a_host_with_disk_room_before_one_that_would_prune() {
    let (full, budget) = TestHost::pruning_on_disk_pressure().await;
    let roomy = TestHost::new(1, &[]).await;
    full.service
        .create(serde_json::from_str(STOPPED).unwrap(), false)
        .await
        .unwrap();
    full.daemon.fill_disk(&budget);
    let mut fleet = TestFleet::new(&[full.new_host(None), roomy.new_host(None)]).await;
    fleet.poll().await;
    let (status, _, created) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            serde_json::from_str(STOPPED).unwrap(),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    assert!(created["id"].as_str().unwrap().starts_with(&roomy.id));
    assert_eq!(full.sandboxes(), 1);
}

async fn assert_fleet_wide_prune(
    fleet: &mut TestFleet,
    kept: &TestHost,
    gone: &TestHost,
    kept_id: &str,
) {
    let (status, _, body) = tokio::time::timeout(
        Duration::from_secs(5),
        fleet.call("POST", &format!("{PRUNE}?olderThanMs=0"), Value::Null),
    )
    .await
    .expect("a hung host holds the prune past the read timeout");
    assert_eq!(status, 200, "{body}");
    assert_eq!(pruned_ids(&body), [kept_id]);
    assert_eq!(body["hosts"][0]["hostId"], kept.id);
    assert_eq!(body["hosts"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(failed(&body, "hung")["mayHavePruned"], true);
    assert_eq!(failed(&body, "dropped")["mayHavePruned"], true);
    assert_eq!(failed(&body, "late")["mayHavePruned"], true);
    assert_eq!(
        failed(&body, "contrary")["mayHavePruned"],
        true,
        "a host that answered a dry run to a real prune is not trusted"
    );
    assert!(
        failed(&body, "dropped")["message"]
            .as_str()
            .unwrap()
            .contains("GET /v1/events"),
        "{body}"
    );
    assert!(failed(&body, "older").get("mayHavePruned").is_none());
    assert_eq!(failed(&body, "older")["status"], 404);
    assert!(failed(&body, &gone.id).get("mayHavePruned").is_none());
    assert_eq!(kept.sandboxes(), 0);
    let (status, _, body) = tokio::time::timeout(
        Duration::from_secs(5),
        fleet.call(
            "POST",
            &format!("{PRUNE}?olderThanMs=0&dryRun=true"),
            Value::Null,
        ),
    )
    .await
    .unwrap();
    assert_eq!(status, 200, "{body}");
    for host_id in ["hung", "dropped", "late", "contrary"] {
        assert!(
            failed(&body, host_id).get("mayHavePruned").is_none(),
            "a dry run deletes nothing: {body}"
        );
    }
}

async fn assert_single_host_prunes(fleet: &mut TestFleet, late: &RawHost, gone: &TestHost) {
    let (status, _, body) = fleet
        .call(
            "POST",
            &format!("{PRUNE}?olderThanMs=0&host=late"),
            Value::Null,
        )
        .await;
    assert_eq!(
        status, 200,
        "one host's prune waits past the read timeout: {body}"
    );
    assert_eq!(body["freedBytes"], 7);
    let targets = late.targets.lock().unwrap().clone();
    assert_eq!(
        targets.last().map(String::as_str),
        Some("/v1/sandboxes/prune-stopped?olderThanMs=0")
    );
    assert!(
        targets.iter().all(|target| !target.contains("host=")),
        "the fleet forwarded its host parameter: {targets:?}"
    );
    let (status, _, body) = fleet
        .call(
            "POST",
            &format!("{PRUNE}?olderThanMs=0&host=dropped"),
            Value::Null,
        )
        .await;
    assert_eq!(
        (
            status,
            body["error"].as_str(),
            body["mayHavePruned"].as_bool()
        ),
        (503, Some("host_unavailable"), Some(true)),
        "{body}"
    );
    assert!(
        body["message"].as_str().unwrap().contains("GET /v1/events"),
        "{body}"
    );
    let (status, _, body) = fleet
        .call(
            "POST",
            &format!("{PRUNE}?olderThanMs=0&dryRun=true&host=contrary"),
            Value::Null,
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (503, Some("host_unavailable")),
        "{body}"
    );
    assert!(body.get("mayHavePruned").is_none(), "{body}");
    fleet.poll().await;
    fleet.poll().await;
    assert_eq!(
        fleet
            .fleet
            .registry
            .host(&gone.id)
            .unwrap()
            .state(fleet.fleet.unhealthy_after),
        super::health::State::Unhealthy
    );
    let (status, _, body) = fleet
        .call(
            "POST",
            &format!("{PRUNE}?olderThanMs=0&host={}", gone.id),
            Value::Null,
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (503, Some("host_unavailable")),
        "{body}"
    );
    assert!(body.get("mayHavePruned").is_none(), "{body}");
    let (status, _, body) = fleet
        .call(
            "POST",
            &format!("{PRUNE}?olderThanMs=0&host=older"),
            Value::Null,
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (404, Some("not_found")),
        "an older host's own answer is relayed: {body}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pruning_every_host_reports_the_hosts_that_did_not() {
    let hung = RawHost::new("hung", Misbehave::Hang, PRUNE);
    let dropped = RawHost::new("dropped", Misbehave::ReadAndDrop, PRUNE);
    let late = RawHost::new("late", Misbehave::Late, PRUNE);
    let contrary = RawHost::new("contrary", Misbehave::Contrary, PRUNE);
    let (older_socket, _older_dir) = fake_host(
        Some(json!({
            "hostId": "older", "version": super::health::VERSION,
            "images": [{"name": "default"}], "labels": {}, "draining": false
        })),
        503,
    );
    let older = NewHost {
        host_id: "older".into(),
        url: format!("unix://{}", older_socket.display()),
        preview_url: None,
        labels: BTreeMap::new(),
        credentials: Credentials {
            token: "t".into(),
            ..Credentials::default()
        },
    };
    let kept = TestHost::new(1, &[("zone", "k")]).await;
    let gone = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[
        hung.new_host("hung"),
        dropped.new_host("dropped"),
        late.new_host("late"),
        contrary.new_host("contrary"),
        older,
        kept.new_host(None),
        gone.new_host(None),
    ])
    .await;
    gone.stop();
    let (status, _, kept_id) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({"image": "default", "placement": {"zone": "k"}}),
        )
        .await;
    assert_eq!(status, 200, "{kept_id}");
    assert_fleet_wide_prune(&mut fleet, &kept, &gone, kept_id["id"].as_str().unwrap()).await;
    assert_single_host_prunes(&mut fleet, &late, &gone).await;
    let mut lost = TestFleet::new(&[dropped.new_host("dropped")]).await;
    let (status, _, body) = lost
        .call("POST", &format!("{PRUNE}?olderThanMs=0"), Value::Null)
        .await;
    assert_eq!(status, 503, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("may have pruned"),
        "{body}"
    );
    let mut lone = TestFleet::new(&[gone.new_host(None)]).await;
    let (status, _, body) = lone
        .call("POST", &format!("{PRUNE}?olderThanMs=0"), Value::Null)
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (503, Some("host_unavailable")),
        "no host pruned: {body}"
    );
    assert!(failed(&body, &gone.id)["message"].is_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_network_update_through_the_fleet_drops_the_secrets_it_no_longer_reaches() {
    let host = TestHost::with_secrets().await;
    let mut fleet = TestFleet::new(&[host.new_host(None)]).await;
    let (status, _, created) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({"image": "default", "network": {"mode": "allowlist", "hosts": ["api.example.com", "other.example"]}}),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let secret = |name: &str, host: &str, env: &str| json!({"name": name, "value": format!("{name}-secret-value"), "hosts": [host], "envVars": [env]});
    let (status, _, mounted) = fleet
        .call(
            "PUT",
            &format!("/v1/sandboxes/{id}/secrets"),
            json!({"secrets": [
                secret("api", "api.example.com", "API_TOKEN"),
                secret("other", "other.example", "OTHER_TOKEN"),
            ]}),
        )
        .await;
    assert_eq!(status, 200, "{mounted}");
    let narrower = json!({"mode": "allowlist", "hosts": ["other.example"]});
    let (status, _, refused) = fleet
        .call(
            "PATCH",
            &format!("/v1/sandboxes/{id}"),
            json!({"network": narrower}),
        )
        .await;
    assert_eq!(
        (status, refused["error"].as_str()),
        (400, Some("invalid_request")),
        "{refused}"
    );
    let (status, _, updated) = fleet
        .call(
            "PATCH",
            &format!("/v1/sandboxes/{id}"),
            json!({"network": narrower, "dropUnreachableSecrets": true}),
        )
        .await;
    assert_eq!(status, 200, "{updated}");
    assert_eq!(updated["id"], id);
    assert_eq!(updated["network"], narrower);
    assert_eq!(updated["droppedSecrets"], json!(["api"]));
    assert!(!updated.to_string().contains("secret-value"));
    let (status, _, page) = fleet.call("GET", "/v1/events", Value::Null).await;
    assert_eq!(status, 200, "{page}");
    let dropped: Vec<&Value> = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["type"] == "secrets_dropped")
        .collect();
    assert_eq!(dropped.len(), 1, "{page}");
    assert_eq!(dropped[0]["secrets"], json!(["api"]));
    assert!(!page.to_string().contains("secret-value"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_network_change_through_the_fleet_is_in_its_events_and_the_summary() {
    let host = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[host.new_host(None)]).await;
    let (status, _, created) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({"image": "default", "labels": {"team": "a"}, "network": {"mode": "open"}}),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    assert!(created.get("networkChangedAtMs").is_none(), "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let path = format!("/v1/sandboxes/{id}");
    let (status, _, updated) = fleet
        .call(
            "PATCH",
            &path,
            json!({"network": {"mode": "allowlist", "hosts": ["api.example.com"]}}),
        )
        .await;
    assert_eq!(status, 200, "{updated}");
    let (status, _, page) = fleet.call("GET", "/v1/events", Value::Null).await;
    assert_eq!(status, 200, "{page}");
    let changes: Vec<&Value> = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["type"] == "network_changed")
        .collect();
    assert_eq!(changes.len(), 1, "{page}");
    let at = changes[0]["atMs"].as_u64().unwrap();
    assert_eq!(
        *changes[0],
        json!({
            "type": "network_changed",
            "sandboxId": id,
            "labels": {"team": "a"},
            "atMs": at,
            "previousMode": "open",
            "mode": "allowlist",
            "revoked": false,
        })
    );
    assert_eq!(updated["networkChangedAtMs"], at);
    let (status, _, summary) = fleet.call("GET", &path, Value::Null).await;
    assert_eq!(status, 200, "{summary}");
    assert_eq!(summary["networkChangedAtMs"], at);
    let (status, _, listed) = fleet.call("GET", "/v1/sandboxes", Value::Null).await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(listed["sandboxes"][0]["networkChangedAtMs"], at);
}

#[tokio::test]
async fn a_fleet_cannot_proxy_private_memory_requests_or_turn_a_failed_remote_fork_into_a_local_one()
 {
    let source = TestHost::new(1, &[]).await;
    let mut fleet = TestFleet::new(&[source.new_host(None)]).await;
    for endpoint in ["probe", "send", "receive", "commit"] {
        let path = format!("/internal/memory/{endpoint}");
        assert_eq!(fleet.call("POST", &path, json!({})).await.0, 404);
    }
    let (_, _, parent) = fleet
        .call("POST", "/v1/sandboxes", json!({"image":"default"}))
        .await;
    let path = format!("/v1/sandboxes/{}/fork", parent["id"].as_str().unwrap());
    for body in [json!({}), json!({"host":"auto"}), json!({"host":"other"})] {
        let (status, _, answer) = fleet.call("POST", &path, body).await;
        assert_eq!(status, 409, "{answer}");
        assert_eq!(answer["reason"], "not_started");
    }
    assert_eq!(
        fleet
            .call("POST", &path, json!({"count":0,"host":"auto"}))
            .await
            .0,
        400
    );
    assert_eq!(source.sandboxes(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_placement_checks_the_whole_fork_and_a_move_can_wait_for_a_slot() {
    let source = TestHost::new(1, &[]).await;
    let destination = TestHost::within(2, &[], Some(768)).await;
    let fleet = TestFleet::new(&[source.new_host(None), destination.new_host(None)]).await;
    let registry = &fleet.fleet.registry;
    let from = registry.host(&source.id).unwrap();
    let to = registry.host(&destination.id).unwrap();
    let mut plan = super::transfer::Plan {
        registry,
        after: 1,
        source: &from,
        sandbox: "id",
        summary: &json!({"memoryMib":512}),
        fork: Some(serde_json::from_value(json!({"count":2})).unwrap()),
    };
    assert_eq!(plan.check(&to).unwrap_err().status(), 429);
    plan.fork.as_mut().unwrap().count = 1;
    plan.check(&to).unwrap();
    let _held = hold(&destination, 1);
    fleet.poll().await;
    assert_eq!(plan.check(&to).unwrap_err().status(), 429);
    plan.fork = None;
    plan.check(&to).unwrap();
    let large = json!({"memoryMib":1024});
    plan.summary = &large;
    assert_eq!(plan.check(&to).unwrap_err().code(), "exceeds_host_memory");
    destination
        .service
        .set_drain(crate::service::Drain::On { strict: false });
    fleet.poll().await;
    assert_eq!(plan.check(&to).unwrap_err().code(), "draining");
}

#[tokio::test(flavor = "multi_thread")]
async fn fleet_places_and_moves_routed_sandboxes_only_on_compatible_hosts() {
    let plain_host = TestHost::new(2, &[]).await;
    let route_host_1 = TestHost::with_proxy_policy(
        br#"{"proxies":[{"url":"http://proxy1.corp.example:3128","allowByName":["stg.example.com","*.stg.example.com"]}]}"#,
    )
    .await;
    let route_host_2 = TestHost::with_proxy_policy(
        br#"{"proxies":[{"url":"http://proxy1.corp.example:3128","allowByName":["stg.example.com","*.stg.example.com"]}]}"#,
    )
    .await;

    let mut fleet = TestFleet::new(&[
        plain_host.new_host(None),
        route_host_1.new_host(None),
        route_host_2.new_host(None),
    ])
    .await;

    // 1. Disallowed proxy refuses with 422 proxy_not_allowed naming incompatible hosts
    let (status, _, refused) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({
                "image": "default",
                "egressRoutes": [{
                    "name": "unknown",
                    "hosts": ["stg.example.com"],
                    "action": "proxy",
                    "proxy": "http://unknown.corp.example:3128"
                }]
            }),
        )
        .await;
    assert_eq!(status, 422, "{refused}");
    assert_eq!(refused["error"], "proxy_not_allowed");
    let message = refused["message"].as_str().unwrap_or("");
    assert!(message.contains(&plain_host.id), "{message}");

    // 2. Allowed proxy with Basic credentials places on a route-capable host (never plain_host)
    let (status, _, created) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({
                "image": "default",
                "egressRoutes": [{
                    "name": "stg1",
                    "hosts": ["stg.example.com"],
                    "action": "proxy",
                    "proxy": "http://proxy1.corp.example:3128",
                    "auth": { "type": "basic", "username": "stg1", "password": "secret-move-password" }
                }]
            }),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    let full_id = created["id"].as_str().unwrap().to_string();
    let (placed_host, sandbox_id) = super::route::split(&full_id).unwrap();
    assert_ne!(placed_host, plain_host.id);
    assert_eq!(created["egressRouteCredentials"], "loaded");
    assert!(!created.to_string().contains("secret-move-password"));

    // 3. Moving a stopped routed sandbox with credentials succeeds onto the other route-capable host
    //    (skipping plain_host) and arrives with persisted routes and egressRouteCredentials = "missing"
    let moved = super::relocate(
        &fleet.fleet.registry,
        placed_host,
        sandbox_id,
        None,
        &mut BTreeMap::new(),
    )
    .await
    .unwrap();
    let dest_id = moved["to"].as_str().unwrap();
    let (dest_host, _) = super::route::split(dest_id).unwrap();
    assert_ne!(dest_host, plain_host.id);
    assert_ne!(dest_host, placed_host);
    let (status, _, fetched) = fleet
        .call("GET", &format!("/v1/sandboxes/{dest_id}"), Value::Null)
        .await;
    assert_eq!(status, 200, "{fetched}");
    assert_eq!(fetched["egressRoutes"].as_array().unwrap().len(), 1);
    assert_eq!(fetched["egressRouteCredentials"], "missing");
}

#[test]
fn same_disk_settings_compares_persisted_routes_and_ignores_runtime_credential_status() {
    let source = json!({
        "image": "default",
        "cpu": 2,
        "memoryMib": 4096,
        "network": { "mode": "open", "hosts": [] },
        "egressRoutes": [{
            "name": "stg1",
            "hosts": ["stg.example.com"],
            "action": "proxy",
            "proxy": "http://proxy1.corp.example:3128",
            "auth": { "type": "basic", "username": "stg1", "passwordRequired": true }
        }],
        "egressRouteCredentials": "loaded",
        "labels": {},
        "autoStopMinutes": 15,
        "autoDeleteMinutes": null
    });
    let mut moved = source.clone();
    moved["egressRouteCredentials"] = json!("missing");
    assert!(super::same_disk_settings(&source, &moved));

    let mut dropped_routes = moved.clone();
    dropped_routes
        .as_object_mut()
        .unwrap()
        .remove("egressRoutes");
    assert!(!super::same_disk_settings(&source, &dropped_routes));
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn fleet_routes_checkpoint_creates_and_replicates_checkpoints_between_hosts() {
    async fn checkpoint_host(max_running: usize) -> TestHost {
        let daemon = Daemon::with_checkpoint_guest();
        let runtime = daemon
            .runtime_tuned(Duration::from_secs(30), |config| {
                config.max_running = max_running;
                config.stop_timeout = Duration::from_millis(50);
                config.disk_mode = Some(kumoba::DiskMode::Layer);
            })
            .await;
        let service = daemon
            .service_with(runtime.clone(), BTreeMap::new(), crate::service::Drain::Off)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("api.sock");
        let serving = serve_api_on(&socket, &service, Listener::SecureApi);
        TestHost {
            id: service.info().host_id,
            daemon,
            runtime,
            service,
            socket,
            serving,
            _dir: dir,
        }
    }

    let h1 = checkpoint_host(2).await;
    let h2 = checkpoint_host(4).await;
    let mut fleet = TestFleet::new(&[h1.new_host(None), h2.new_host(None)]).await;

    // Create and start a sandbox directly on h1 (via placement or direct service) and capture checkpoint through fleet.
    let created_on_h1 = h1
        .service
        .create(
            serde_json::from_value(json!({
                "image": "default",
                "cpu": 1,
                "memoryMib": 512,
                "start": false
            }))
            .unwrap(),
            false,
        )
        .await
        .unwrap();
    h1.service.start(&created_on_h1.meta.id).await.unwrap();
    let full_source = super::route::join(&h1.id, &created_on_h1.meta.id);

    let (status, _, ckpt) = fleet
        .call(
            "POST",
            "/v1/checkpoints",
            json!({"sandboxId": full_source, "name": "fleet-snap"}),
        )
        .await;
    assert_eq!(status, 200, "{ckpt}");
    let ckpt_id = ckpt["id"].as_str().unwrap().to_string();
    assert_eq!(ckpt["hosts"], json!([h1.id]));

    // Even though h2 has more free slots (4 vs 1), fleet MUST route checkpoint create to h1!
    let (status, _, cloned) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({"checkpoint": "fleet-snap", "start": true}),
        )
        .await;
    assert_eq!(status, 200, "{cloned}");
    let cloned_id = cloned["id"].as_str().unwrap().to_string();
    assert_eq!(super::route::split(&cloned_id).unwrap().0, h1.id);

    // Reset through fleet preserves host-tagged id.
    let (status, _, reset_reply) = fleet
        .call(
            "POST",
            &format!("/v1/sandboxes/{cloned_id}/reset"),
            json!({}),
        )
        .await;
    assert_eq!(status, 200, "{reset_reply}");
    assert_eq!(reset_reply["id"], cloned_id);
    assert_eq!(reset_reply["state"], "started");

    // Export from h1 works through fleet.
    let export_path = format!("/v1/checkpoints/{ckpt_id}/export");
    let export_resp = fleet
        .send(|| {
            Request::builder()
                .method("GET")
                .uri(&export_path)
                .header("authorization", format!("Bearer {FLEET_TOKEN}"))
                .body(Full::new(Bytes::new()))
                .unwrap()
        })
        .await;
    assert_eq!(export_resp.status().as_u16(), 200);
    let archive = export_resp.into_body().collect().await.unwrap().to_bytes();

    // Public API-token-only import through fleet MUST be refused with 403.
    let import_path = format!("/v1/checkpoints/import?host={}", h2.id);
    let import_resp = fleet
        .send(|| {
            Request::builder()
                .method("POST")
                .uri(&import_path)
                .header("authorization", format!("Bearer {FLEET_TOKEN}"))
                .header("content-type", crate::http::CHECKPOINT_ARCHIVE_TYPE)
                .body(Full::new(archive.clone()))
                .unwrap()
        })
        .await;
    assert_eq!(import_resp.status().as_u16(), 403);

    // Authorized import over SecureApi with transfer token + KUMOBA_FLEET_TRANSFER_DIR
    // peeks the archive header, validates uniqueness, and forwards to h2.
    {
        use std::os::unix::fs::PermissionsExt;
        let _env_guard = crate::http::transfer::TEST_ENV_LOCK.lock().await;
        let td = tempfile::tempdir().unwrap();
        let fleet_token_path = td.path().join("fleet-transfer-token");
        let host_dir = td.path().join("host-tokens");
        std::fs::create_dir_all(&host_dir).unwrap();
        let transfer_secret = "fleet-checkpoint-transfer-secret-0123456789abcdef";
        std::fs::write(&fleet_token_path, transfer_secret).unwrap();
        std::fs::set_permissions(&fleet_token_path, std::fs::Permissions::from_mode(0o600))
            .unwrap();
        let host_token_path = host_dir.join(&h2.id);
        std::fs::write(&host_token_path, transfer_secret).unwrap();
        std::fs::set_permissions(&host_token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        // SAFETY: serialized by TEST_ENV_LOCK and restored before dropping guard.
        unsafe {
            std::env::set_var("KUMOBAD_TRANSFER_TOKEN_FILE", &fleet_token_path);
            std::env::set_var("KUMOBA_FLEET_TRANSFER_DIR", &host_dir);
        }
        let mut secure_sender = connect(fleet.fleet.clone(), Listener::SecureApi).await;
        let req = Request::builder()
            .method("POST")
            .uri(&import_path)
            .header("authorization", format!("Bearer {FLEET_TOKEN}"))
            .header(crate::http::transfer::TOKEN, transfer_secret)
            .header("content-type", crate::http::CHECKPOINT_ARCHIVE_TYPE)
            .body(Full::new(archive.clone()))
            .unwrap();
        let resp = secure_sender.send_request(req).await.unwrap();
        let status = resp.status().as_u16();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        // SAFETY: restoring test env vars while holding TEST_ENV_LOCK.
        unsafe {
            std::env::remove_var("KUMOBAD_TRANSFER_TOKEN_FILE");
            std::env::remove_var("KUMOBA_FLEET_TRANSFER_DIR");
        }
        assert_ne!(
            status,
            403,
            "authorized fleet import must not be rejected with 403: {}",
            String::from_utf8_lossy(&body)
        );
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        }
    }

    // Creating a second checkpoint with the same name through the fleet is rejected with 409.
    let created_on_h2 = h2
        .service
        .create(
            serde_json::from_value(json!({
                "image": "default",
                "cpu": 1,
                "memoryMib": 512,
                "start": false
            }))
            .unwrap(),
            false,
        )
        .await
        .unwrap();
    h2.service.start(&created_on_h2.meta.id).await.unwrap();
    let full_h2_source = super::route::join(&h2.id, &created_on_h2.meta.id);
    let (status, _, dup_err) = fleet
        .call(
            "POST",
            "/v1/checkpoints",
            json!({"sandboxId": full_h2_source, "name": "fleet-snap"}),
        )
        .await;
    assert_eq!(status, 409, "{dup_err}");
    assert_eq!(dup_err["reason"], "checkpoint_name_exists");

    // If two hosts independently create distinct checkpoints with the same name ("same"),
    // fleet GET, create-from-checkpoint, and DELETE by name MUST all return 409
    // `ambiguous_checkpoint_name` and leave BOTH checkpoints intact.
    let c1 = h1
        .service
        .create_checkpoint(crate::model::CreateCheckpointRequest {
            sandbox_id: created_on_h1.meta.id.clone(),
            name: Some("same".into()),
            labels: BTreeMap::new(),
        })
        .await
        .unwrap();
    let c2 = h2
        .service
        .create_checkpoint(crate::model::CreateCheckpointRequest {
            sandbox_id: created_on_h2.meta.id.clone(),
            name: Some("same".into()),
            labels: BTreeMap::new(),
        })
        .await
        .unwrap();
    assert_ne!(c1.id, c2.id);
    fleet.poll().await;

    let (status, _, ambig_get) = fleet.call("GET", "/v1/checkpoints/same", Value::Null).await;
    assert_eq!(status, 409, "{ambig_get}");
    assert_eq!(ambig_get["reason"], "ambiguous_checkpoint_name");

    let (status, _, ambig_create) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({"checkpoint": "same", "start": false}),
        )
        .await;
    assert_eq!(status, 409, "{ambig_create}");
    assert_eq!(ambig_create["reason"], "ambiguous_checkpoint_name");

    let (status, _, ambig_del) = fleet
        .call("DELETE", "/v1/checkpoints/same", Value::Null)
        .await;
    assert_eq!(status, 409, "{ambig_del}");
    assert_eq!(ambig_del["reason"], "ambiguous_checkpoint_name");

    // Both checkpoints still exist; deleting by UUID removes only c1 and leaves c2 intact.
    assert!(h1.service.get_checkpoint(&c1.id).is_ok());
    assert!(h2.service.get_checkpoint(&c2.id).is_ok());
    let (status, _, del_c1) = fleet
        .call("DELETE", &format!("/v1/checkpoints/{}", c1.id), Value::Null)
        .await;
    assert_eq!(status, 200, "{del_c1}");
    assert_eq!(del_c1["deleted"], true);
    assert_eq!(del_c1["deletedHosts"], json!([h1.id]));
    assert!(h1.service.get_checkpoint(&c1.id).is_err());
    assert!(h2.service.get_checkpoint(&c2.id).is_ok());
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn fleet_port_proxy_and_wildcard_preview_route_headers_cookies_and_websockets() {
    use hyper::{Response, body::Incoming};
    use hyper_util::rt::TokioIo;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let host = TestHost::with_guest(2).await;
    let mut fleet = TestFleet::new(&[host.new_host(None)]).await;
    let send_on = |fleet: Arc<Fleet>, listener: Listener, req: Request<Full<Bytes>>| async move {
        let mut sender = connect(fleet, listener).await;
        sender.send_request(req).await.unwrap()
    };
    *fleet.fleet.preview_wildcard_domain.write().unwrap() = Some("preview.example.com".into());

    // Create a started sandbox with network.mode = blocked on the fleet.
    let (status, _, created) = fleet
        .call(
            "POST",
            "/v1/sandboxes",
            json!({
                "image": "default",
                "network": { "mode": "blocked" },
                "start": true
            }),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    let full_id = created["id"].as_str().unwrap().to_string();
    let (host_id, sandbox_id) = super::route::split(&full_id).unwrap();
    assert_eq!(host_id, host.id);

    // Attach a real HTTP/1.1 + WebSocket server to the sandbox's port 9001.
    let port_sock = host.daemon.last_boot().join("port-9001.sock");
    let _ = std::fs::remove_file(&port_sock);
    let listener = UnixListener::bind(&port_sock).unwrap();
    let _guest = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(|mut req: Request<Incoming>| async move {
                    if req.headers().contains_key(hyper::header::UPGRADE) {
                        let upgrade = hyper::upgrade::on(&mut req);
                        tokio::spawn(async move {
                            let Ok(upgraded) = upgrade.await else {
                                return;
                            };
                            let mut io = TokioIo::new(upgraded);
                            let mut buf = [0u8; 32];
                            while let Ok(n) = io.read(&mut buf).await {
                                if n == 0 || io.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        });
                        return Ok::<_, hyper::Error>(
                            Response::builder()
                                .status(101)
                                .header("connection", "Upgrade")
                                .header("upgrade", "websocket")
                                .header("sec-websocket-accept", "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
                                .body(Full::new(Bytes::new()))
                                .unwrap(),
                        );
                    }
                    let mut headers = serde_json::Map::new();
                    for (name, val) in req.headers() {
                        headers
                            .insert(name.as_str().to_string(), json!(val.to_str().unwrap_or("")));
                    }
                    let uri = req.uri().to_string();
                    let body = req
                        .into_body()
                        .collect()
                        .await
                        .map(http_body_util::Collected::to_bytes)
                        .unwrap_or_default();
                    let mut resp = Response::builder()
                        .status(201)
                        .header("content-type", "application/json")
                        .header("etag", "\"fleet-v1\"")
                        .header("x-guest-id", "port-9001")
                        .body(Full::new(Bytes::from(
                            json!({
                                "uri": uri,
                                "headers": headers,
                                "body": String::from_utf8_lossy(&body),
                            })
                            .to_string(),
                        )))
                        .unwrap();
                    resp.headers_mut().append(
                        hyper::header::SET_COOKIE,
                        hyper::header::HeaderValue::from_static("s1=a; Path=/"),
                    );
                    resp.headers_mut().append(
                        hyper::header::SET_COOKIE,
                        hyper::header::HeaderValue::from_static("s2=b; Path=/"),
                    );
                    Ok(resp)
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .with_upgrades()
                    .await;
            });
        }
    });

    // 1. POST /v1/sandboxes/{hostId}.{sandboxId}/preview returns token, relinked proxyPath, wildcardUrl, bootstrapUrl
    let (status, _, exposed) = fleet
        .call(
            "POST",
            &format!("/v1/sandboxes/{full_id}/preview"),
            json!({"port": 9001, "ttlSeconds": 300}),
        )
        .await;
    assert_eq!(status, 200, "{exposed}");
    let token = exposed["token"].as_str().unwrap().to_string();
    assert_eq!(
        exposed["proxyPath"],
        format!("/v1/sandboxes/{full_id}/ports/9001/proxy/")
    );
    assert_eq!(
        exposed["wildcardUrl"],
        format!("https://9001-{sandbox_id}.{host_id}.preview.example.com:7799/")
    );
    assert_eq!(
        exposed["bootstrapUrl"],
        format!(
            "https://9001-{sandbox_id}.{host_id}.preview.example.com:7799/_kumoba/auth?token={token}"
        )
    );

    // 2. Fleet API port proxy with Bearer auth + X-Kumoba-Forwarded-Authorization
    let req = Request::builder()
        .method("POST")
        .uri(format!(
            "/v1/sandboxes/{full_id}/ports/9001/proxy/api/run?x=1"
        ))
        .header(
            hyper::header::AUTHORIZATION,
            format!("Bearer {FLEET_TOKEN}"),
        )
        .header("x-kumoba-forwarded-authorization", "Bearer guest-fleet-jwt")
        .header("cookie", "app_cookie=hello")
        .header("x-csrf-token", "csrf-fleet")
        .body(Full::new(Bytes::from_static(b"payload")))
        .unwrap();
    let resp = send_on(fleet.fleet.clone(), Listener::Api, req).await;
    assert_eq!(resp.status(), 201);
    assert_eq!(resp.headers().get("etag").unwrap(), "\"fleet-v1\"");
    assert_eq!(resp.headers().get("x-guest-id").unwrap(), "port-9001");
    assert_eq!(resp.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(
        resp.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    let cookies: Vec<&str> = resp
        .headers()
        .get_all(hyper::header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(cookies, vec!["s1=a; Path=/", "s2=b; Path=/"]);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["uri"], "/api/run?x=1");
    assert_eq!(body["body"], "payload");
    assert_eq!(body["headers"]["authorization"], "Bearer guest-fleet-jwt");
    assert_eq!(body["headers"]["cookie"], "app_cookie=hello");
    assert_eq!(body["headers"]["x-csrf-token"], "csrf-fleet");
    assert!(
        body["headers"]
            .get("x-kumoba-forwarded-authorization")
            .is_none()
    );

    // 3. Fleet API port proxy with X-Kumoba-Preview-Token (NO fleet bearer token! guest Authorization preserved)
    let req = Request::builder()
        .method("GET")
        .uri(format!("/v1/sandboxes/{full_id}/ports/9001/proxy/me"))
        .header("x-kumoba-preview-token", &token)
        .header(hyper::header::AUTHORIZATION, "Token direct-guest")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let resp = send_on(fleet.fleet.clone(), Listener::Api, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["uri"], "/me");
    assert_eq!(body["headers"]["authorization"], "Token direct-guest");
    assert!(body["headers"].get("x-kumoba-preview-token").is_none());

    // 4. Forged X-Kumoba-Preview-Token on fleet MUST be rejected with 403 (fleet must NOT inject host bearer token!)
    let forged = Request::builder()
        .method("GET")
        .uri(format!("/v1/sandboxes/{full_id}/ports/9001/proxy/me"))
        .header("x-kumoba-preview-token", "forged.token")
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(
        send_on(fleet.fleet.clone(), Listener::Api, forged)
            .await
            .status(),
        403
    );

    // 5. WebSocket upgrade through fleet API port proxy
    let (server, mut client) = UnixStream::pair().unwrap();
    crate::listen::serve(
        server,
        fleet.fleet.clone(),
        Listener::Api,
        crate::listen::Limits::default(),
    );
    client
        .write_all(
            format!(
                "GET /v1/sandboxes/{full_id}/ports/9001/proxy/ws HTTP/1.1\r\nhost: fleet\r\nx-kumoba-preview-token: {token}\r\nconnection: upgrade\r\nupgrade: websocket\r\nsec-websocket-version: 13\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        client.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    assert!(
        head.starts_with(b"HTTP/1.1 101"),
        "{}",
        String::from_utf8_lossy(&head)
    );
    client.write_all(b"fleet-ws").await.unwrap();
    let mut echoed = [0u8; 8];
    client.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"fleet-ws");

    // 6. Fleet wildcard subdomain bootstrap cookie + root-relative request + cross-sandbox rejection
    let wild_host = format!("9001-{sandbox_id}.{host_id}.preview.example.com");
    let boot_req = Request::builder()
        .method("GET")
        .uri(format!("/_kumoba/auth?token={token}&next=/spa"))
        .header(hyper::header::HOST, &wild_host)
        .body(Full::new(Bytes::new()))
        .unwrap();
    let boot_resp = send_on(fleet.fleet.clone(), Listener::Browser, boot_req).await;
    assert_eq!(boot_resp.status(), 302);
    assert_eq!(boot_resp.headers().get("location").unwrap(), "/spa");
    let set_cookie = boot_resp
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    assert!(!set_cookie.to_ascii_lowercase().contains("domain="));

    let spa_req = Request::builder()
        .method("GET")
        .uri("/api/dashboard")
        .header(hyper::header::HOST, &wild_host)
        .header(
            hyper::header::COOKIE,
            format!("kumoba_preview={token}; app=1"),
        )
        .body(Full::new(Bytes::new()))
        .unwrap();
    let spa_resp = send_on(fleet.fleet.clone(), Listener::Browser, spa_req).await;
    assert_eq!(spa_resp.status(), 201);
    let body: Value =
        serde_json::from_slice(&spa_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["uri"], "/api/dashboard");
    assert_eq!(body["headers"]["cookie"], "app=1");

    // Cross-sandbox isolation on fleet wildcard host
    let wrong_host = format!("5005-{sandbox_id}.{host_id}.preview.example.com");
    let wrong_req = Request::builder()
        .method("GET")
        .uri("/")
        .header(hyper::header::HOST, &wrong_host)
        .header(hyper::header::COOKIE, format!("kumoba_preview={token}"))
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(
        send_on(fleet.fleet.clone(), Listener::Browser, wrong_req)
            .await
            .status(),
        403
    );

    // 7. Regression checks: dual-credential strip, unsigned fleet bootstrap rejection, open redirect
    //    defense, X-Forwarded-Host/Proto preservation, //path preservation, /healthz routing, and
    //    double-slash API route 404 (no panic).
    let dual_req = Request::builder()
        .method("GET")
        .uri(format!(
            "/v1/sandboxes/{full_id}/ports/9001/proxy//double/a"
        ))
        .header(hyper::header::HOST, "api.fleet.example.com")
        .header("x-kumoba-preview-token", &token)
        .header(
            hyper::header::AUTHORIZATION,
            format!("Bearer {FLEET_TOKEN}"),
        )
        .body(Full::new(Bytes::new()))
        .unwrap();
    let dual_resp = send_on(fleet.fleet.clone(), Listener::Api, dual_req).await;
    assert_eq!(dual_resp.status(), 201);
    let body: Value =
        serde_json::from_slice(&dual_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(body["headers"].get("authorization").is_none());
    assert_eq!(body["headers"]["x-forwarded-host"], "api.fleet.example.com");
    assert_eq!(body["uri"], "//double/a");

    // Forged token on fleet /_kumoba/auth MUST be rejected with 403 and set NO cookie
    let forged_boot = Request::builder()
        .method("GET")
        .uri("/_kumoba/auth?token=eyJzYW5kYm94SWQiOiJ4In0.AAAA")
        .header(hyper::header::HOST, &wild_host)
        .body(Full::new(Bytes::new()))
        .unwrap();
    let forged_resp = send_on(fleet.fleet.clone(), Listener::Browser, forged_boot).await;
    assert_eq!(forged_resp.status(), 403);
    assert!(
        forged_resp
            .headers()
            .get(hyper::header::SET_COOKIE)
            .is_none()
    );

    // Open redirect via ?_kumoba_token= on fleet wildcard is collapsed to /
    let open_redir = Request::builder()
        .method("GET")
        .uri(format!("//evil.example/x?_kumoba_token={token}"))
        .header(hyper::header::HOST, &wild_host)
        .body(Full::new(Bytes::new()))
        .unwrap();
    let redir_resp = send_on(fleet.fleet.clone(), Listener::Browser, open_redir).await;
    assert_eq!(redir_resp.status(), 302);
    assert_eq!(
        redir_resp.headers().get(hyper::header::LOCATION).unwrap(),
        "/"
    );

    // /healthz on fleet wildcard requires auth (does not return kumobad's /healthz)
    let wild_health = Request::builder()
        .method("GET")
        .uri("/healthz")
        .header(hyper::header::HOST, &wild_host)
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(
        send_on(fleet.fleet.clone(), Listener::Browser, wild_health)
            .await
            .status(),
        403
    );

    // Double-slash API port-proxy path returns 404 (no panic)
    let double_slash = Request::builder()
        .method("GET")
        .uri(format!("//v1/sandboxes/{full_id}/ports/9001/proxy"))
        .header(
            hyper::header::AUTHORIZATION,
            format!("Bearer {FLEET_TOKEN}"),
        )
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(
        send_on(fleet.fleet.clone(), Listener::Api, double_slash)
            .await
            .status(),
        404
    );

    // Fleet wildcard preserves //double/a path and X-Forwarded-Host
    let wild_double = Request::builder()
        .method("GET")
        .uri("//double/a")
        .header(hyper::header::HOST, &wild_host)
        .header("x-kumoba-preview-token", &token)
        .body(Full::new(Bytes::new()))
        .unwrap();
    let wild_double_resp = send_on(fleet.fleet.clone(), Listener::Browser, wild_double).await;
    assert_eq!(wild_double_resp.status(), 201);
    let body: Value = serde_json::from_slice(
        &wild_double_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(body["uri"], "//double/a");
    assert_eq!(body["headers"]["x-forwarded-host"], wild_host);
}
