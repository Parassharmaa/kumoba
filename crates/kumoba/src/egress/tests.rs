use super::*;
use crate::Error;
use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    path::Path,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UnixStream},
    task::JoinSet,
    time::{Instant, timeout},
};

struct TestDns(&'static str);

impl TestDns {
    fn new(host: &'static str, answer: Option<Vec<Ipv4Addr>>) -> Self {
        TEST_DNS.lock().unwrap().insert(host.to_string(), answer);
        TEST_DNS_CHANGED.notify_all();
        Self(host)
    }
}

impl Drop for TestDns {
    fn drop(&mut self) {
        TEST_DNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(self.0);
        TEST_DNS_CHANGED.notify_all();
    }
}

#[tokio::test]
async fn stalled_lookups_hold_only_their_own_sandbox_slots() {
    let public: Ipv4Addr = "93.184.216.34".parse().unwrap();
    let stalled_dns = TestDns::new("stalled.slots.example", None);
    let _answer_dns = TestDns::new("answer.slots.example", Some(vec![public]));
    let stalled = EgressEndpoint::new("stalled.slots.example", 443).unwrap();
    let answer = EgressEndpoint::new("answer.slots.example", 443).unwrap();
    let busy = Egress::default();
    let mut stuck = Vec::new();
    for _ in 0..DNS_LOOKUPS {
        let (busy, stalled) = (busy.clone(), stalled.clone());
        stuck.push(tokio::spawn(async move { lookup(&stalled, &busy).await }));
    }
    timeout(Duration::from_secs(2), async {
        while busy.lookups.available_permits() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    let other = timeout(Duration::from_secs(1), lookup(&answer, &Egress::default()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(other, vec![SocketAddrV4::new(public, 443)]);

    let queued = {
        let (busy, answer) = (busy.clone(), answer.clone());
        tokio::spawn(async move { lookup(&answer, &busy).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!queued.is_finished());

    drop(stalled_dns);
    for task in stuck {
        assert!(task.await.unwrap().is_err());
    }
    let queued = timeout(Duration::from_secs(1), queued)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(queued, vec![SocketAddrV4::new(public, 443)]);
}

async fn sockets() -> (UnixStream, UnixStream, TcpStream, TcpStream) {
    let (client, proxy) = UnixStream::pair().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (server, _) = listener.accept().await.unwrap();
    (client, proxy, remote, server)
}

fn dial_target(index: u8) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, index), 443)
}

type DialAttempt = Pin<Box<dyn Future<Output = io::Result<(u8, Duration)>> + Send>>;

fn dial_script(script: &'static [(u8, Option<u64>, bool)]) -> impl Fn(SocketAddrV4) -> DialAttempt {
    let started = Instant::now();
    move |address| {
        let index = address.ip().octets()[3];
        let (_, delay, connects) = *script
            .iter()
            .find(|(candidate, _, _)| *candidate == index)
            .unwrap();
        Box::pin(async move {
            let Some(delay) = delay else {
                return std::future::pending().await;
            };
            tokio::time::sleep(Duration::from_millis(delay)).await;
            if connects {
                Ok((index, started.elapsed()))
            } else {
                Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    format!("refused {index}"),
                ))
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn dial_falls_back_when_the_first_address_never_answers() {
    let script = &[(1, None, false), (2, Some(10), true)];
    let (index, elapsed) = dial(vec![dial_target(1), dial_target(2)], dial_script(script))
        .await
        .unwrap();
    assert_eq!(index, 2);
    assert_eq!(elapsed, CONNECT_STAGGER + Duration::from_millis(10));

    let script = &[(1, None, false), (2, None, false), (3, Some(0), true)];
    let (index, elapsed) = dial(
        vec![dial_target(1), dial_target(2), dial_target(3)],
        dial_script(script),
    )
    .await
    .unwrap();
    assert_eq!(index, 3);
    assert_eq!(elapsed, CONNECT_STAGGER * 2);
}

#[tokio::test(start_paused = true)]
async fn dial_takes_the_first_address_to_connect_and_staggers_the_rest() {
    let script = &[(1, Some(200), true), (2, Some(0), true)];
    let (index, elapsed) = dial(vec![dial_target(1), dial_target(2)], dial_script(script))
        .await
        .unwrap();
    assert_eq!(index, 1);
    assert_eq!(elapsed, Duration::from_millis(200));

    let script = &[(1, Some(400), true), (2, Some(300), true)];
    let (index, elapsed) = dial(vec![dial_target(1), dial_target(2)], dial_script(script))
        .await
        .unwrap();
    assert_eq!(index, 1);
    assert_eq!(elapsed, Duration::from_millis(400));

    let script = &[(1, Some(400), true), (2, Some(100), true)];
    let (index, elapsed) = dial(vec![dial_target(1), dial_target(2)], dial_script(script))
        .await
        .unwrap();
    assert_eq!(index, 2);
    assert_eq!(elapsed, CONNECT_STAGGER + Duration::from_millis(100));
}

#[tokio::test(start_paused = true)]
async fn dial_moves_on_at_once_when_an_address_refuses() {
    let script = &[
        (1, Some(20), false),
        (2, Some(30), false),
        (3, Some(5), true),
    ];
    let (index, elapsed) = dial(
        vec![dial_target(1), dial_target(2), dial_target(3)],
        dial_script(script),
    )
    .await
    .unwrap();
    assert_eq!(index, 3);
    assert_eq!(elapsed, Duration::from_millis(55));

    let script = &[(1, Some(400), false), (2, None, false), (3, Some(0), true)];
    let (index, elapsed) = dial(
        vec![dial_target(1), dial_target(2), dial_target(3)],
        dial_script(script),
    )
    .await
    .unwrap();
    assert_eq!(index, 3);
    assert_eq!(elapsed, Duration::from_millis(400));
}

#[tokio::test(start_paused = true)]
async fn dial_reports_the_last_failure_or_the_setup_timeout() {
    let script = &[(1, Some(0), false), (2, Some(0), false)];
    let error = dial(vec![dial_target(1), dial_target(2)], dial_script(script))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    assert_eq!(error.to_string(), "refused 2");

    let script = &[(1, None, false), (2, Some(100), false)];
    let started = Instant::now();
    let error = dial(vec![dial_target(1), dial_target(2)], dial_script(script))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(started.elapsed(), SETUP_TIMEOUT);

    let error = dial(Vec::new(), dial_script(script)).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

#[tokio::test]
async fn dial_connects_real_sockets_past_a_refusing_address() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let live = match listener.local_addr().unwrap() {
        SocketAddr::V4(address) => address,
        SocketAddr::V6(_) => unreachable!(),
    };
    let closed = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        match probe.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            SocketAddr::V6(_) => unreachable!(),
        }
    };
    let stream = dial(vec![closed, live], TcpStream::connect::<SocketAddrV4>)
        .await
        .unwrap();
    assert_eq!(stream.peer_addr().unwrap(), SocketAddr::V4(live));
}

#[tokio::test]
async fn aborted_web_client_releases_tunnel_without_waiting_for_remote_fin() {
    let (mut client, proxy, remote, mut server) = sockets().await;
    let task = tokio::spawn(relay(proxy, remote, ClientLifetime::Web));
    client.write_all(b"request").await.unwrap();
    let mut request = [0; 7];
    server.read_exact(&mut request).await.unwrap();
    client.shutdown().await.unwrap();
    timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
}

#[tokio::test]
async fn allowlist_tunnels_preserve_half_close_responses() {
    let (mut client, proxy, remote, mut server) = sockets().await;
    let task = tokio::spawn(relay(proxy, remote, ClientLifetime::HalfClose));
    client.write_all(b"request").await.unwrap();
    client.shutdown().await.unwrap();
    let mut request = Vec::new();
    server.read_to_end(&mut request).await.unwrap();
    assert_eq!(request, b"request");
    server
        .write_all(b"response after half-close")
        .await
        .unwrap();
    server.shutdown().await.unwrap();
    let mut response = Vec::new();
    client.read_to_end(&mut response).await.unwrap();
    assert_eq!(response, b"response after half-close");
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn web_remote_eof_drains_all_response_bytes() {
    let (mut client, proxy, remote, mut server) = sockets().await;
    let task = tokio::spawn(relay(proxy, remote, ClientLifetime::Web));
    let payload = vec![42; 256 * 1024];
    let expected = payload.clone();
    let writer = tokio::spawn(async move {
        server.write_all(&payload).await.unwrap();
        server.shutdown().await.unwrap();
    });
    let mut response = Vec::new();
    timeout(Duration::from_secs(2), client.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response, expected);
    writer.await.unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn busy_broker_queues_instead_of_dropping_new_connections() {
    use crate::secret_https::{Authority, Inspection};
    use crate::secrets::{LiveBindings, SecretSession};
    let endpoint = EgressEndpoint::new("test.example", 443).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut authority = Authority::new().unwrap();
    authority.route_test_endpoint(endpoint.clone(), listener.local_addr().unwrap());
    let servers = tokio::spawn(async move {
        let mut clients = Vec::new();
        loop {
            clients.push(listener.accept().await.unwrap().0);
        }
    });
    let store = crate::SecretStore::new();
    let secret = store
        .create(
            "broker-secret",
            crate::SecretValue::new("broker-secret-value").unwrap(),
            HttpConnectPolicy::new([endpoint.clone()]).unwrap(),
        )
        .unwrap();
    let inspection = Inspection::new(
        Arc::new(authority),
        SecretSession::new(
            store,
            LiveBindings::new([("BROKER_TOKEN".to_string(), secret.id)].into()),
        ),
    );
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("broker.sock");
    let mut broker = Broker::bind(
        &path,
        HttpConnectPolicy::new([endpoint]).unwrap(),
        Some(inspection),
        None,
        Arc::default(),
    )
    .await
    .unwrap();
    let mut admitted = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        let mut client = UnixStream::connect(&path).await.unwrap();
        client
            .write_all(b"CONNECT test.example:443 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut response = [0; 39];
        timeout(Duration::from_secs(1), client.read_exact(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&response, b"HTTP/1.1 200 Connection Established\r\n\r\n");
        admitted.push(client);
    }
    let mut queued = UnixStream::connect(&path).await.unwrap();
    queued
        .write_all(b"CONNECT denied.example:443 HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_millis(50), queued.read(&mut [0]))
            .await
            .is_err()
    );
    drop(admitted.pop());
    let mut reply = String::new();
    timeout(Duration::from_secs(1), queued.read_to_string(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert!(reply.starts_with("HTTP/1.1 403"));
    broker.shutdown().await.unwrap();
    servers.abort();
}

#[test]
fn policy_is_canonical_and_validated_on_load() {
    let endpoint = EgressEndpoint::new("Registry.NPMJS.org.", 443).unwrap();
    assert_eq!(endpoint.host, "registry.npmjs.org");
    let policy = HttpConnectPolicy::new([endpoint.clone(), endpoint]).unwrap();
    assert_eq!(policy.endpoints.len(), 1);
    assert!(policy.allows(&EgressEndpoint::new("registry.npmjs.org", 443).unwrap()));
    assert!(!policy.allows(&EgressEndpoint::new("evil.registry.npmjs.org", 443).unwrap()));
    assert!(!policy.allows(&EgressEndpoint::new("registry.npmjs.org", 80).unwrap()));
    for host in [
        "",
        "*",
        "*.example.org",
        "127.0.0.1",
        "2130706433",
        "0x08080808",
        "0177.1",
        "0x7f.0.0.1",
        "0x5d.0x.0x.0x1",
        "0x.0x.0x.0x",
        "0X5d.0x.0.1",
        "[::1]",
        "a..b",
        "-a.com",
        "a-.com",
        "a_b.com",
        "é.com",
        "a.com..",
        "a.com/path",
    ] {
        assert!(EgressEndpoint::new(host, 443).is_err(), "{host}");
    }
    assert!(EgressEndpoint::new("example.org", 0).is_err());
    assert!(
        serde_json::from_str::<HttpConnectPolicy>(
            r#"{"endpoints":[{"host":"127.0.0.1","port":443}]}"#
        )
        .is_err()
    );
    assert!(serde_json::from_str::<HttpConnectPolicy>(r#"{"endpoints":[]}"#).is_err());
    let restored: HttpConnectPolicy =
        serde_json::from_str(r#"{"endpoints":[{"host":"Registry.NPMJS.org.","port":443}]}"#)
            .unwrap();
    assert_eq!(restored, policy);

    let wildcard = HttpConnectPolicy::with_domains(
        [EgressEndpoint::new("pypi.org", 443).unwrap()],
        ["GitHub.com.".to_string()],
    )
    .unwrap();
    assert!(wildcard.allows(&EgressEndpoint::new("api.github.com", 443).unwrap()));
    assert!(wildcard.allows(&EgressEndpoint::new("raw.githubusercontent.github.com", 80).unwrap()));
    assert!(!wildcard.allows(&EgressEndpoint::new("github.com", 443).unwrap()));
    assert!(!wildcard.allows(&EgressEndpoint::new("evilgithub.com", 443).unwrap()));
    assert!(!wildcard.allows(&EgressEndpoint::new("api.github.com", 8443).unwrap()));
    assert!(wildcard.allows(&EgressEndpoint::new("pypi.org", 443).unwrap()));
    let serialized = serde_json::to_string(&wildcard).unwrap();
    assert!(serialized.contains(r#""domains":["github.com"]"#));
    assert_eq!(
        serde_json::from_str::<HttpConnectPolicy>(&serialized).unwrap(),
        wildcard
    );
    assert!(HttpConnectPolicy::with_domains([], ["*.github.com".to_string()]).is_err());
}

#[test]
fn connect_parser_rejects_ambiguous_and_body_requests() {
    for request in [
        "CONNECT Example.org:443 HTTP/1.1\r\nHost: example.org:443\r\n\r\n",
        "CONNECT example.org:443 HTTP/1.0\r\n\r\n",
        "CONNECT example.org:443 HTTP/1.0\r\nHost: example.org:443\r\n\r\n",
    ] {
        assert_eq!(
            parse_headers(request.as_bytes()).unwrap(),
            Target::Name(EgressEndpoint::new("example.org", 443).unwrap()),
            "{request}"
        );
    }
    for request in [
        "GET https://example.org HTTP/1.1\r\n\r\n",
        "CONNECT example.org:443 HTTP/2.0\r\n\r\n",
        "CONNECT example.org:443\r\n\r\n",
        "CONNECT example.org:443 HTTP/1.1\r\nHost: other.org:443\r\n\r\n",
        "CONNECT example.org:443 HTTP/1.1\r\nHost: example.org:443\r\nHost: example.org:443\r\n\r\n",
        "CONNECT example.org:443 HTTP/1.1\r\nContent-Length: 0\r\n\r\n",
        "CONNECT example.org:443 HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
        "CONNECT example.org:443 HTTP/1.1\r\n Fold: value\r\n\r\n",
        "CONNECT example.org:443 HTTP/1.1\r\nBad : value\r\n\r\n",
        "CONNECT example.org:443@other.org HTTP/1.1\r\n\r\n",
        "CONNECT 2130706433:443 HTTP/1.1\r\n\r\n",
        "CONNECT 0x7f.1:443 HTTP/1.1\r\n\r\n",
        "CONNECT 0x5d.0x.0x.0x1:443 HTTP/1.1\r\n\r\n",
        "CONNECT 0177.0.0.1:443 HTTP/1.1\r\n\r\n",
        "CONNECT 127.1:443 HTTP/1.1\r\n\r\n",
        "CONNECT 127.0.0.1.:443 HTTP/1.1\r\n\r\n",
        "CONNECT [127.0.0.1]:443 HTTP/1.1\r\n\r\n",
        "CONNECT ::1:443 HTTP/1.1\r\n\r\n",
        "CONNECT [::1]443 HTTP/1.1\r\n\r\n",
        "CONNECT [::1] HTTP/1.1\r\n\r\n",
        "CONNECT [fe80::1%25eth0]:443 HTTP/1.1\r\n\r\n",
        "CONNECT [fe80::1%eth0]:443 HTTP/1.1\r\n\r\n",
        "CONNECT 10.0.0.1:0 HTTP/1.1\r\n\r\n",
        "CONNECT 10.0.0.1:+443 HTTP/1.1\r\n\r\n",
        "CONNECT 10.0.0.1:443 HTTP/1.1\r\nHost: 10.0.0.2:443\r\n\r\n",
        "CONNECT example.org:443 HTTP/1.1\nX: y\r\n\r\n",
    ] {
        assert!(parse_headers(request.as_bytes()).is_err(), "{request}");
    }
    for (request, expected) in [
        ("CONNECT 127.0.0.1:443 HTTP/1.1\r\n\r\n", "127.0.0.1:443"),
        (
            "CONNECT 10.20.1.5:7999 HTTP/1.1\r\nHost: 10.20.1.5:7999\r\n\r\n",
            "10.20.1.5:7999",
        ),
        (
            "CONNECT [2001:db8::1]:443 HTTP/1.1\r\n\r\n",
            "[2001:db8::1]:443",
        ),
        (
            "CONNECT [::ffff:a9fe:a9fe]:80 HTTP/1.1\r\n\r\n",
            "169.254.169.254:80",
        ),
        (
            "CONNECT [::FFFF:93.184.216.34]:443 HTTP/1.1\r\nHost: 93.184.216.34:443\r\n\r\n",
            "93.184.216.34:443",
        ),
    ] {
        assert_eq!(
            parse_headers(request.as_bytes()).unwrap(),
            Target::Address(expected.parse().unwrap()),
            "{request}"
        );
    }
}

#[test]
fn special_and_local_addresses_fail_before_any_dial() {
    for address in [
        "0.0.0.0",
        "10.255.255.255",
        "100.64.0.0",
        "100.127.255.255",
        "127.0.0.1",
        "169.254.169.254",
        "172.16.0.0",
        "172.31.255.255",
        "192.0.0.9",
        "192.0.2.1",
        "192.31.196.1",
        "192.52.193.1",
        "192.88.99.1",
        "192.168.1.1",
        "192.175.48.1",
        "198.18.0.0",
        "198.19.255.255",
        "198.51.100.1",
        "203.0.113.1",
        "224.0.0.1",
        "255.255.255.255",
    ] {
        assert!(
            !address::public_v4(u32::from(address.parse::<Ipv4Addr>().unwrap())),
            "{address}"
        );
    }
    let public: Ipv4Addr = "93.184.216.34".parse().unwrap();
    assert!(address::public_v4(u32::from(public)));
    assert!(
        checked_addresses(
            vec![public, Ipv4Addr::LOCALHOST],
            &BTreeSet::new(),
            443,
            "example.com",
            &EgressConfig::default()
        )
        .is_err()
    );
    let direct = EgressConfig::default();
    let check = |candidates: Vec<Ipv4Addr>, local: BTreeSet<IpAddr>| {
        checked_addresses(candidates, &local, 443, "example.com", &direct)
    };
    assert!(check(vec![public], BTreeSet::from([IpAddr::V4(public)])).is_err());
    assert_eq!(
        check(vec![public, public], BTreeSet::new()).unwrap(),
        vec![SocketAddrV4::new(public, 443)]
    );
    assert!(check(vec![public; 65], BTreeSet::new()).is_err());
    assert!(check(vec![], BTreeSet::new()).is_err());
}

#[test]
fn checked_addresses_keep_resolver_order_without_duplicates() {
    let ips: Vec<Ipv4Addr> = [
        "93.184.216.34",
        "8.8.8.8",
        "93.184.216.34",
        "1.1.1.1",
        "8.8.8.8",
    ]
    .iter()
    .map(|ip| ip.parse().unwrap())
    .collect();
    let checked = checked_addresses(
        ips,
        &BTreeSet::new(),
        443,
        "example.com",
        &EgressConfig::default(),
    )
    .unwrap();
    assert_eq!(
        checked,
        ["93.184.216.34", "8.8.8.8", "1.1.1.1"]
            .iter()
            .map(|ip| SocketAddrV4::new(ip.parse().unwrap(), 443))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn broker_denies_unlisted_and_private_destinations() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("egress.sock");
    let policy = HttpConnectPolicy::new([EgressEndpoint::new("localhost", 443).unwrap()]).unwrap();
    let mut broker = Broker::bind(&path, policy, None, None, Arc::default())
        .await
        .unwrap();
    for (request, expected) in [
        (
            "CONNECT denied.invalid:443 HTTP/1.1\r\n\r\n",
            "HTTP/1.1 403",
        ),
        ("CONNECT localhost:443 HTTP/1.1\r\n\r\n", "HTTP/1.1 403"),
        ("GET / HTTP/1.1\r\n\r\n", "HTTP/1.1 405"),
    ] {
        let mut client = UnixStream::connect(&path).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        timeout(Duration::from_secs(6), client.read_to_string(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert!(reply.starts_with(expected), "{reply}");
    }
    broker.shutdown().await.unwrap();
}

#[tokio::test]
async fn unanswered_lookups_fail_within_one_setup_timeout_and_log_as_failed() {
    let silent_dns = TestDns::new("silent.slots.example", None);
    let records = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink: AccessSink = {
        let records = records.clone();
        Arc::new(move |record| records.lock().unwrap().push(record))
    };
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("egress.sock");
    let policy =
        HttpConnectPolicy::new([EgressEndpoint::new("silent.slots.example", 443).unwrap()])
            .unwrap();
    let mut broker = Broker::bind(&path, policy, None, Some(sink), Arc::default())
        .await
        .unwrap();
    let started = Instant::now();
    let mut clients = JoinSet::new();
    for _ in 0..=DNS_LOOKUPS {
        let path = path.clone();
        clients.spawn(async move {
            let mut client = UnixStream::connect(&path).await.unwrap();
            client
                .write_all(b"CONNECT silent.slots.example:443 HTTP/1.1\r\n\r\n")
                .await
                .unwrap();
            let mut reply = String::new();
            client.read_to_string(&mut reply).await.unwrap();
            (reply, started.elapsed())
        });
    }
    while let Some(result) = clients.join_next().await {
        let (reply, elapsed) = result.unwrap();
        assert!(reply.starts_with("HTTP/1.1 502"), "{reply}");
        assert!(
            elapsed >= SETUP_TIMEOUT && elapsed < SETUP_TIMEOUT + Duration::from_secs(2),
            "{elapsed:?}"
        );
    }
    broker.shutdown().await.unwrap();
    drop(silent_dns);
    let records = records.lock().unwrap();
    assert_eq!(records.len(), DNS_LOOKUPS + 1);
    assert!(
        records
            .iter()
            .all(|record| record.decision == AccessDecision::Failed
                && record.host == "silent.slots.example")
    );
}

#[tokio::test]
async fn broker_records_denied_and_tunnelled_connections_with_byte_counts() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 5];
        socket.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"hello");
        socket.write_all(b"world!!").await.unwrap();
    });
    let records = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink: AccessSink = {
        let records = records.clone();
        Arc::new(move |record| records.lock().unwrap().push(record))
    };
    let endpoint = EgressEndpoint::new("tunnel.example", address.port()).unwrap();
    let other = EgressEndpoint::new("other.example", 443).unwrap();
    let mut authority = crate::secret_https::Authority::new().unwrap();
    authority.route_test_endpoint(endpoint.clone(), address);
    let store = crate::SecretStore::new();
    let secret = store
        .create(
            "other-secret",
            crate::SecretValue::new("other-secret-value").unwrap(),
            HttpConnectPolicy::new([other.clone()]).unwrap(),
        )
        .unwrap();
    let inspection = crate::secret_https::Inspection::new(
        Arc::new(authority),
        crate::secrets::SecretSession::new(
            store,
            crate::secrets::LiveBindings::new([("OTHER".to_string(), secret.id)].into()),
        ),
    );
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("egress.sock");
    let policy = HttpConnectPolicy::new([endpoint, other]).unwrap();
    let mut broker = Broker::bind(&path, policy, Some(inspection), Some(sink), Arc::default())
        .await
        .unwrap();

    let mut denied = UnixStream::connect(&path).await.unwrap();
    denied
        .write_all(b"CONNECT denied.invalid:443 HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let mut reply = String::new();
    denied.read_to_string(&mut reply).await.unwrap();
    assert!(reply.starts_with("HTTP/1.1 403"));

    let mut client = UnixStream::connect(&path).await.unwrap();
    client
        .write_all(
            format!(
                "CONNECT tunnel.example:{} HTTP/1.1\r\n\r\nhello",
                address.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut established = [0u8; 39];
    client.read_exact(&mut established).await.unwrap();
    assert!(established.starts_with(b"HTTP/1.1 200"));
    let mut body = Vec::new();
    client.read_to_end(&mut body).await.unwrap();
    assert_eq!(body, b"world!!");
    drop(client);
    upstream.await.unwrap();
    timeout(Duration::from_secs(5), async {
        while records.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    broker.shutdown().await.unwrap();

    let records = records.lock().unwrap();
    assert_eq!(records[0].host, "denied.invalid");
    assert_eq!(records[0].decision, AccessDecision::Denied);
    assert_eq!((records[0].bytes_in, records[0].bytes_out), (0, 0));
    assert_eq!(records[1].host, "tunnel.example");
    assert_eq!(records[1].decision, AccessDecision::Allowed);
    assert_eq!(records[1].bytes_out, 5);
    assert_eq!(records[1].bytes_in, 7);
    assert!(records[1].completed >= records[1].started);
}

#[test]
#[allow(clippy::too_many_lines)]
fn egress_config_parses_allowlists_and_proxy_urls() {
    let config = EgressConfig::parse(
        "gitlab.corp.example, 10.20.0.0/16,192.168.7.9",
        Some("http://user:p%40ss@proxy.corp.example:8080"),
        ".corp.example, intranet.local",
    )
    .unwrap();
    let web = PrivatePorts::Web;
    assert_eq!(
        config.private_allow,
        [
            PrivateAllow::Host {
                pattern: "gitlab.corp.example".into(),
                ports: web
            },
            PrivateAllow::Cidr {
                network: "10.20.0.0".parse().unwrap(),
                prefix: 16,
                ports: web
            },
            PrivateAllow::Cidr {
                network: "192.168.7.9".parse().unwrap(),
                prefix: 32,
                ports: web
            },
        ]
    );
    let ported = EgressConfig::parse(
        "10.20.0.1/16:5432, git.corp.example:7999, 10.30.0.0/16:*, [fd00:1::/32], [fd00:2::/32]:8443, [fd00:3::1]:*, [::ffff:10.0.0.0/104]",
        None,
        "",
    )
    .unwrap();
    assert_eq!(
        ported.private_allow,
        [
            PrivateAllow::Cidr {
                network: "10.20.0.0".parse().unwrap(),
                prefix: 16,
                ports: PrivatePorts::One(5432)
            },
            PrivateAllow::Host {
                pattern: "git.corp.example".into(),
                ports: PrivatePorts::One(7999)
            },
            PrivateAllow::Cidr {
                network: "10.30.0.0".parse().unwrap(),
                prefix: 16,
                ports: PrivatePorts::Any
            },
            PrivateAllow::Cidr {
                network: "fd00:1::".parse().unwrap(),
                prefix: 32,
                ports: web
            },
            PrivateAllow::Cidr {
                network: "fd00:2::".parse().unwrap(),
                prefix: 32,
                ports: PrivatePorts::One(8443)
            },
            PrivateAllow::Cidr {
                network: "fd00:3::1".parse().unwrap(),
                prefix: 128,
                ports: PrivatePorts::Any
            },
            PrivateAllow::Cidr {
                network: "10.0.0.0".parse().unwrap(),
                prefix: 8,
                ports: web
            },
        ]
    );
    for bad in [
        "10.0.0.0/33",
        "fd00::/129",
        "10.0.0.0/",
        "10.0.0.0/+8",
        "[10.0.0.1]:80",
        "[fd00::1]80",
        "host.example:0",
        "host.example:+80",
        "host.example:",
        "host.example:**",
        "fe80::1%eth0",
        ":*",
        "*.corp.example",
        "0x5d.0x.0x.0x1",
    ] {
        assert!(EgressConfig::parse(bad, None, "").is_err(), "{bad}");
    }
    for unbracketed in [
        "2600:1f18:abcd::10:5432",
        "2600:1f18:abcd::/56",
        "fd00::/8",
        "::/0",
        "::1",
        "::ffff:10.0.0.0/104",
    ] {
        let Err(Error::InvalidInput(message)) = EgressConfig::parse(unbracketed, None, "") else {
            panic!("{unbracketed} must need brackets");
        };
        assert!(
            message.contains("[2600:1f18:abcd::10]:5432")
                && message.contains("[2600:1f18:abcd::/56]"),
            "{message}"
        );
    }

    let proxy = config.upstream_proxy.as_ref().unwrap();
    assert_eq!(
        (proxy.host.as_str(), proxy.port),
        ("proxy.corp.example", 8080)
    );
    assert_eq!(
        proxy.authorization.as_deref(),
        Some("Basic dXNlcjpwJTQwc3M=")
    );
    assert_eq!(config.no_proxy, ["corp.example", "intranet.local"]);
    assert!(EgressConfig::parse("10.0.0.0/33", None, "").is_err());
    assert!(EgressConfig::parse("", Some("https://proxy"), "").is_err());
    assert_eq!(UpstreamProxy::parse("http://proxy").unwrap().port, 3128);

    assert!(config.proxy_for("pypi.org").is_some());
    assert!(config.proxy_for("jira.corp.example").is_none());
    assert!(config.proxy_for("GITLAB.corp.example").is_none());
    assert!(config.proxy_for("intranet.local").is_none());
    assert!(config.proxy_for("notintranet.local").is_some());
    assert!(EgressConfig::default().proxy_for("pypi.org").is_none());

    let dotted = EgressConfig::parse(
        "gitlab.corp.example.",
        Some("http://proxy.corp.example:8080"),
        "intranet.local.",
    )
    .unwrap();
    assert!(dotted.proxy_for("gitlab.corp.example").is_none());
    assert!(dotted.proxy_for("wiki.intranet.local").is_none());
    assert!(dotted.proxy_for("intranet.local").is_none());
    assert!(dotted.proxy_for("pypi.org").is_some());
}

#[test]
fn private_allowlist_opens_intranet_ranges_but_never_the_host_itself() {
    let config = EgressConfig::parse("gitlab.corp.example,10.20.0.0/16", None, "").unwrap();
    let check = |host: &str, ip: &str| {
        checked_addresses(
            vec![ip.parse().unwrap()],
            &BTreeSet::from(["10.20.0.1".parse().unwrap()]),
            443,
            host,
            &config,
        )
        .is_ok()
    };
    assert!(check("gitlab.corp.example", "192.168.5.5"));
    assert!(check("anything.example", "10.20.9.9"));
    assert!(!check("anything.example", "10.21.0.1"));
    assert!(!check("anything.example", "192.168.5.5"));
    assert!(!check("gitlab.corp.example", "127.0.0.1"));
    assert!(!check("gitlab.corp.example", "169.254.169.254"));
    assert!(!check("anything.example", "10.20.0.1"));
    assert!(check("anything.example", "93.184.216.34"));
    assert!(!check("anything.example", "0.0.0.0"));

    let dotted = EgressConfig::parse("GitLab.Corp.Example.", None, "").unwrap();
    for (host, allowed) in [
        ("gitlab.corp.example", true),
        ("ci.gitlab.corp.example", true),
        ("corp.example", false),
        ("evilgitlab.corp.example", false),
    ] {
        assert_eq!(
            dotted.private_allowed(Some(host), "192.168.5.5".parse().unwrap(), 443),
            allowed,
            "{host}"
        );
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn upstream_proxy_receives_connect_with_credentials_and_relays() {
    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_address = target.local_addr().unwrap();
    let upstream = tokio::spawn(async move {
        for _ in 0..1 {
            let (mut socket, _) = target.accept().await.unwrap();
            let mut hello = [0u8; 5];
            socket.read_exact(&mut hello).await.unwrap();
            assert_eq!(&hello, b"hello");
            socket.write_all(b"world").await.unwrap();
        }
    });
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_address = proxy.local_addr().unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let proxy_task = {
        let seen = seen.clone();
        tokio::spawn(async move {
            loop {
                let (mut client, _) = proxy.accept().await.unwrap();
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    client.read_exact(&mut byte).await.unwrap();
                    head.push(byte[0]);
                }
                seen.lock().unwrap().push(String::from_utf8(head).unwrap());
                let remote = TcpStream::connect(target_address).await.unwrap();
                client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .unwrap();
                tokio::spawn(async move {
                    let (mut client_read, mut client_write) = client.into_split();
                    let (mut remote_read, mut remote_write) = remote.into_split();
                    let _ = tokio::join!(
                        tokio::io::copy(&mut client_read, &mut remote_write),
                        tokio::io::copy(&mut remote_read, &mut client_write)
                    );
                });
            }
        })
    };
    let config = EgressConfig::parse(
        "",
        Some(&format!(
            "http://agent:secret@127.0.0.1:{}",
            proxy_address.port()
        )),
        "direct.example",
    )
    .unwrap();
    let egress = Egress::new(Arc::new(config.clone()));
    let public: Ipv4Addr = "93.184.216.34".parse().unwrap();
    let _intranet_dns = TestDns::new("intranet.example", Some(vec![public]));
    let _rebound_dns = TestDns::new("rebound.example", Some(vec![Ipv4Addr::new(10, 9, 8, 7)]));
    let rebound = connect(
        &EgressEndpoint::new("rebound.example", 443).unwrap(),
        &egress,
    )
    .await
    .unwrap_err();
    assert_eq!(rebound.kind(), io::ErrorKind::PermissionDenied);
    let unresolvable = connect(
        &EgressEndpoint::new("does-not-resolve.invalid", 443).unwrap(),
        &egress,
    )
    .await
    .unwrap_err();
    assert_ne!(unresolvable.kind(), io::ErrorKind::PermissionDenied);
    for internal in ["localhost", "git", "db.internal", "printer.local"] {
        let error = connect(&EgressEndpoint::new(internal, 443).unwrap(), &egress)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{internal}");
    }
    let endpoint = EgressEndpoint::new("intranet.example", 8443).unwrap();
    let mut stream = connect(&endpoint, &egress).await.unwrap();
    stream.write_all(b"hello").await.unwrap();
    let mut reply = [0u8; 5];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"world");
    drop(stream);
    upstream.await.unwrap();
    proxy_task.abort();
    let heads = seen.lock().unwrap().clone();
    assert!(
        heads[0].starts_with("CONNECT 93.184.216.34:8443 HTTP/1.1\r\n"),
        "{}",
        heads[0]
    );
    assert!(heads[0].contains("Host: 93.184.216.34:8443\r\n"));
    assert!(heads[0].contains("Proxy-Authorization: Basic YWdlbnQ6c2VjcmV0\r\n"));
    assert_eq!(heads.len(), 1);

    let refused = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let refused_address = refused.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut client, _) = refused.accept().await.unwrap();
        let mut buffer = [0u8; 1024];
        let _ = client.read(&mut buffer).await;
        let _ = client
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            .await;
    });
    let refusing = EgressConfig::parse(
        "",
        Some(&format!("http://127.0.0.1:{}", refused_address.port())),
        "",
    )
    .unwrap();
    let error = connect(&endpoint, &Egress::new(Arc::new(refusing)))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

#[tokio::test]
#[allow(deprecated)]
async fn proxy_host_mode_cannot_replace_checked_ip_with_its_own_resolution() {
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_address = proxy.local_addr().unwrap();
    let host = "proxy-rebind.example";
    let checked_ip = Ipv4Addr::new(93, 184, 216, 34);
    let proxy_resolved_ip = Ipv4Addr::new(169, 254, 169, 254);
    let _dns = TestDns::new(host, Some(vec![checked_ip]));
    let endpoint = EgressEndpoint::new(host, 443).unwrap();
    let mut config = EgressConfig::parse(
        "",
        Some(&format!("http://127.0.0.1:{}", proxy_address.port())),
        "",
    )
    .unwrap();
    config.upstream_proxy = config
        .upstream_proxy
        .map(|proxy| proxy.connect_by_name(true));
    assert!(!address_permitted(
        IpAddr::V4(proxy_resolved_ip),
        Some(host),
        443,
        &BTreeSet::new(),
        &config,
    ));
    let egress = Egress::new(Arc::new(config));
    assert_eq!(
        lookup(&endpoint, &egress).await.unwrap(),
        vec![SocketAddrV4::new(checked_ip, 443)]
    );
    assert_ne!(checked_ip, proxy_resolved_ip);

    let error = connect(&endpoint, &egress).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("checked address"));
    assert!(
        timeout(Duration::from_millis(100), proxy.accept())
            .await
            .is_err()
    );
}

fn address(text: &str) -> SocketAddr {
    text.parse().unwrap()
}

fn name(host: &str, port: u16) -> EgressEndpoint {
    EgressEndpoint::new(host, port).unwrap()
}

#[test]
fn allowlist_entries_name_hosts_wildcards_addresses_and_ranges_with_ports() {
    let policy = HttpConnectPolicy::allowlist([
        "10.20.0.0/16",
        "git.example.com:7999",
        "203.0.113.7",
        "*.example.com:8443",
        "[2001:db8::/32]:443",
        "[2001:db8:1::1]",
        "API.example.net.",
        "*.example.org",
        "198.51.100.0/24:8080",
    ])
    .unwrap();
    for (host, port, allowed) in [
        ("git.example.com", 7999, true),
        ("git.example.com", 443, false),
        ("git.example.com", 80, false),
        ("api.example.net", 80, true),
        ("api.example.net", 443, true),
        ("api.example.net", 8080, false),
        ("a.example.com", 8443, true),
        ("a.b.example.com", 8443, true),
        ("a.example.com", 443, false),
        ("example.com", 8443, false),
        ("evilexample.com", 8443, false),
        ("x.example.org", 443, true),
        ("x.example.org", 8443, false),
        ("ten-twenty.example", 443, false),
    ] {
        assert_eq!(policy.allows(&name(host, port)), allowed, "{host}:{port}");
    }
    for (target, allowed) in [
        ("10.20.0.0:80", true),
        ("10.20.255.255:443", true),
        ("10.20.1.5:7999", false),
        ("10.21.0.1:443", false),
        ("203.0.113.7:443", true),
        ("203.0.113.8:443", false),
        ("198.51.100.9:8080", true),
        ("198.51.100.9:443", false),
        ("[2001:db8::5]:443", true),
        ("[2001:db8::5]:80", false),
        ("[2001:db8:1::1]:80", true),
        ("[2001:db8:1::2]:80", false),
        ("[::ffff:10.20.0.5]:443", true),
        ("[::a14:5]:443", false),
    ] {
        assert_eq!(policy.allows_address(address(target)), allowed, "{target}");
    }
    assert!(!HttpConnectPolicy::public_web().allows_address(address("93.184.216.34:443")));
    assert!(
        !HttpConnectPolicy::public_web()
            .allows_target(&Target::Address(address("93.184.216.34:443")))
    );
    assert!(
        HttpConnectPolicy::allowlist(["0.0.0.0/0"])
            .unwrap()
            .allows_address(address("8.8.8.8:443"))
    );
    assert!(
        !HttpConnectPolicy::allowlist(["0.0.0.0/0"])
            .unwrap()
            .allows_address(address("[2001:db8::1]:443"))
    );
    let ipv6_only = HttpConnectPolicy::allowlist(["[::/0]", "[::ffff:0:0/96]:8443"]).unwrap();
    assert!(!ipv6_only.allows_address(address("[::ffff:8.8.8.8]:443")));
    assert!(!ipv6_only.allows_address(address("8.8.8.8:443")));
    assert!(ipv6_only.allows_address(address("8.8.8.8:8443")));
    assert!(ipv6_only.allows_address(address("[2606:4700::1111]:80")));
    assert_eq!(
        HttpConnectPolicy::allowlist(["[::ffff:10.0.0.0/104]", "[::ffff:203.0.113.7]:443"])
            .unwrap(),
        HttpConnectPolicy::allowlist(["10.0.0.0/8", "203.0.113.7:443"]).unwrap()
    );
    assert_eq!(
        HttpConnectPolicy::allowlist(["pypi.org", "*.github.com"]).unwrap(),
        HttpConnectPolicy::with_domains(
            [name("pypi.org", 80), name("pypi.org", 443)],
            ["github.com".to_string()]
        )
        .unwrap()
    );
}

#[test]
fn allowlist_entries_are_rejected_with_the_entry_named() {
    for entry in [
        "",
        " example.com",
        "example.com ",
        "*",
        "*.",
        "*.10.0.0.1",
        "127.1",
        "0x7f.1",
        "2130706433",
        "0177.0.0.1",
        "10.20.0.1/16",
        "10.0.0.0/33",
        "10.0.0.0/",
        "10.0.0.0/+8",
        "10.0.0.0/-1",
        "/8",
        "2001:db8::1/64",
        "::/129",
        "fe80::1%eth0",
        "[fe80::1%eth0]:443",
        "example.com:0",
        "example.com:65536",
        "example.com:+80",
        "example.com:",
        "example.com:80:90",
        "[10.0.0.1]:443",
        "[2001:db8::1]:",
        "[2001:db8::1]443",
        "[2001:db8::1",
        "10.0.0.1:0",
        "*.example.com:0",
        "user@example.com",
        "example.com/path",
        "2600:1f18:abcd::10:5432",
        "2600:1f18:abcd::/56",
        "::/0",
        "::1",
        "2001:db8:1::1",
        "::ffff:10.0.0.0/104",
        "[2001:db8::/129]",
    ] {
        let error = HttpConnectPolicy::allowlist([entry]).unwrap_err();
        let Error::InvalidInput(message) = error else {
            panic!("{entry}: {error}");
        };
        assert!(
            message.starts_with(&format!("allowlist entry {entry:?}: ")),
            "{entry}: {message}"
        );
    }
    assert!(HttpConnectPolicy::allowlist(Vec::<String>::new()).is_err());
    let many: Vec<String> = (0..65).map(|index| format!("h{index}.example")).collect();
    assert!(HttpConnectPolicy::allowlist(&many).is_err());
    assert!(HttpConnectPolicy::allowlist(&many[..64]).is_ok());
    let ranges: Vec<String> = (0..129)
        .map(|index| format!("10.0.{index}.0/24:443"))
        .collect();
    assert!(HttpConnectPolicy::allowlist(&ranges).is_err());
    assert!(HttpConnectPolicy::allowlist(&ranges[..128]).is_ok());
}

#[test]
fn ipv6_entries_need_brackets_with_or_without_a_port() {
    for entry in [
        "2600:1f18:abcd::10:5432",
        "2600:1f18:abcd::10",
        "2600:1f18:abcd::/56",
        "::/0",
    ] {
        let Err(Error::InvalidInput(message)) = HttpConnectPolicy::allowlist([entry]) else {
            panic!("{entry} must need brackets");
        };
        assert!(
            message.contains("[2600:1f18:abcd::10]:5432")
                && message.contains("[2600:1f18:abcd::/56]"),
            "{message}"
        );
    }
    let policy = HttpConnectPolicy::allowlist([
        "[2600:1f18:abcd::10]:5432",
        "[2600:1f18:beef::/48]",
        "[::/0]:8443",
    ])
    .unwrap();
    for (target, allowed) in [
        ("[2600:1f18:abcd::10]:5432", true),
        ("[2600:1f18:abcd::10]:443", false),
        ("[2600:1f18:beef::7]:443", true),
        ("[2600:1f18:beef::7]:5432", false),
        ("[2a00:1450::1]:8443", true),
        ("93.184.216.34:8443", false),
    ] {
        assert_eq!(policy.allows_address(address(target)), allowed, "{target}");
    }
}

#[test]
fn policies_round_trip_and_older_manifests_load_unchanged() {
    let policy = HttpConnectPolicy::allowlist([
        "10.20.0.0/16",
        "[2001:db8::/32]:443",
        "*.example.com:8443",
        "pypi.org",
    ])
    .unwrap();
    let text = serde_json::to_string(&policy).unwrap();
    assert!(
        text.contains(r#"{"network":"10.20.0.0/16","port":80}"#),
        "{text}"
    );
    assert!(
        text.contains(r#"{"network":"2001:db8::/32","port":443}"#),
        "{text}"
    );
    assert!(
        text.contains(r#""domain_endpoints":[{"host":"example.com","port":8443}]"#),
        "{text}"
    );
    assert_eq!(
        serde_json::from_str::<HttpConnectPolicy>(&text).unwrap(),
        policy
    );

    let older = r#"{"endpoints":[{"host":"pypi.org","port":443}],"domains":["github.com"]}"#;
    let loaded: HttpConnectPolicy = serde_json::from_str(older).unwrap();
    assert_eq!(serde_json::to_string(&loaded).unwrap(), older);
    assert!(loaded.allows(&name("api.github.com", 443)));
    assert!(!loaded.allows(&name("api.github.com", 8443)));
    assert!(!loaded.allows_address(address("140.82.112.3:443")));
    assert_eq!(
        serde_json::to_string(&HttpConnectPolicy::public_web()).unwrap(),
        r#"{"endpoints":[],"public_web":true}"#
    );

    for bad in [
        r#"{"endpoints":[],"addresses":[{"network":"10.20.0.1/16","port":443}]}"#,
        r#"{"endpoints":[],"addresses":[{"network":"10.20.0.0/16","port":0}]}"#,
        r#"{"endpoints":[],"addresses":[{"network":"10.20.0.0/33","port":443}]}"#,
        r#"{"endpoints":[],"addresses":[{"network":"10.20.0.0/16","port":443,"x":1}]}"#,
        r#"{"endpoints":[],"domain_endpoints":[{"host":"10.0.0.1","port":443}]}"#,
        r#"{"endpoints":[],"public_web":true,"addresses":[{"network":"0.0.0.0/0","port":443}]}"#,
    ] {
        assert!(
            serde_json::from_str::<HttpConnectPolicy>(bad).is_err(),
            "{bad}"
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn address_targets_keep_every_host_rule() {
    let local = BTreeSet::from([
        "93.184.216.40".parse().unwrap(),
        "2606:4700::6810:84e5".parse().unwrap(),
    ]);
    let open = EgressConfig::default();
    let permitted = |ip: &str, host: Option<&str>, port: u16, config: &EgressConfig| {
        address_permitted(ip.parse().unwrap(), host, port, &local, config)
    };
    let never = [
        "0.0.0.0",
        "127.0.0.1",
        "169.254.169.254",
        "93.184.216.40",
        "::",
        "::1",
        "::ffff:127.0.0.1",
        "::ffff:a9fe:a9fe",
        "::a9fe:a9fe",
        "fd00:ec2::254",
        "fd00:ec2::23",
        "fd20:ce::254",
        "fe80::1",
        "fec0::1",
        "ff02::1",
        "64:ff9b::a9fe:a9fe",
        "64:ff9b:1::a9fe:a9fe",
        "2002:a9fe:a9fe::1",
        "2001::a9fe:a9fe",
        "2606:4700::6810:84e5",
        "::ffff:93.184.216.40",
        "168.63.129.16",
        "100.100.100.200",
        "::ffff:168.63.129.16",
        "::ffff:0:a9fe:a9fe",
        "::ffff:0:5db8:d822",
        "::ffff:0:0",
    ];
    for blocked in never.iter().chain(&[
        "10.20.1.5",
        "192.168.1.1",
        "100.64.0.1",
        "fc00::1",
        "fd00::1",
        "2001:db8::1",
        "3fff::1",
        "2606:4700::1111",
        "2600:1f18:abcd::10",
        "2a00:1450::1",
        "2001:db8::200:5efe:a9fe:a9fe",
        "2001:db8:64::a9fe:a9fe",
    ]) {
        for port in [22, 80, 443, 5432] {
            assert!(!permitted(blocked, None, port, &open), "{blocked}:{port}");
        }
    }
    for public in ["93.184.216.34", "::ffff:93.184.216.34"] {
        for port in [22, 443, 5432] {
            assert!(permitted(public, None, port, &open), "{public}:{port}");
        }
    }

    let everything = EgressConfig::parse("0.0.0.0/0:*,[::/0]:*", None, "").unwrap();
    for blocked in never {
        assert!(!permitted(blocked, None, 443, &everything), "{blocked}");
    }
    assert!(permitted("2600:1f18:abcd::10", None, 22, &everything));
    assert!(permitted("10.20.1.5", None, 5432, &everything));

    let intranet = EgressConfig::parse(
        "10.20.0.0/16,10.30.0.0/16:5432,10.40.0.0/16:*,gitlab.corp.example,git.corp.example:7999,[2600:1f18:abcd::/56],[2600:1f18:beef::/48]:*",
        None,
        "",
    )
    .unwrap();
    for (ip, host, port, allowed) in [
        ("10.20.1.5", None, 443, true),
        ("10.20.1.5", None, 80, true),
        ("::ffff:10.20.1.5", None, 443, true),
        ("10.20.1.5", None, 22, false),
        ("10.20.1.5", None, 5432, false),
        ("10.30.1.5", None, 5432, true),
        ("10.30.1.5", None, 443, false),
        ("10.40.1.5", None, 22, true),
        ("10.21.0.1", None, 443, false),
        ("192.168.5.5", None, 443, false),
        ("192.168.5.5", Some("gitlab.corp.example"), 443, true),
        ("192.168.5.5", Some("gitlab.corp.example"), 7999, false),
        ("192.168.5.6", Some("git.corp.example"), 7999, true),
        ("192.168.5.6", Some("git.corp.example"), 443, false),
        ("169.254.169.254", Some("gitlab.corp.example"), 443, false),
        ("127.0.0.1", None, 443, false),
        ("fd00::1", Some("gitlab.corp.example"), 443, false),
        ("2600:1f18:abcd::10", None, 443, true),
        ("2600:1f18:abcd::10", None, 22, false),
        ("2600:1f18:abcd:100::10", None, 443, false),
        ("2600:1f18:beef::10", None, 22, true),
        ("2600:1f18:dead::10", None, 443, false),
    ] {
        assert_eq!(
            permitted(ip, host, port, &intranet),
            allowed,
            "{ip} {host:?} {port}"
        );
    }
}

struct TestDial(Vec<SocketAddr>);

impl TestDial {
    fn new(routes: &[&str], to: SocketAddr) -> Self {
        let routes: Vec<SocketAddr> = routes.iter().map(|route| address(route)).collect();
        let mut table = TEST_DIAL.lock().unwrap();
        for route in &routes {
            table.insert(*route, to);
        }
        Self(routes)
    }
}

impl Drop for TestDial {
    fn drop(&mut self) {
        let mut table = TEST_DIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for route in &self.0 {
            table.remove(route);
        }
    }
}

async fn world_server() -> (SocketAddr, Arc<AtomicU64>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicU64::new(0));
    let counter = accepted.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut hello = [0u8; 5];
                if socket.read_exact(&mut hello).await.is_ok() && &hello == b"hello" {
                    let _ = socket.write_all(b"world").await;
                }
            });
        }
    });
    (address, accepted)
}

async fn ask(path: &Path, target: &str) -> u16 {
    let mut client = UnixStream::connect(path).await.unwrap();
    client
        .write_all(format!("CONNECT {target} HTTP/1.1\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut status = [0u8; 12];
    timeout(Duration::from_secs(2), client.read_exact(&mut status))
        .await
        .unwrap()
        .unwrap();
    let status: u16 = std::str::from_utf8(&status[9..]).unwrap().parse().unwrap();
    if status == 200 {
        let mut rest = [0u8; 27];
        client.read_exact(&mut rest).await.unwrap();
        client.write_all(b"hello").await.unwrap();
        let mut reply = [0u8; 5];
        timeout(Duration::from_secs(2), client.read_exact(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&reply, b"world");
    }
    status
}

async fn broker_with(
    policy: impl Into<Option<HttpConnectPolicy>>,
    config: EgressConfig,
) -> (
    Broker,
    tempfile::TempDir,
    Arc<std::sync::Mutex<Vec<AccessRecord>>>,
) {
    let records = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink: AccessSink = {
        let records = records.clone();
        Arc::new(move |record| records.lock().unwrap().push(record))
    };
    let directory = tempfile::tempdir().unwrap();
    let broker = Broker::bind(
        &directory.path().join("egress.sock"),
        policy,
        None,
        Some(sink),
        Arc::new(config),
    )
    .await
    .unwrap();
    (broker, directory, records)
}

async fn settled(
    records: &std::sync::Mutex<Vec<AccessRecord>>,
    count: usize,
) -> Vec<(String, u16, AccessDecision)> {
    timeout(Duration::from_secs(5), async {
        while records.lock().unwrap().len() < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mut seen: Vec<_> = records
        .lock()
        .unwrap()
        .iter()
        .map(|record| (record.host.clone(), record.port, record.decision))
        .collect();
    seen.sort_by_key(|(host, port, decision)| (host.clone(), *port, format!("{decision:?}")));
    seen
}

#[tokio::test]
async fn broker_reaches_a_listed_range_and_a_host_port_and_nothing_else() {
    let (upstream, accepted) = world_server().await;
    let _dial = TestDial::new(
        &[
            "10.20.1.5:443",
            "10.20.1.5:22",
            "10.30.0.1:443",
            "93.184.216.50:7999",
            "93.184.216.50:443",
            "93.184.216.51:443",
        ],
        upstream,
    );
    let _git = TestDns::new(
        "git.ranges.example",
        Some(vec![Ipv4Addr::new(93, 184, 216, 50)]),
    );
    let _other = TestDns::new(
        "other.ranges.example",
        Some(vec![Ipv4Addr::new(93, 184, 216, 51)]),
    );
    let policy = HttpConnectPolicy::allowlist(["10.20.0.0/16", "git.ranges.example:7999"]).unwrap();
    let (mut broker, directory, records) = broker_with(
        policy,
        EgressConfig::parse("10.20.0.0/16", None, "").unwrap(),
    )
    .await;
    let path = directory.path().join("egress.sock");
    for (target, expected) in [
        ("10.20.1.5:443", 200),
        ("git.ranges.example:7999", 200),
        ("[::ffff:10.20.1.5]:443", 200),
        ("10.20.1.5:22", 403),
        ("10.30.0.1:443", 403),
        ("git.ranges.example:443", 403),
        ("other.ranges.example:443", 403),
        ("93.184.216.50:7999", 403),
    ] {
        assert_eq!(ask(&path, target).await, expected, "{target}");
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 3);
    let seen = settled(&records, 8).await;
    broker.shutdown().await.unwrap();
    assert_eq!(
        seen,
        [
            ("10.20.1.5".to_string(), 22, AccessDecision::Denied),
            ("10.20.1.5".to_string(), 443, AccessDecision::Allowed),
            ("10.20.1.5".to_string(), 443, AccessDecision::Allowed),
            ("10.30.0.1".to_string(), 443, AccessDecision::Denied),
            ("93.184.216.50".to_string(), 7999, AccessDecision::Denied),
            (
                "git.ranges.example".to_string(),
                443,
                AccessDecision::Denied
            ),
            (
                "git.ranges.example".to_string(),
                7999,
                AccessDecision::Allowed
            ),
            (
                "other.ranges.example".to_string(),
                443,
                AccessDecision::Denied
            ),
        ]
    );
}

#[tokio::test]
async fn sandbox_ranges_never_widen_the_host_rules_or_admit_names() {
    let (upstream, accepted) = world_server().await;
    let _dial = TestDial::new(
        &[
            "169.254.169.254:80",
            "10.20.9.9:443",
            "93.184.216.60:443",
            "93.184.216.60:8000",
            "[2606:4700::1111]:443",
            "[fd00:ec2::254]:80",
            "[64:ff9b::a9fe:a9fe]:80",
            "93.184.216.61:443",
        ],
        upstream,
    );
    let _stalled = TestDns::new("unlisted.ranges.example", None);
    let _private = TestDns::new(
        "private.ranges.example",
        Some(vec![Ipv4Addr::new(10, 20, 9, 9)]),
    );
    let _public = TestDns::new(
        "public.ranges.example",
        Some(vec![Ipv4Addr::new(93, 184, 216, 61)]),
    );
    let policy = HttpConnectPolicy::allowlist([
        "0.0.0.0/0",
        "[::/0]",
        "private.ranges.example",
        "public.ranges.example",
    ])
    .unwrap();
    let (mut broker, directory, records) = broker_with(policy, EgressConfig::default()).await;
    let path = directory.path().join("egress.sock");
    let started = Instant::now();
    for (target, expected) in [
        ("93.184.216.60:443", 200),
        ("[2606:4700::1111]:443", 403),
        ("public.ranges.example:443", 200),
        ("93.184.216.60:8000", 403),
        ("169.254.169.254:80", 403),
        ("[::ffff:a9fe:a9fe]:80", 403),
        ("[fd00:ec2::254]:80", 403),
        ("[64:ff9b::a9fe:a9fe]:80", 403),
        ("10.20.9.9:443", 403),
        ("private.ranges.example:443", 403),
        ("unlisted.ranges.example:443", 403),
    ] {
        assert_eq!(ask(&path, target).await, expected, "{target}");
    }
    assert!(started.elapsed() < SETUP_TIMEOUT, "{:?}", started.elapsed());
    assert_eq!(accepted.load(Ordering::SeqCst), 2);
    let seen = settled(&records, 11).await;
    broker.shutdown().await.unwrap();
    assert!(seen.contains(&("169.254.169.254".to_string(), 80, AccessDecision::Denied)));
    assert!(seen.contains(&("fd00:ec2::254".to_string(), 80, AccessDecision::Denied)));
    assert!(seen.contains(&("2606:4700::1111".to_string(), 443, AccessDecision::Denied)));
    assert!(seen.contains(&(
        "unlisted.ranges.example".to_string(),
        443,
        AccessDecision::Denied
    )));
    assert_eq!(
        seen.iter()
            .filter(|(_, _, decision)| *decision == AccessDecision::Allowed)
            .count(),
        2
    );
}

#[tokio::test]
async fn operator_ranges_bound_ports_and_open_ipv6_for_every_path() {
    let (upstream, accepted) = world_server().await;
    let _dial = TestDial::new(
        &[
            "10.20.2.5:5432",
            "10.20.2.5:443",
            "10.30.2.5:5432",
            "10.40.2.5:22",
            "[2600:1f18:abcd::10]:443",
            "[2600:1f18:abcd::10]:22",
            "[2600:1f18:beef::10]:22",
        ],
        upstream,
    );
    let _db = TestDns::new(
        "db.operator.example",
        Some(vec![Ipv4Addr::new(10, 20, 2, 5)]),
    );
    let _wide = TestDns::new(
        "wide.operator.example",
        Some(vec![Ipv4Addr::new(10, 40, 2, 5)]),
    );
    let policy = HttpConnectPolicy::allowlist([
        "10.0.0.0/8:5432",
        "10.0.0.0/8",
        "10.40.0.0/16:22",
        "[::/0]:22",
        "[::/0]",
        "db.operator.example:5432",
        "wide.operator.example:22",
    ])
    .unwrap();
    let config = EgressConfig::parse(
        "10.20.0.0/16,10.30.0.0/16:5432,10.40.0.0/16:*,[2600:1f18:abcd::/56],[2600:1f18:beef::/48]:*",
        None,
        "",
    )
    .unwrap();
    let (mut broker, directory, _records) = broker_with(policy, config).await;
    let path = directory.path().join("egress.sock");
    for (target, expected) in [
        ("10.20.2.5:443", 200),
        ("10.20.2.5:5432", 403),
        ("db.operator.example:5432", 403),
        ("10.30.2.5:5432", 200),
        ("10.40.2.5:22", 200),
        ("wide.operator.example:22", 200),
        ("[2600:1f18:abcd::10]:443", 200),
        ("[2600:1f18:abcd::10]:22", 403),
        ("[2600:1f18:beef::10]:22", 200),
    ] {
        assert_eq!(ask(&path, target).await, expected, "{target}");
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 6);
    broker.shutdown().await.unwrap();
}

#[tokio::test]
async fn cloud_metadata_addresses_stay_blocked_by_name_and_in_open_mode() {
    let (upstream, accepted) = world_server().await;
    let _dial = TestDial::new(
        &[
            "168.63.129.16:443",
            "168.63.129.16:80",
            "100.100.100.200:443",
            "100.100.100.200:80",
        ],
        upstream,
    );
    let _wire = TestDns::new(
        "wire.meta.example",
        Some(vec![Ipv4Addr::new(168, 63, 129, 16)]),
    );
    let _ali = TestDns::new(
        "ali.meta.example",
        Some(vec![Ipv4Addr::new(100, 100, 100, 200)]),
    );
    let operator = || EgressConfig::parse("100.64.0.0/10:*,168.63.0.0/16:*", None, "").unwrap();
    let (mut open, open_directory, _) =
        broker_with(HttpConnectPolicy::public_web(), operator()).await;
    let open_path = open_directory.path().join("egress.sock");
    for target in ["wire.meta.example:443", "ali.meta.example:443"] {
        assert_eq!(ask(&open_path, target).await, 403, "{target}");
    }
    for name in ["wire.meta.example", "ali.meta.example"] {
        let mut client = UnixStream::connect(&open_path).await.unwrap();
        client
            .write_all(format!("GET http://{name}/ HTTP/1.1\r\nHost: {name}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut status = [0u8; 12];
        timeout(Duration::from_secs(2), client.read_exact(&mut status))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&status, b"HTTP/1.1 403", "{name}");
    }
    open.shutdown().await.unwrap();
    let (mut listed, listed_directory, _) = broker_with(
        HttpConnectPolicy::allowlist(["0.0.0.0/0", "wire.meta.example", "ali.meta.example"])
            .unwrap(),
        operator(),
    )
    .await;
    let listed_path = listed_directory.path().join("egress.sock");
    for target in [
        "168.63.129.16:443",
        "100.100.100.200:443",
        "[::ffff:168.63.129.16]:443",
        "wire.meta.example:443",
        "ali.meta.example:443",
    ] {
        assert_eq!(ask(&listed_path, target).await, 403, "{target}");
    }
    listed.shutdown().await.unwrap();
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn open_mode_still_refuses_address_targets() {
    let (upstream, accepted) = world_server().await;
    let _dial = TestDial::new(&["93.184.216.70:443"], upstream);
    let (mut broker, directory, records) =
        broker_with(HttpConnectPolicy::public_web(), EgressConfig::default()).await;
    assert_eq!(
        ask(&directory.path().join("egress.sock"), "93.184.216.70:443").await,
        403
    );
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
    let seen = settled(&records, 1).await;
    broker.shutdown().await.unwrap();
    assert_eq!(
        seen,
        [("93.184.216.70".to_string(), 443, AccessDecision::Denied)]
    );
}

#[tokio::test]
#[allow(deprecated)]
async fn address_targets_tunnel_through_the_upstream_proxy_by_address() {
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_address = proxy.local_addr().unwrap();
    let heads = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let proxy_task = {
        let heads = heads.clone();
        tokio::spawn(async move {
            loop {
                let (mut client, _) = proxy.accept().await.unwrap();
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    client.read_exact(&mut byte).await.unwrap();
                    head.push(byte[0]);
                }
                heads.lock().unwrap().push(String::from_utf8(head).unwrap());
                client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .unwrap();
            }
        })
    };
    let (upstream, accepted) = world_server().await;
    let _dial = TestDial::new(&["93.184.216.80:443"], upstream);
    let config = EgressConfig::parse(
        "[2606:4700::/32]",
        Some(&format!("http://127.0.0.1:{}", proxy_address.port())),
        "93.184.216.80",
    )
    .unwrap();
    let by_name = EgressConfig {
        upstream_proxy: config
            .upstream_proxy
            .clone()
            .map(|proxy| proxy.connect_by_name(true)),
        ..config.clone()
    };
    let egress = Egress::new(Arc::new(by_name));
    connect_address(address("[2606:4700::2222]:443"), &egress)
        .await
        .unwrap();
    connect_address(address("[::ffff:93.184.216.81]:8443"), &egress)
        .await
        .unwrap();
    let denied = connect_address(address("169.254.169.254:80"), &egress)
        .await
        .unwrap_err();
    assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);
    let mut direct = connect_address(address("93.184.216.80:443"), &egress)
        .await
        .unwrap();
    direct.write_all(b"hello").await.unwrap();
    let mut reply = [0u8; 5];
    direct.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"world");
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
    proxy_task.abort();
    let heads = heads.lock().unwrap().clone();
    assert_eq!(heads.len(), 2, "{heads:?}");
    assert!(
        heads[0].starts_with("CONNECT [2606:4700::2222]:443 HTTP/1.1\r\n"),
        "{}",
        heads[0]
    );
    assert!(
        heads[1].starts_with("CONNECT 93.184.216.81:8443 HTTP/1.1\r\n"),
        "{}",
        heads[1]
    );
}

async fn echo_server() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let (mut read, mut write) = socket.into_split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
            });
        }
    });
    address
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) async fn established_echo_tunnel(path: &Path, target: &str) -> UnixStream {
    let _dial = TestDial::new(&[target], echo_server().await);
    let mut client = open_tunnel(path, target).await.unwrap();
    assert!(echoes(&mut client).await);
    client
}

async fn open_tunnel(path: &Path, target: &str) -> Option<UnixStream> {
    let mut client = UnixStream::connect(path).await.unwrap();
    client
        .write_all(format!("CONNECT {target} HTTP/1.1\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut status = [0u8; 12];
    timeout(Duration::from_secs(2), client.read_exact(&mut status))
        .await
        .unwrap()
        .unwrap();
    if &status != b"HTTP/1.1 200" {
        assert_eq!(&status, b"HTTP/1.1 403", "{target}");
        return None;
    }
    let mut rest = [0u8; 27];
    client.read_exact(&mut rest).await.unwrap();
    Some(client)
}

async fn status(path: &Path, target: &str) -> u16 {
    match open_tunnel(path, target).await {
        Some(mut client) => {
            assert!(echoes(&mut client).await, "{target}");
            200
        }
        None => 403,
    }
}

async fn echoes(client: &mut UnixStream) -> bool {
    if client.write_all(b"ping").await.is_err() {
        return false;
    }
    let mut reply = [0u8; 4];
    matches!(
        timeout(Duration::from_secs(2), client.read_exact(&mut reply)).await,
        Ok(Ok(_)) if &reply == b"ping"
    )
}

async fn closed(client: &mut UnixStream) -> bool {
    let mut byte = [0u8; 1];
    matches!(
        timeout(Duration::from_secs(2), client.read(&mut byte)).await,
        Ok(Ok(0) | Err(_))
    )
}

#[tokio::test]
async fn swapped_policy_rules_the_next_connection_and_closes_what_it_no_longer_allows() {
    let echo = echo_server().await;
    let _dial = TestDial::new(
        &[
            "93.184.216.90:443",
            "93.184.216.91:443",
            "93.184.216.92:443",
        ],
        echo,
    );
    let _dns = TestDns::new(
        "web.swap.example",
        Some(vec![Ipv4Addr::new(93, 184, 216, 92)]),
    );
    let (mut broker, directory, records) = broker_with(
        HttpConnectPolicy::allowlist(["93.184.216.90", "93.184.216.91"]).unwrap(),
        EgressConfig::default(),
    )
    .await;
    let switch = broker.policy();
    let path = directory.path().join("egress.sock");

    let mut first = open_tunnel(&path, "93.184.216.90:443").await.unwrap();
    let mut second = open_tunnel(&path, "93.184.216.91:443").await.unwrap();
    assert!(echoes(&mut first).await && echoes(&mut second).await);

    assert_eq!(
        switch.set(Some(
            HttpConnectPolicy::allowlist(["93.184.216.91"]).unwrap(),
        )),
        1
    );
    assert!(closed(&mut first).await);
    assert!(echoes(&mut second).await);
    assert_eq!(status(&path, "93.184.216.90:443").await, 403);
    let mut third = open_tunnel(&path, "93.184.216.91:443").await.unwrap();
    assert!(echoes(&mut third).await);

    assert_eq!(switch.set(Some(HttpConnectPolicy::public_web())), 2);
    assert!(closed(&mut second).await && closed(&mut third).await);
    assert_eq!(status(&path, "93.184.216.91:443").await, 403);
    let mut named = open_tunnel(&path, "web.swap.example:443").await.unwrap();
    assert!(echoes(&mut named).await);

    assert_eq!(switch.set(None), 1);
    assert!(closed(&mut named).await);
    assert_eq!(status(&path, "web.swap.example:443").await, 403);
    assert_eq!(status(&path, "93.184.216.90:443").await, 403);

    assert_eq!(
        switch.set(Some(
            HttpConnectPolicy::allowlist(["93.184.216.90"]).unwrap(),
        )),
        0
    );
    let mut back = open_tunnel(&path, "93.184.216.90:443").await.unwrap();
    assert!(echoes(&mut back).await);
    drop(back);

    let seen = settled(&records, 7).await;
    broker.shutdown().await.unwrap();
    assert_eq!(
        seen,
        [
            ("93.184.216.90".to_string(), 443, AccessDecision::Allowed),
            ("93.184.216.90".to_string(), 443, AccessDecision::Denied),
            ("93.184.216.90".to_string(), 443, AccessDecision::Revoked),
            ("93.184.216.91".to_string(), 443, AccessDecision::Denied),
            ("93.184.216.91".to_string(), 443, AccessDecision::Revoked),
            ("93.184.216.91".to_string(), 443, AccessDecision::Revoked),
            ("web.swap.example".to_string(), 443, AccessDecision::Revoked),
        ]
    );
}

#[tokio::test]
async fn a_blocked_broker_refuses_everything_before_any_lookup_until_its_policy_opens() {
    let echo = echo_server().await;
    let _dial = TestDial::new(&["93.184.216.95:443"], echo);
    let _stalled = TestDns::new("stalled.blocked.example", None);
    let (mut broker, directory, records) = broker_with(None, EgressConfig::default()).await;
    let switch = broker.policy();
    let path = directory.path().join("egress.sock");
    for target in [
        "stalled.blocked.example:443",
        "93.184.216.95:443",
        "169.254.169.254:80",
        "metadata.google.internal:80",
    ] {
        assert_eq!(status(&path, target).await, 403, "{target}");
    }
    let mut plain = UnixStream::connect(&path).await.unwrap();
    plain
        .write_all(b"GET http://93.184.216.95/ HTTP/1.1\r\nHost: 93.184.216.95\r\n\r\n")
        .await
        .unwrap();
    let mut reply = String::new();
    timeout(Duration::from_secs(2), plain.read_to_string(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert!(reply.starts_with("HTTP/1.1 405"), "{reply}");
    let mut garbled = UnixStream::connect(&path).await.unwrap();
    garbled
        .write_all(b"CONNECT 93.184.216.95:443 HTTP/9\r\n\r\n")
        .await
        .unwrap();
    let mut reply = String::new();
    timeout(Duration::from_secs(2), garbled.read_to_string(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
    assert!(records.lock().unwrap().is_empty());

    switch.set(Some(
        HttpConnectPolicy::allowlist(["93.184.216.95"]).unwrap(),
    ));
    let mut tunnel = open_tunnel(&path, "93.184.216.95:443").await.unwrap();
    assert!(echoes(&mut tunnel).await);
    switch.set(None);
    assert!(closed(&mut tunnel).await);
    assert_eq!(status(&path, "93.184.216.95:443").await, 403);

    assert_eq!(
        settled(&records, 1).await,
        [("93.184.216.95".to_string(), 443, AccessDecision::Revoked)]
    );
    assert_eq!(status(&path, "stalled.blocked.example:443").await, 403);
    broker.shutdown().await.unwrap();
    assert_eq!(records.lock().unwrap().len(), 1);
}

#[test]
fn the_broker_keeps_accepting_through_fd_pressure_and_aborted_clients() {
    for (code, pause) in [
        (libc::EMFILE, Some(Duration::from_millis(100))),
        (libc::ENFILE, Some(Duration::from_millis(100))),
        (libc::ECONNABORTED, Some(Duration::ZERO)),
        (libc::EBADF, None),
        (libc::EINVAL, None),
    ] {
        assert_eq!(
            accept_pause(&io::Error::from_raw_os_error(code)),
            pause,
            "{code}"
        );
    }
    assert_eq!(accept_pause(&io::Error::other("closed")), None);
}

#[tokio::test]
async fn every_swap_takes_effect_for_the_next_connection() {
    let echo = echo_server().await;
    let _dial = TestDial::new(&["93.184.216.93:443", "93.184.216.94:443"], echo);
    let first = HttpConnectPolicy::allowlist(["93.184.216.93"]).unwrap();
    let second = HttpConnectPolicy::allowlist(["93.184.216.94"]).unwrap();
    let (mut broker, directory, _records) =
        broker_with(first.clone(), EgressConfig::default()).await;
    let switch = broker.policy();
    let path = directory.path().join("egress.sock");
    for _ in 0..25 {
        switch.set(Some(first.clone()));
        assert_eq!(status(&path, "93.184.216.93:443").await, 200);
        assert_eq!(status(&path, "93.184.216.94:443").await, 403);
        switch.set(Some(second.clone()));
        assert_eq!(status(&path, "93.184.216.93:443").await, 403);
        assert_eq!(status(&path, "93.184.216.94:443").await, 200);
    }
    broker.shutdown().await.unwrap();
}

#[tokio::test]
async fn no_tunnel_outlives_a_swap_storm_that_ends_denying_it() {
    let echo = echo_server().await;
    let _dial = TestDial::new(&["93.184.216.95:443", "93.184.216.96:443"], echo);
    let kept = HttpConnectPolicy::allowlist(["93.184.216.95"]).unwrap();
    let other = HttpConnectPolicy::allowlist(["93.184.216.96"]).unwrap();
    let both = HttpConnectPolicy::allowlist(["93.184.216.95", "93.184.216.96"]).unwrap();
    let (mut broker, directory, _records) =
        broker_with(both.clone(), EgressConfig::default()).await;
    let switch = broker.policy();
    let path = directory.path().join("egress.sock");
    let storm = {
        let switch = switch.clone();
        let (kept, other, both) = (kept.clone(), other.clone(), both.clone());
        tokio::spawn(async move {
            for round in 0..400 {
                switch.set(Some(match round % 3 {
                    0 => kept.clone(),
                    1 => other.clone(),
                    _ => both.clone(),
                }));
                tokio::task::yield_now().await;
            }
        })
    };
    let mut clients = JoinSet::new();
    for index in 0..MAX_CONNECTIONS {
        let path = path.clone();
        clients.spawn(async move {
            let target = if index % 2 == 0 {
                "93.184.216.95:443"
            } else {
                "93.184.216.96:443"
            };
            (target, open_tunnel(&path, target).await)
        });
    }
    let mut open = Vec::new();
    while let Some(joined) = clients.join_next().await {
        let (target, client) = joined.unwrap();
        if let Some(client) = client {
            open.push((target, client));
        }
    }
    storm.await.unwrap();
    switch.set(Some(kept));
    for (target, client) in &mut open {
        if *target == "93.184.216.96:443" {
            assert!(closed(client).await, "{target}");
        } else {
            let live = echoes(client).await;
            assert!(live || closed(client).await, "{target}");
        }
    }
    assert_eq!(status(&path, "93.184.216.96:443").await, 403);
    broker.shutdown().await.unwrap();
}

#[tokio::test]
async fn settled_answers_once_every_tunnel_the_new_policy_refuses_has_closed() {
    let echo = echo_server().await;
    let _dial = TestDial::new(&["93.184.216.100:443", "93.184.216.101:443"], echo);
    let kept = HttpConnectPolicy::allowlist(["93.184.216.100"]).unwrap();
    let both = HttpConnectPolicy::allowlist(["93.184.216.100", "93.184.216.101"]).unwrap();
    let revoked = |records: &std::sync::Mutex<Vec<AccessRecord>>, host: &str| {
        records
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.host == host && record.decision == AccessDecision::Revoked)
            .count()
    };
    for _ in 0..20 {
        let (mut broker, directory, records) =
            broker_with(both.clone(), EgressConfig::default()).await;
        let switch = broker.policy();
        let path = directory.path().join("egress.sock");
        let mut refused = Vec::new();
        let mut allowed = Vec::new();
        for _ in 0..MAX_CONNECTIONS / 2 {
            refused.push(open_tunnel(&path, "93.184.216.101:443").await.unwrap());
            allowed.push(open_tunnel(&path, "93.184.216.100:443").await.unwrap());
        }
        timeout(Duration::from_secs(5), switch.settled())
            .await
            .unwrap();
        assert_eq!(switch.set(Some(kept.clone())), refused.len());
        timeout(Duration::from_secs(5), switch.settled())
            .await
            .unwrap();
        assert_eq!(revoked(&records, "93.184.216.101"), refused.len());
        assert_eq!(revoked(&records, "93.184.216.100"), 0);
        for client in &mut allowed {
            assert!(echoes(client).await);
        }
        assert_eq!(switch.set(None), allowed.len());
        timeout(Duration::from_secs(5), switch.settled())
            .await
            .unwrap();
        assert_eq!(revoked(&records, "93.184.216.100"), allowed.len());
        broker.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn settled_waits_only_for_tunnels_its_own_or_an_earlier_switch_closed() {
    let switch = PolicySwitch::detached();
    let target = |host: &str| Target::Name(EgressEndpoint::new(host, 443).unwrap());
    let open = |host: &str| {
        let target = target(host);
        let scope = AccessScope::new(None);
        scope.established();
        switch.tunnels.open(
            Box::new(move |policy, _, _| {
                policy.is_some_and(|policy| policy.allows_target(&target))
            }),
            &scope,
        )
    };
    let first = open("first.example");
    let second = open("second.example");
    let third = open("third.example");
    let pending = |settled: &mut Pin<Box<dyn Future<Output = ()> + Send>>| {
        let mut context = Context::from_waker(std::task::Waker::noop());
        settled.as_mut().poll(&mut context).is_pending()
    };
    assert_eq!(
        switch.set(Some(
            HttpConnectPolicy::allowlist(["second.example", "third.example"]).unwrap(),
        )),
        1
    );
    let mut by_first: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(switch.settled());
    assert_eq!(
        switch.set(Some(
            HttpConnectPolicy::allowlist(["third.example"]).unwrap(),
        )),
        1
    );
    let mut by_second: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(switch.settled());
    assert_eq!(switch.set(None), 1);
    let mut by_third: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(switch.settled());
    assert!(pending(&mut by_first));
    drop(first);
    timeout(Duration::from_secs(1), by_first).await.unwrap();
    assert!(pending(&mut by_second));
    drop(second);
    timeout(Duration::from_secs(1), by_second).await.unwrap();
    assert!(pending(&mut by_third));
    drop(third);
    timeout(Duration::from_secs(1), by_third).await.unwrap();
    assert_eq!(switch.set(None), 0);
    timeout(Duration::from_secs(1), switch.settled())
        .await
        .unwrap();
}

#[test]
fn a_switch_counts_only_connections_it_closes_that_the_access_log_records_as_revoked() {
    let switch = PolicySwitch::detached();
    let records = Arc::new(std::sync::Mutex::new(Vec::new()));
    let scope = || {
        let records = records.clone();
        AccessScope::new(Some(Arc::new(move |record: AccessRecord| {
            records.lock().unwrap().push((record.host, record.decision));
        })))
    };
    let open = |scope: &AccessScope| switch.tunnels.open(Box::new(|_, _, _| false), scope);
    let pending = scope();
    let established = scope();
    established.established();
    let finished = scope();
    finished.established();
    let _tunnels = [open(&pending), open(&established), open(&finished)];
    finished.record("finished", 443, AccessDecision::Allowed);
    assert_eq!(switch.set(None), 1);
    assert_eq!(switch.set(None), 0);
    pending.record("pending", 443, AccessDecision::Denied);
    established.record("established", 443, AccessDecision::Allowed);
    assert_eq!(
        *records.lock().unwrap(),
        [
            ("finished".to_string(), AccessDecision::Allowed),
            ("pending".to_string(), AccessDecision::Denied),
            ("established".to_string(), AccessDecision::Revoked),
        ]
    );
}

#[tokio::test]
async fn switching_to_open_mode_admits_its_larger_connection_limit_at_once() {
    let echo = echo_server().await;
    let _dial = TestDial::new(&["93.184.216.98:443"], echo);
    let _dns = TestDns::new(
        "limit.swap.example",
        Some(vec![Ipv4Addr::new(93, 184, 216, 98)]),
    );
    let (mut broker, directory, _records) = broker_with(
        HttpConnectPolicy::allowlist(["limit.swap.example"]).unwrap(),
        EgressConfig::default(),
    )
    .await;
    let switch = broker.policy();
    let path = directory.path().join("egress.sock");
    let mut held = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        held.push(open_tunnel(&path, "limit.swap.example:443").await.unwrap());
    }
    let mut waiting = UnixStream::connect(&path).await.unwrap();
    waiting
        .write_all(b"CONNECT limit.swap.example:443 HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let mut status = [0u8; 12];
    assert!(
        timeout(Duration::from_millis(200), waiting.read_exact(&mut status))
            .await
            .is_err()
    );
    switch.set(Some(HttpConnectPolicy::public_web()));
    timeout(Duration::from_secs(1), waiting.read_exact(&mut status))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&status, b"HTTP/1.1 200");
    for client in &mut held {
        assert!(echoes(client).await);
    }
    broker.shutdown().await.unwrap();
}

#[tokio::test]
async fn leaving_open_mode_closes_plain_http_proxy_connections() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut seen = Vec::new();
                let mut buffer = [0u8; 1024];
                while !seen.ends_with(b"\r\n\r\n") {
                    match socket.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(count) => seen.extend_from_slice(&buffer[..count]),
                    }
                }
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nok")
                    .await;
                let _ = socket.read(&mut buffer).await;
            });
        }
    });
    let _dial = TestDial::new(&["93.184.216.97:80"], upstream);
    let _dns = TestDns::new(
        "plain.swap.example",
        Some(vec![Ipv4Addr::new(93, 184, 216, 97)]),
    );
    let (mut broker, directory, records) =
        broker_with(HttpConnectPolicy::public_web(), EgressConfig::default()).await;
    let switch = broker.policy();
    let path = directory.path().join("egress.sock");
    let mut streaming = Vec::new();
    for _ in 0..2 {
        let mut client = UnixStream::connect(&path).await.unwrap();
        client
            .write_all(
                b"GET http://plain.swap.example/ HTTP/1.1\r\nHost: plain.swap.example\r\n\r\n",
            )
            .await
            .unwrap();
        let mut response = Vec::new();
        let mut buffer = [0u8; 1024];
        while !response.ends_with(b"ok") {
            let count = timeout(Duration::from_secs(2), client.read(&mut buffer))
                .await
                .unwrap()
                .unwrap();
            assert!(count > 0);
            response.extend_from_slice(&buffer[..count]);
        }
        assert!(response.starts_with(b"HTTP/1.1 200"));
        streaming.push(client);
    }
    let mut kept = streaming.pop().unwrap();
    let mut cut = streaming.pop().unwrap();
    assert!(!closed(&mut kept).await);
    switch.set(Some(HttpConnectPolicy::public_web()));
    assert!(!closed(&mut kept).await);
    switch.set(Some(
        HttpConnectPolicy::allowlist(["plain.swap.example"]).unwrap(),
    ));
    assert!(closed(&mut cut).await);
    assert!(closed(&mut kept).await);
    let seen = settled(&records, 2).await;
    broker.shutdown().await.unwrap();
    assert_eq!(
        seen,
        [
            (
                "plain.swap.example".to_string(),
                80,
                AccessDecision::Revoked
            ),
            (
                "plain.swap.example".to_string(),
                80,
                AccessDecision::Revoked
            ),
        ]
    );
}

#[tokio::test]
async fn parser_preserves_tunnel_prefix_and_broker_joins_pending_clients() {
    let (mut client, mut server) = UnixStream::pair().unwrap();
    client
        .write_all(b"CONNECT example.org:443 HTTP/1.1\r\n\r\nprefix")
        .await
        .unwrap();
    let (_, pending) = read_request(&mut server).await.unwrap();
    assert_eq!(pending, b"prefix");
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("egress.sock");
    let policy =
        HttpConnectPolicy::new([EgressEndpoint::new("example.org", 443).unwrap()]).unwrap();
    let mut broker = Broker::bind(&path, policy, None, None, Arc::default())
        .await
        .unwrap();
    let mut client = UnixStream::connect(&path).await.unwrap();
    client.write_all(b"CONNECT ").await.unwrap();
    timeout(Duration::from_secs(1), broker.shutdown())
        .await
        .unwrap()
        .unwrap();
    broker.shutdown().await.unwrap();
    let mut byte = [0];
    assert!(matches!(client.read(&mut byte).await, Ok(0) | Err(_)));
}

#[tokio::test]
async fn hibernation_records_the_established_tunnel_once_even_when_the_broker_is_aborted() {
    let echo = echo_server().await;
    let _dial = TestDial::new(&["93.184.216.154:443"], echo);
    let policy = HttpConnectPolicy::allowlist(["93.184.216.154"]).unwrap();
    let (mut broker, directory, records) = broker_with(policy, EgressConfig::default()).await;
    let mut client = open_tunnel(&directory.path().join("egress.sock"), "93.184.216.154:443")
        .await
        .unwrap();
    assert!(echoes(&mut client).await);
    broker.policy().hibernating();
    broker.shutdown().await.unwrap();
    let records = records.lock().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].decision, AccessDecision::Reset);
    assert_eq!((records[0].bytes_in, records[0].bytes_out), (4, 4));
}

fn route_proxy_input(
    name: &str,
    hosts: &[&str],
    proxy: &str,
    auth: Option<(&str, Option<&str>)>,
) -> EgressRouteInput {
    EgressRouteInput {
        name: Some(name.into()),
        hosts: hosts.iter().map(|h| (*h).to_string()).collect(),
        action: EgressRouteAction::Proxy,
        proxy: Some(proxy.into()),
        auth: auth.map(|(user, pass)| RouteAuthInput {
            scheme: RouteAuthScheme::Basic,
            username: user.into(),
            password: pass.map(str::to_string),
        }),
    }
}

fn route_direct_input(name: &str, hosts: &[&str]) -> EgressRouteInput {
    EgressRouteInput {
        name: Some(name.into()),
        hosts: hosts.iter().map(|h| (*h).to_string()).collect(),
        action: EgressRouteAction::Direct,
        proxy: None,
        auth: None,
    }
}

async fn mock_connect_proxy(
    expected_auth: Option<&'static str>,
    response_banner: &'static [u8],
) -> (
    SocketAddr,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<std::sync::Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let targets = Arc::new(std::sync::Mutex::new(Vec::new()));
    let hits_bg = hits.clone();
    let targets_bg = targets.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let hits = hits_bg.clone();
            let targets = targets_bg.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let Ok(n) = sock.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                hits.fetch_add(1, Ordering::SeqCst);
                let head = String::from_utf8_lossy(&buf);
                let first_line = head.lines().next().unwrap_or("");
                if let Some(target) = first_line.split_whitespace().nth(1) {
                    targets.lock().unwrap().push(target.to_string());
                }
                if let Some(expected) = expected_auth {
                    let expected_header = format!("proxy-authorization: basic {expected}");
                    let authed = head
                        .lines()
                        .any(|line| line.trim().eq_ignore_ascii_case(&expected_header));
                    if !authed {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"corp\"\r\nContent-Length: 0\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                }
                let _ = sock
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await;
                let _ = sock.write_all(response_banner).await;
                let mut sink = [0u8; 64];
                while let Ok(n) = sock.read(&mut sink).await {
                    if n == 0 {
                        break;
                    }
                    if sock.write_all(&sink[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (addr, hits, targets, handle)
}

#[tokio::test]
async fn two_brokers_route_same_hostname_to_distinct_proxies_with_own_credentials() {
    use base64::Engine as _;
    let auth1: &'static str = Box::leak(
        base64::engine::general_purpose::STANDARD
            .encode("stg1:pass1")
            .into_boxed_str(),
    );
    let auth2: &'static str = Box::leak(
        base64::engine::general_purpose::STANDARD
            .encode("stg2:pass2")
            .into_boxed_str(),
    );
    let (addr1, _, targets1, h1) = mock_connect_proxy(Some(auth1), b"STG1").await;
    let (addr2, _, targets2, h2) = mock_connect_proxy(Some(auth2), b"STG2").await;
    let url1 = format!("http://{addr1}");
    let url2 = format!("http://{addr2}");
    let policy_json = format!(
        r#"{{"proxies":[
            {{"url":"{url1}","allowByName":["stg.corp.example","*.stg.corp.example"]}},
            {{"url":"{url2}","allowByName":["stg.corp.example","*.stg.corp.example"]}}
        ]}}"#
    );
    let proxy_policy =
        ProxyPolicyHandle::new(ProxyPolicy::from_json(policy_json.as_bytes()).unwrap());
    let egress = EgressConfig {
        proxy_policy,
        ..EgressConfig::default()
    };

    let (routes1, meta1) = RouteTable::compile_input(&[route_proxy_input(
        "env-stg1",
        &["stg.corp.example"],
        &url1,
        Some(("stg1", Some("pass1"))),
    )])
    .unwrap();
    let (routes2, _) = RouteTable::compile_input(&[route_proxy_input(
        "env-stg2",
        &["stg.corp.example"],
        &url2,
        Some(("stg2", Some("pass2"))),
    )])
    .unwrap();
    assert_eq!(meta1[0].auth.as_ref().unwrap().username, "stg1");
    assert!(meta1[0].auth.as_ref().unwrap().password_required);
    assert_eq!(
        routes1.credentials_status(),
        Some(RouteCredentialsStatus::Loaded)
    );

    let dir = tempfile::tempdir().unwrap();
    let p1 = dir.path().join("s1.sock");
    let p2 = dir.path().join("s2.sock");
    let recs1 = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink1: AccessSink = {
        let recs1 = recs1.clone();
        Arc::new(move |r| recs1.lock().unwrap().push(r))
    };
    let mut b1 = Broker::bind_with_routes(
        &p1,
        HttpConnectPolicy::public_web(),
        Arc::new(routes1),
        None,
        Some(sink1),
        Arc::new(egress.clone()),
    )
    .await
    .unwrap();
    let mut b2 = Broker::bind_with_routes(
        &p2,
        HttpConnectPolicy::public_web(),
        Arc::new(routes2),
        None,
        None,
        Arc::new(egress),
    )
    .await
    .unwrap();

    let mut c1 = open_tunnel(&p1, "stg.corp.example:443").await.unwrap();
    let mut c2 = open_tunnel(&p2, "stg.corp.example:443").await.unwrap();
    let mut got1 = [0u8; 4];
    let mut got2 = [0u8; 4];
    c1.read_exact(&mut got1).await.unwrap();
    c2.read_exact(&mut got2).await.unwrap();
    assert_eq!(&got1, b"STG1");
    assert_eq!(&got2, b"STG2");
    assert_eq!(*targets1.lock().unwrap(), vec!["stg.corp.example:443"]);
    assert_eq!(*targets2.lock().unwrap(), vec!["stg.corp.example:443"]);
    drop(c1);
    drop(c2);
    b1.shutdown().await.unwrap();
    b2.shutdown().await.unwrap();
    h1.abort();
    h2.abort();
    let r = recs1.lock().unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].decision, AccessDecision::Allowed);
    assert_eq!(r[0].route.as_deref(), Some("env-stg1"));
    assert_eq!(r[0].reason, None);
}

#[tokio::test]
async fn single_flight_auth_latch_sends_at_most_one_bad_login_under_parallel_burst() {
    let (addr, hits, _, handle) = mock_connect_proxy(Some("bm90LW1hdGNo"), b"NO").await;
    let url = format!("http://{addr}");
    let policy_json = format!(r#"{{"proxies":[{{"url":"{url}","allowWildcard":true}}]}}"#);
    let egress = EgressConfig {
        proxy_policy: ProxyPolicyHandle::new(
            ProxyPolicy::from_json(policy_json.as_bytes()).unwrap(),
        ),
        ..EgressConfig::default()
    };
    let (routes, _) = RouteTable::compile_input(&[route_proxy_input(
        "stg-bad-pass",
        &["stg.example.com"],
        &url,
        Some(("user", Some("wrong"))),
    )])
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("egress.sock");
    let records = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink: AccessSink = {
        let records = records.clone();
        Arc::new(move |r| records.lock().unwrap().push(r))
    };
    let mut broker = Broker::bind_with_routes(
        &sock,
        HttpConnectPolicy::public_web(),
        Arc::new(routes),
        None,
        Some(sink),
        Arc::new(egress),
    )
    .await
    .unwrap();

    let mut tasks = JoinSet::new();
    for _ in 0..6 {
        let sock = sock.clone();
        tasks.spawn(async move {
            let mut client = UnixStream::connect(&sock).await.unwrap();
            client
                .write_all(
                    b"CONNECT stg.example.com:443 HTTP/1.1\r\nHost: stg.example.com:443\r\n\r\n",
                )
                .await
                .unwrap();
            let mut resp = String::new();
            client.read_to_string(&mut resp).await.unwrap();
            resp
        });
    }
    while let Some(res) = tasks.join_next().await {
        let resp = res.unwrap();
        assert!(resp.starts_with("HTTP/1.1 502"), "{resp}");
        assert!(
            !resp.contains(&addr.to_string()),
            "must never leak proxy address: {resp}"
        );
    }
    broker.shutdown().await.unwrap();
    handle.abort();

    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "auth latch must cap bad logins at 1"
    );
    let recs = records.lock().unwrap();
    assert_eq!(recs.len(), 6);
    for rec in recs.iter() {
        assert_eq!(rec.decision, AccessDecision::Failed);
        assert_eq!(rec.route.as_deref(), Some("stg-bad-pass"));
        assert_eq!(rec.reason.as_deref(), Some("proxy_auth_rejected"));
    }
}

#[tokio::test]
async fn unsupported_auth_scheme_and_missing_credentials_report_distinct_reasons() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_bg = hits.clone();
    let proxy_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: NTLM\r\nProxy-Authenticate: Negotiate\r\nContent-Length: 0\r\n\r\n",
                )
                .await;
        }
    });
    let url = format!("http://{addr}");
    let policy_json = format!(r#"{{"proxies":[{{"url":"{url}","allowWildcard":true}}]}}"#);
    let egress = EgressConfig {
        proxy_policy: ProxyPolicyHandle::new(
            ProxyPolicy::from_json(policy_json.as_bytes()).unwrap(),
        ),
        ..EgressConfig::default()
    };

    // 1. Unsupported auth scheme (NTLM/Negotiate only)
    let (routes, meta) = RouteTable::compile_input(&[route_proxy_input(
        "ntlm-route",
        &["stg.example.com"],
        &url,
        Some(("user", Some("pass"))),
    )])
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("egress.sock");
    let records = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink: AccessSink = {
        let records = records.clone();
        Arc::new(move |r| records.lock().unwrap().push(r))
    };
    let mut broker = Broker::bind_with_routes(
        &sock,
        HttpConnectPolicy::public_web(),
        Arc::new(routes),
        None,
        Some(sink),
        Arc::new(egress.clone()),
    )
    .await
    .unwrap();

    for _ in 0..2 {
        let mut client = UnixStream::connect(&sock).await.unwrap();
        client
            .write_all(b"CONNECT stg.example.com:443 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        client.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 502"));
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 2. Persisted route table after restart (credentials missing) -> fails without dialing proxy
    let persisted_table = RouteTable::from_persisted(&meta).unwrap();
    assert_eq!(
        persisted_table.credentials_status(),
        Some(RouteCredentialsStatus::Missing)
    );
    broker.policy().set_routes(Arc::new(persisted_table));
    let mut client = UnixStream::connect(&sock).await.unwrap();
    client
        .write_all(b"CONNECT stg.example.com:443 HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let mut resp = String::new();
    client.read_to_string(&mut resp).await.unwrap();
    assert!(resp.starts_with("HTTP/1.1 502"));
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "missing credentials must not dial proxy"
    );

    broker.shutdown().await.unwrap();
    proxy_task.abort();
    let recs = records.lock().unwrap();
    assert_eq!(recs.len(), 3);
    assert_eq!(
        recs[0].reason.as_deref(),
        Some("proxy_auth_unsupported_scheme")
    );
    assert_eq!(
        recs[1].reason.as_deref(),
        Some("proxy_auth_unsupported_scheme")
    );
    assert_eq!(recs[2].reason.as_deref(), Some("proxy_credentials_missing"));
}

#[tokio::test]
async fn sighup_policy_removal_and_route_swap_immediately_revoke_open_tunnels() {
    let (addr, _, _, h1) = mock_connect_proxy(None, b"LIVE").await;
    let url = format!("http://{addr}");
    let policy_json =
        format!(r#"{{"proxies":[{{"url":"{url}","allowByName":["stg.example.com"]}}]}}"#);
    let handle = ProxyPolicyHandle::new(ProxyPolicy::from_json(policy_json.as_bytes()).unwrap());
    let egress = EgressConfig {
        proxy_policy: handle.clone(),
        ..EgressConfig::default()
    };

    let (routes, _) =
        RouteTable::compile_input(&[route_proxy_input("stg", &["stg.example.com"], &url, None)])
            .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("egress.sock");
    let records = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink: AccessSink = {
        let records = records.clone();
        Arc::new(move |r| records.lock().unwrap().push(r))
    };
    let mut broker = Broker::bind_with_routes(
        &sock,
        HttpConnectPolicy::public_web(),
        Arc::new(routes),
        None,
        Some(sink),
        Arc::new(egress),
    )
    .await
    .unwrap();

    let mut client = open_tunnel(&sock, "stg.example.com:443").await.unwrap();
    let mut banner = [0u8; 4];
    client.read_exact(&mut banner).await.unwrap();
    assert_eq!(&banner, b"LIVE");

    // Simulate SIGHUP removing all proxies from the operator policy
    handle.replace(ProxyPolicy::default());
    let mut tail = [0u8; 8];
    let closed = timeout(Duration::from_secs(2), client.read(&mut tail))
        .await
        .expect("tunnel must be closed after proxy policy removal");
    assert!(matches!(closed, Ok(0) | Err(_)));

    // Subsequent attempt fails closed with proxy_not_allowed
    let mut next = UnixStream::connect(&sock).await.unwrap();
    next.write_all(b"CONNECT stg.example.com:443 HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let mut resp = String::new();
    next.read_to_string(&mut resp).await.unwrap();
    assert!(resp.starts_with("HTTP/1.1 502"));

    broker.shutdown().await.unwrap();
    h1.abort();
    let recs = records.lock().unwrap();
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].decision, AccessDecision::Revoked);
    assert_eq!(recs[1].decision, AccessDecision::Denied);
    assert_eq!(recs[1].reason.as_deref(), Some("proxy_not_allowed"));
}

#[tokio::test]
async fn wildcard_route_respects_allowlist_direct_and_hard_blocked_hosts() {
    let (addr, hits, _, h1) = mock_connect_proxy(None, b"PROX").await;
    let url = format!("http://{addr}");
    let policy_json = format!(r#"{{"proxies":[{{"url":"{url}","allowWildcard":true}}]}}"#);
    let egress = EgressConfig {
        proxy_policy: ProxyPolicyHandle::new(
            ProxyPolicy::from_json(policy_json.as_bytes()).unwrap(),
        ),
        ..EgressConfig::default()
    };
    let (routes, _) = RouteTable::compile_input(&[
        route_direct_input("direct-ok", &["direct.example.com"]),
        route_proxy_input("catch-all", &["*"], &url, None),
    ])
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("egress.sock");
    let allowlist =
        HttpConnectPolicy::allowlist(["allowed.example.com", "direct.example.com"]).unwrap();
    let mut broker = Broker::bind_with_routes(
        &sock,
        allowlist,
        Arc::new(routes.clone()),
        None,
        None,
        Arc::new(egress.clone()),
    )
    .await
    .unwrap();

    // Unlisted host is denied by NetworkSpec before proxy is ever contacted
    let mut denied = UnixStream::connect(&sock).await.unwrap();
    denied
        .write_all(b"CONNECT unlisted.example.com:443 HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let mut resp = String::new();
    denied.read_to_string(&mut resp).await.unwrap();
    assert!(resp.starts_with("HTTP/1.1 403"));
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // Hard-blocked names never match `*` even in open mode
    broker.policy().set(Some(HttpConnectPolicy::public_web()));
    for blocked in [
        "localhost",
        "sub.localhost",
        "metadata.google.internal",
        "metadata.goog",
        "instance-data",
    ] {
        assert!(
            matches!(routes.resolve(blocked), RouteMatch::Unrouted),
            "{blocked}"
        );
    }
    assert!(matches!(
        routes.resolve("direct.example.com"),
        RouteMatch::Direct { .. }
    ));
    assert!(matches!(
        routes.resolve("allowed.example.com"),
        RouteMatch::Proxy { .. }
    ));

    broker.shutdown().await.unwrap();
    h1.abort();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn routed_plain_http_works_in_allowlist_and_classifies_proxy_failures() {
    use base64::Engine as _;
    let expected = base64::engine::general_purpose::STANDARD.encode("httpuser:httppass");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let proxy_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let expected = expected.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let Ok(n) = sock.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&buf);
                let first = head.lines().next().unwrap_or("");
                let authed = head.lines().any(|l| {
                    l.trim()
                        .eq_ignore_ascii_case(&format!("proxy-authorization: basic {expected}"))
                });
                if !authed {
                    let _ = sock.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"corp\"\r\nContent-Length: 0\r\n\r\n").await;
                    return;
                }
                if first.contains("/acl-denied") {
                    let _ = sock.write_all(b"HTTP/1.1 403 Forbidden\r\nX-Squid-Error: ERR_ACCESS_DENIED 0\r\nContent-Length: 0\r\n\r\n").await;
                    return;
                }
                let body = format!("routed:{first}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let url = format!("http://{addr}");
    let policy_json =
        format!(r#"{{"proxies":[{{"url":"{url}","allowByName":["stg.corp.example"]}}]}}"#);
    let egress = EgressConfig {
        proxy_policy: ProxyPolicyHandle::new(
            ProxyPolicy::from_json(policy_json.as_bytes()).unwrap(),
        ),
        ..EgressConfig::default()
    };
    let (routes, _) = RouteTable::compile_input(&[route_proxy_input(
        "plain-stg",
        &["stg.corp.example"],
        &url,
        Some(("httpuser", Some("httppass"))),
    )])
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("egress.sock");
    let records = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink: AccessSink = {
        let records = records.clone();
        Arc::new(move |r| records.lock().unwrap().push(r))
    };
    let allowlist = HttpConnectPolicy::allowlist(["stg.corp.example:8080"]).unwrap();
    let mut broker = Broker::bind_with_routes(
        &sock,
        allowlist,
        Arc::new(routes),
        None,
        Some(sink),
        Arc::new(egress),
    )
    .await
    .unwrap();

    // 1. Plain HTTP on non-80 port (8080) in allowlist mode goes via forward-proxy absolute-form
    let mut c1 = UnixStream::connect(&sock).await.unwrap();
    c1.write_all(
        b"GET http://stg.corp.example:8080/hello HTTP/1.1\r\nHost: stg.corp.example:8080\r\n\r\n",
    )
    .await
    .unwrap();
    let mut r1 = String::new();
    c1.read_to_string(&mut r1).await.unwrap();
    assert!(
        r1.contains("routed:GET http://stg.corp.example:8080/hello"),
        "{r1}"
    );

    // 2. Proxy ACL 403 (X-Squid-Error) recorded as Denied with proxy_refused
    let mut c2 = UnixStream::connect(&sock).await.unwrap();
    c2.write_all(b"GET http://stg.corp.example:8080/acl-denied HTTP/1.1\r\nHost: stg.corp.example:8080\r\n\r\n")
        .await
        .unwrap();
    let mut r2 = String::new();
    c2.read_to_string(&mut r2).await.unwrap();
    assert!(r2.starts_with("HTTP/1.1 502"), "{r2}");

    broker.shutdown().await.unwrap();
    proxy_task.abort();
    let recs = records.lock().unwrap();
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].decision, AccessDecision::Allowed);
    assert_eq!(recs[0].route.as_deref(), Some("plain-stg"));
    assert_eq!(recs[1].decision, AccessDecision::Denied);
    assert_eq!(recs[1].route.as_deref(), Some("plain-stg"));
    assert_eq!(recs[1].reason.as_deref(), Some("proxy_refused"));
}

#[tokio::test]
async fn https_proxy_with_custom_ca_file_tunnels_by_name() {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, KeyUsagePurpose};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
    use tokio_rustls::TlsAcceptor;

    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "Test Proxy CA");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    let ca_key = KeyPair::generate().unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::CertifiedIssuer::self_signed(ca_params, ca_key).unwrap();

    let server_key = KeyPair::generate().unwrap();
    let mut server_params = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    server_params
        .distinguished_name
        .push(DnType::CommonName, "127.0.0.1");
    let server_cert = server_params.signed_by(&server_key, &issuer).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let ca_file = dir.path().join("proxy-ca.pem");
    std::fs::write(&ca_file, ca_cert.pem()).unwrap();

    let cert_der = CertificateDer::from_pem_slice(server_cert.pem().as_bytes()).unwrap();
    let key_der = PrivateKeyDer::from_pem_slice(server_key.serialize_pem().as_bytes()).unwrap();
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls_server = Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap(),
    );
    let acceptor = TlsAcceptor::from(tls_server);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let proxy_task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(tcp).await.unwrap();
        let mut buf = [0u8; 512];
        let n = tls.read(&mut buf).await.unwrap();
        assert!(
            std::str::from_utf8(&buf[..n])
                .unwrap()
                .starts_with("CONNECT tls.stg.example:443 ")
        );
        tls.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\nTLSOK")
            .await
            .unwrap();
    });

    let url = format!("https://{addr}");
    let policy_json = serde_json::json!({
        "proxies": [{
            "url": url,
            "allowByName": ["tls.stg.example"],
            "caFile": ca_file,
        }]
    });
    let policy = ProxyPolicy::from_json(policy_json.to_string().as_bytes()).unwrap();
    let egress = EgressConfig {
        proxy_policy: ProxyPolicyHandle::new(policy),
        ..EgressConfig::default()
    };
    let (routes, _) = RouteTable::compile_input(&[route_proxy_input(
        "tls-proxy",
        &["tls.stg.example"],
        &url,
        None,
    )])
    .unwrap();
    let sock = dir.path().join("egress.sock");
    let mut broker = Broker::bind_with_routes(
        &sock,
        HttpConnectPolicy::public_web(),
        Arc::new(routes),
        None,
        None,
        Arc::new(egress),
    )
    .await
    .unwrap();
    let mut client = open_tunnel(&sock, "tls.stg.example:443").await.unwrap();
    let mut got = [0u8; 5];
    client.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"TLSOK");
    broker.shutdown().await.unwrap();
    proxy_task.await.unwrap();
}

#[test]
fn proxy_policy_canonicalizes_urls_and_enforces_scoping_and_limits() {
    // Canonicalizes uppercase, default ports, trailing slash, IPv6
    assert_eq!(
        ProxyEndpoint::parse("http://PROXY.CORP.EXAMPLE/")
            .unwrap()
            .to_string(),
        "http://proxy.corp.example:3128"
    );
    assert_eq!(
        ProxyEndpoint::parse("https://PROXY.CORP.EXAMPLE")
            .unwrap()
            .to_string(),
        "https://proxy.corp.example:443"
    );
    assert_eq!(
        ProxyEndpoint::parse("http://[::1]:3128/")
            .unwrap()
            .to_string(),
        "http://[::1]:3128"
    );
    assert!(ProxyEndpoint::parse("http://user:pass@proxy.corp:3128").is_err());

    // Policy scoping rejects * without allowWildcard: true
    let policy = ProxyPolicy::from_json(
        br#"{"proxies":[{"url":"http://proxy.corp.example:3128","allowByName":["*.stg.example.com"]}]}"#,
    )
    .unwrap();
    let (ok_routes, _) = RouteTable::compile_input(&[route_proxy_input(
        "sub",
        &["a.stg.example.com", "*.sub.stg.example.com"],
        "http://PROXY.CORP.EXAMPLE:3128/",
        None,
    )])
    .unwrap();
    assert!(ok_routes.validate_against(&policy).is_ok());

    let (bad_wildcard, _) = RouteTable::compile_input(&[route_proxy_input(
        "any",
        &["*"],
        "http://proxy.corp.example:3128",
        None,
    )])
    .unwrap();
    assert!(bad_wildcard.validate_against(&policy).is_err());

    let (outside_scope, _) = RouteTable::compile_input(&[route_proxy_input(
        "other",
        &["other.example.com"],
        "http://proxy.corp.example:3128",
        None,
    )])
    .unwrap();
    assert!(outside_scope.validate_against(&policy).is_err());

    // 200 routes fits cleanly within the 256-route cap
    let many: Vec<_> = (0..200)
        .map(|i| route_direct_input("r", &[&format!("h{i}.example.com")]))
        .collect();
    assert!(RouteTable::compile_input(&many).is_ok());
    let too_many: Vec<_> = (0..257)
        .map(|i| route_direct_input("r", &[&format!("h{i}.example.com")]))
        .collect();
    assert!(RouteTable::compile_input(&too_many).is_err());
}
