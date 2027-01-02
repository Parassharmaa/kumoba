#[test]
fn a_body_error_names_the_field_but_never_a_value() {
    let error = |body: &str| {
        super::body_error(
            &serde_json::from_str::<crate::model::SecretsRequest>(body).expect_err("refused"),
        )
    };
    assert_eq!(
        error(r#"{"secrets":"S3CRET"}"#),
        "invalid type: string, expected a sequence at line 1 column 19"
    );
    let item = error(r#"{"secrets":["S3CRET"]}"#);
    assert!(
        item.starts_with("invalid type: string, expected struct SecretSpec at line 1"),
        "{item}"
    );
    assert_eq!(
        error(r#"{"secrets":"S3CRET, expected S3CRET"}"#),
        "invalid type: string, expected a sequence at line 1 column 36"
    );
    assert_eq!(
        error(r#"{"secrets":[{"name":"S3CRET"}]}"#),
        "missing field `value` at line 1 column 29"
    );
    assert!(error(r#"{"secrets":[{"nope":1}]}"#).starts_with("unknown field `nope`, expected"),);
    assert_eq!(
        error(r#"{"secrets": S3CRET}"#),
        "the request body is not valid JSON at line 1 column 13"
    );
    assert_eq!(
        error(r#"{"secrets": ["#),
        "the request body is not valid JSON at line 1 column 13"
    );
}

use bytes::Bytes;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::{
    Request,
    body::{Frame, Incoming},
};
use std::{convert::Infallible, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

async fn relayed<F, Fut>(method: &str, guest: F) -> (Served, Arc<()>)
where
    F: FnOnce(UnixStream) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (tunnel, guest_end) = UnixStream::pair().unwrap();
    tokio::spawn(guest(guest_end));
    let keep = Arc::new(());
    let mut request = Request::builder()
        .method(method)
        .uri("/v1/preview/tok/")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let response = super::relay_response(
        tunnel,
        &mut request,
        "tok",
        "/",
        true,
        crate::preview::Access::Control,
        keep.clone(),
    )
    .await
    .unwrap();
    (serve_once(response).await, keep)
}

type Served = Result<hyper::Response<Incoming>, hyper::Error>;

async fn collect(response: Served) -> Result<Bytes, String> {
    response
        .map_err(|error| error.to_string())?
        .into_body()
        .collect()
        .await
        .map(http_body_util::Collected::to_bytes)
        .map_err(|error| error.to_string())
}

async fn released(keep: &Arc<()>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while Arc::strong_count(keep) > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the activity guard outlives the response");
}

async fn next_data(body: &mut Incoming) -> Option<Bytes> {
    loop {
        if let Ok(data) = body.frame().await?.ok()?.into_data() {
            return Some(data);
        }
    }
}

#[tokio::test]
async fn a_preview_response_over_a_mebibyte_arrives_whole() {
    let size = 3 * 1024 * 1024;
    let (response, _) = relayed("GET", move |mut guest: UnixStream| async move {
        let head = format!(
            "HTTP/1.0 200 OK\r\ncontent-type: text/javascript\r\ncontent-length: {size}\r\n\r\n"
        );
        guest.write_all(head.as_bytes()).await.unwrap();
        guest.write_all(&vec![b'j'; size]).await.unwrap();
    })
    .await;
    let response = response.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers().get("content-length").unwrap(),
        &size.to_string()
    );
    assert_eq!(collect(Ok(response)).await.unwrap().len(), size);
}

#[tokio::test]
async fn a_preview_response_cut_short_fails_at_the_client() {
    let (response, _) = relayed("GET", |mut guest: UnixStream| async move {
        guest
            .write_all(b"HTTP/1.0 200 OK\r\ncontent-length: 100\r\n\r\nonly ten b")
            .await
            .unwrap();
    })
    .await;
    assert!(collect(response).await.is_err());
}

#[tokio::test]
async fn a_preview_response_without_a_length_runs_until_the_guest_closes() {
    let (response, _) = relayed("GET", |mut guest: UnixStream| async move {
        guest
            .write_all(b"HTTP/1.0 200 OK\r\ncontent-type: text/plain\r\n\r\nfirst ")
            .await
            .unwrap();
        guest.write_all(b"second").await.unwrap();
    })
    .await;
    assert_eq!(collect(response).await.unwrap(), "first second");
}

#[tokio::test]
async fn server_sent_events_reach_the_client_as_they_are_sent() {
    let (send_more, mut more) = tokio::sync::mpsc::channel::<&'static [u8]>(1);
    let (closed, client_gone) = tokio::sync::oneshot::channel::<()>();
    let (response, keep) = tokio::time::timeout(
        Duration::from_secs(5),
        relayed("GET", move |mut guest: UnixStream| async move {
            guest
                .write_all(
                    b"HTTP/1.0 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: one\n\n",
                )
                .await
                .unwrap();
            let event = more.recv().await.unwrap();
            guest.write_all(event).await.unwrap();
            let mut probe = [0u8; 1];
            if guest.read(&mut probe).await.unwrap_or(0) == 0 {
                let _ = closed.send(());
            }
        }),
    )
    .await
    .expect("the response head waits for the whole stream");
    let mut body = response.unwrap().into_body();
    let first = tokio::time::timeout(Duration::from_secs(5), next_data(&mut body))
        .await
        .expect("the first event waits for the whole stream");
    assert_eq!(first.as_deref(), Some(&b"data: one\n\n"[..]));
    assert_eq!(Arc::strong_count(&keep), 2);
    send_more.send(b"data: two\n\n").await.unwrap();
    let second = tokio::time::timeout(Duration::from_secs(5), next_data(&mut body))
        .await
        .unwrap();
    assert_eq!(second.as_deref(), Some(&b"data: two\n\n"[..]));
    drop(body);
    tokio::time::timeout(Duration::from_secs(5), client_gone)
        .await
        .expect("the guest connection outlives the client")
        .unwrap();
    released(&keep).await;
}

#[tokio::test]
async fn the_activity_guard_is_held_until_the_body_is_sent() {
    let (release, wait) = tokio::sync::oneshot::channel::<()>();
    let (response, keep) = relayed("GET", move |mut guest: UnixStream| async move {
        guest
            .write_all(b"HTTP/1.0 200 OK\r\ncontent-length: 4\r\n\r\nab")
            .await
            .unwrap();
        let _ = wait.await;
        guest.write_all(b"cd").await.unwrap();
    })
    .await;
    assert_eq!(Arc::strong_count(&keep), 2);
    release.send(()).unwrap();
    assert_eq!(collect(response).await.unwrap(), "abcd");
    released(&keep).await;
}

#[tokio::test]
async fn a_head_or_no_content_answer_does_not_wait_for_a_body() {
    for (method, head) in [
        (
            "HEAD",
            &b"HTTP/1.0 200 OK\r\ncontent-length: 512\r\n\r\n"[..],
        ),
        ("GET", &b"HTTP/1.0 204 No Content\r\n\r\n"[..]),
        (
            "GET",
            &b"HTTP/1.0 304 Not Modified\r\ncontent-length: 512\r\n\r\n"[..],
        ),
    ] {
        let (response, _) = tokio::time::timeout(
            Duration::from_secs(5),
            relayed(method, move |mut guest: UnixStream| async move {
                guest.write_all(head).await.unwrap();
                std::future::pending::<()>().await;
            }),
        )
        .await
        .expect("a bodyless answer waits for a body");
        assert!(collect(response).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_preview_upgrade_relays_both_ways_and_holds_the_guard() {
    use hyper_util::rt::TokioIo;
    let (tunnel, mut guest) = UnixStream::pair().unwrap();
    tokio::spawn(async move {
        guest
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nconnection: Upgrade\r\nupgrade: websocket\r\n\r\n")
            .await
            .unwrap();
        let mut frame = [0u8; 4];
        guest.read_exact(&mut frame).await.unwrap();
        guest.write_all(&frame).await.unwrap();
    });
    let keep = Arc::new(());
    let held = keep.clone();
    let tunnel = std::sync::Mutex::new(Some(tunnel));
    let (client_io, server_io) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        let service = hyper::service::service_fn(move |mut request: Request<Incoming>| {
            let tunnel = tunnel.lock().unwrap().take().unwrap();
            let held = held.clone();
            async move {
                super::relay_response(
                    tunnel,
                    &mut request,
                    "tok",
                    "/",
                    true,
                    crate::preview::Access::Control,
                    held,
                )
                .await
                .map_err(|error| error.to_string())
            }
        });
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(server_io), service)
            .with_upgrades()
            .await;
    });
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(client_io))
        .await
        .unwrap();
    tokio::spawn(connection.with_upgrades());
    let response = sender
        .send_request(
            Request::get("/v1/preview/tok/")
                .header("connection", "Upgrade")
                .header("upgrade", "websocket")
                .body(http_body_util::Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 101);
    assert_eq!(response.headers().get("upgrade").unwrap(), "websocket");
    let mut upgraded = TokioIo::new(hyper::upgrade::on(response).await.unwrap());
    upgraded.write_all(b"ping").await.unwrap();
    let mut echoed = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(5), upgraded.read_exact(&mut echoed))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&echoed, b"ping");
    assert_eq!(Arc::strong_count(&keep), 2);
    drop(upgraded);
    released(&keep).await;
}

#[tokio::test(start_paused = true)]
async fn a_guest_that_goes_quiet_mid_body_fails_at_the_client() {
    let (response, keep) = relayed("GET", |mut guest: UnixStream| async move {
        guest
            .write_all(b"HTTP/1.0 200 OK\r\ncontent-type: text/plain\r\n\r\nsome")
            .await
            .unwrap();
        std::future::pending::<()>().await;
    })
    .await;
    assert!(collect(response).await.is_err());
    released(&keep).await;
}

#[tokio::test(start_paused = true)]
async fn a_guest_that_trickles_its_head_times_out() {
    let (tunnel, mut guest) = UnixStream::pair().unwrap();
    tokio::spawn(async move {
        guest.write_all(b"HTTP/1.0 200 OK\r\n").await.unwrap();
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if guest.write_all(b"x-slow: 1\r\n").await.is_err() {
                return;
            }
        }
    });
    let mut request = Request::get("/v1/preview/tok/")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let started = tokio::time::Instant::now();
    let error = super::relay_response(
        tunnel,
        &mut request,
        "tok",
        "/",
        true,
        crate::preview::Access::Control,
        (),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status(), 504);
    assert!(started.elapsed() <= Duration::from_secs(60));
}

async fn guest_receives<B>(mut request: Request<B>) -> (u16, String)
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let (tunnel, mut guest) = UnixStream::pair().unwrap();
    let reader = tokio::spawn(async move {
        let mut received = Vec::new();
        guest.read_to_end(&mut received).await.map(|_| received)
    });
    let status = match super::forward_request(
        &mut request,
        || async { Ok(tunnel) },
        "/submit",
        8080,
    )
    .await
    {
        Ok(mut tunnel) => {
            tunnel.shutdown().await.unwrap();
            200
        }
        Err(error) => error.status(),
    };
    let received = reader.await.unwrap().unwrap();
    (status, String::from_utf8(received).unwrap())
}

async fn connected_after<B>(mut request: Request<B>) -> (u16, Option<Duration>)
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let started = tokio::time::Instant::now();
    let connected = Arc::new(std::sync::Mutex::new(None));
    let record = connected.clone();
    let connect = || async move {
        *record.lock().unwrap() = Some(started.elapsed());
        let (tunnel, mut guest) = UnixStream::pair().unwrap();
        tokio::spawn(async move {
            let mut sink = Vec::new();
            let _ = guest.read_to_end(&mut sink).await;
        });
        Ok(tunnel)
    };
    let status = match super::forward_request(&mut request, connect, "/submit", 8080).await {
        Ok(_) => 200,
        Err(error) => error.status(),
    };
    let at = *connected.lock().unwrap();
    (status, at)
}

#[tokio::test]
async fn a_preview_connects_to_the_guest_only_once_the_body_has_arrived() {
    let (sender, body) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, Infallible>>(1);
    tokio::spawn(async move {
        sender
            .send(Ok(Frame::data(Bytes::from_static(b"name="))))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        sender
            .send(Ok(Frame::data(Bytes::from_static(b"a"))))
            .await
            .unwrap();
    });
    let request = Request::post("/v1/preview/tok/submit")
        .body(StreamBody::new(
            tokio_stream::wrappers::ReceiverStream::new(body),
        ))
        .unwrap();
    let (status, at) = connected_after(request).await;
    assert_eq!(status, 200);
    assert!(
        at.expect("connected") >= Duration::from_millis(300),
        "{at:?}"
    );
}

#[tokio::test]
async fn a_preview_body_over_the_cap_never_opens_a_guest_connection() {
    let half: &'static [u8] = vec![b'x'; super::PREVIEW_REQUEST_LIMIT / 2 + 1].leak();
    let request = Request::post("/v1/preview/tok/submit")
        .body(chunks(vec![half, half]))
        .unwrap();
    assert_eq!(connected_after(request).await, (413, None));
}

fn chunks(
    parts: Vec<&'static [u8]>,
) -> StreamBody<impl tokio_stream::Stream<Item = Result<Frame<Bytes>, Infallible>> + Unpin> {
    StreamBody::new(tokio_stream::iter(
        parts
            .into_iter()
            .map(|part| Ok(Frame::data(Bytes::from_static(part)))),
    ))
}

#[tokio::test]
async fn a_preview_post_reaches_the_guest_with_its_body() {
    let request = Request::post("/v1/preview/tok/submit")
        .header("content-type", "application/json")
        .header("content-length", "12")
        .body(Full::new(Bytes::from_static(b"{\"name\":\"a\"}")))
        .unwrap();
    assert_eq!(
        guest_receives(request).await,
        (
            200,
            "POST /submit HTTP/1.0\r\ncontent-type: application/json\r\ncontent-length: 12\r\nhost: 127.0.0.1:8080\r\n\r\n{\"name\":\"a\"}".into()
        )
    );
}

#[tokio::test]
async fn a_chunked_preview_body_reaches_the_guest_with_a_fixed_length() {
    let request = Request::put("/v1/preview/tok/submit")
        .header("transfer-encoding", "chunked")
        .body(chunks(vec![b"one ", b"two ", b"three"]))
        .unwrap();
    assert_eq!(
        guest_receives(request).await,
        (
            200,
            "PUT /submit HTTP/1.0\r\ncontent-length: 13\r\nhost: 127.0.0.1:8080\r\n\r\none two three".into()
        )
    );
}

#[tokio::test]
async fn an_empty_preview_post_still_says_it_has_no_body() {
    let request = Request::post("/v1/preview/tok/submit")
        .header("content-length", "0")
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(
        guest_receives(request).await,
        (
            200,
            "POST /submit HTTP/1.0\r\ncontent-length: 0\r\nhost: 127.0.0.1:8080\r\n\r\n".into()
        )
    );
}

#[tokio::test]
async fn a_preview_get_is_relayed_without_a_length() {
    let request = Request::get("/v1/preview/tok/submit")
        .header("accept", "text/html")
        .header("connection", "keep-alive")
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(
        guest_receives(request).await,
        (
            200,
            "GET /submit HTTP/1.0\r\naccept: text/html\r\nhost: 127.0.0.1:8080\r\n\r\n".into()
        )
    );
}

#[tokio::test]
async fn a_preview_upgrade_is_relayed_without_reading_a_body() {
    let request = Request::get("/v1/preview/tok/submit")
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("sec-websocket-version", "13")
        .body(chunks(vec![b"not a body"]))
        .unwrap();
    assert_eq!(
        guest_receives(request).await,
        (
            200,
            "GET /submit HTTP/1.1\r\nconnection: Upgrade\r\nupgrade: websocket\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\nsec-websocket-version: 13\r\nhost: 127.0.0.1:8080\r\n\r\n".into()
        )
    );
}

#[tokio::test]
async fn a_preview_body_over_the_cap_is_refused_before_the_guest_sees_it() {
    let limit = super::PREVIEW_REQUEST_LIMIT;
    let whole = Request::post("/v1/preview/tok/submit")
        .body(Full::new(Bytes::from(vec![b'x'; limit + 1])))
        .unwrap();
    assert_eq!(guest_receives(whole).await, (413, String::new()));
    let half: &'static [u8] = vec![b'x'; limit / 2 + 1].leak();
    let streamed = Request::post("/v1/preview/tok/submit")
        .body(chunks(vec![half, half]))
        .unwrap();
    assert_eq!(guest_receives(streamed).await, (413, String::new()));
    let exact = Request::post("/v1/preview/tok/submit")
        .body(Full::new(Bytes::from(vec![b'x'; limit])))
        .unwrap();
    let (status, received) = guest_receives(exact).await;
    assert_eq!(status, 200);
    assert!(received.ends_with(&"x".repeat(limit)));
}

#[tokio::test]
async fn a_guest_that_answers_before_reading_the_body_is_still_heard() {
    let (tunnel, mut guest) = UnixStream::pair().unwrap();
    tokio::spawn(async move {
        let mut head = [0u8; 64];
        guest.read_exact(&mut head).await.unwrap();
        guest
            .write_all(b"HTTP/1.0 401 Unauthorized\r\ncontent-length: 0\r\n\r\n")
            .await
            .unwrap();
    });
    let mut request = Request::post("/v1/preview/tok/submit")
        .body(Full::new(Bytes::from(vec![b'x'; 1024 * 1024])))
        .unwrap();
    let mut tunnel = super::forward_request(&mut request, || async { Ok(tunnel) }, "/submit", 8080)
        .await
        .unwrap();
    let (head, _) = super::read_head(&mut tunnel).await.unwrap();
    assert!(head.starts_with(b"HTTP/1.0 401 "));
}

#[tokio::test]
async fn a_web_server_in_the_guest_reads_the_relayed_body() {
    use hyper_util::rt::TokioIo;
    let (tunnel, guest) = UnixStream::pair().unwrap();
    let server = tokio::spawn(async move {
        let echo = hyper::service::service_fn(|request: Request<Incoming>| async move {
            let body = request.into_body().collect().await?.to_bytes();
            Ok::<_, hyper::Error>(hyper::Response::new(Full::new(body)))
        });
        hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(guest), echo)
            .await
    });
    let mut request = Request::post("/v1/preview/tok/submit")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(chunks(vec![b"name=a", b"&note=b"]))
        .unwrap();
    let mut tunnel = super::forward_request(&mut request, || async { Ok(tunnel) }, "/submit", 8080)
        .await
        .unwrap();
    let mut response = Vec::new();
    tunnel.read_to_end(&mut response).await.unwrap();
    server.await.unwrap().unwrap();
    assert!(
        String::from_utf8(response)
            .unwrap()
            .ends_with("\r\n\r\nname=a&note=b"),
    );
}

async fn connect(
    service: Arc<crate::service::Service>,
) -> (
    hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    tokio::task::JoinHandle<hyper::Result<()>>,
) {
    connect_listener(service, super::Listener::Api).await
}

async fn connect_listener(
    service: Arc<crate::service::Service>,
    listener: super::Listener,
) -> (
    hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    tokio::task::JoinHandle<hyper::Result<()>>,
) {
    use hyper_util::rt::TokioIo;
    let (server, client) = UnixStream::pair().unwrap();
    crate::listen::serve(
        server,
        Arc::new(super::Api {
            service,
            tokens: Arc::new(crate::tokens::Tokens::fixed(b"token")),
        }),
        listener,
        crate::listen::Limits::default(),
    );
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(client))
        .await
        .unwrap();
    (sender, tokio::spawn(connection))
}

async fn reply(
    sender: &mut hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    request: Request<Full<Bytes>>,
) -> (u16, Option<String>, serde_json::Value) {
    sender.ready().await.unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status().as_u16();
    let retry = response
        .headers()
        .get(hyper::header::RETRY_AFTER)
        .map(|value| value.to_str().unwrap().to_string());
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, retry, serde_json::from_slice(&body).unwrap())
}

fn sandbox_dirs(daemon: &crate::testing::Daemon) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(daemon.state_dir().join("sandboxes"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn an_exec_error_event_carries_the_reason_behind_its_code() {
    use crate::service::ApiError;
    use serde_json::json;
    let stopped = super::error_event(&ApiError::Sandbox(kumoba::Error::NotRunning));
    assert_eq!(
        (&stopped["type"], &stopped["error"], &stopped["reason"]),
        (&json!("error"), &json!("conflict"), &json!("not_started"))
    );
    let lost = super::error_event(&ApiError::Sandbox(kumoba::Error::OutcomeUnknown(
        "worker exited during execution".into(),
    )));
    assert_eq!(
        (&lost["error"], &lost["reason"]),
        (&json!("internal"), &json!("outcome_unknown"))
    );
    let guest = super::error_event(&ApiError::Sandbox(kumoba::Error::Guest("no".into())));
    assert_eq!(guest["error"], "guest_error");
    assert!(guest.get("reason").is_none(), "{guest}");
}

#[tokio::test]
async fn a_failed_boot_quotes_the_worker_log_and_names_it_only_while_it_exists() {
    let daemon =
        crate::testing::Daemon::with_failing_worker("kumoba-worker: the hypervisor refused", 125);
    let runtime = daemon.runtime().await;
    let service = daemon.service(runtime).await;
    let (mut sender, _connection) = connect(service).await;
    for (path, body) in [
        ("/v1/sandboxes", r#"{"image":"default","start":true}"#),
        ("/v1/run", r#"{"argv":["true"]}"#),
    ] {
        let (status, _, error) = reply(&mut sender, json_request("POST", path, body)).await;
        assert_eq!(status, 500, "{error}");
        assert_eq!(error["error"], "internal");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("exit code 125"), "{message}");
        assert!(
            message.ends_with("\nkumoba-worker: the hypervisor refused"),
            "{message}"
        );
        assert!(!message.contains("worker.log"), "{message}");
    }
    assert_eq!(sandbox_dirs(&daemon), Vec::<String>::new());

    let (_, _, created) = reply(
        &mut sender,
        json_request("POST", "/v1/sandboxes", r#"{"image":"default"}"#),
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let (status, _, error) = reply(
        &mut sender,
        json_request("POST", &format!("/v1/sandboxes/{id}/start"), ""),
    )
    .await;
    assert_eq!(status, 500, "{error}");
    assert_eq!(error["error"], "internal");
    let message = error["message"].as_str().unwrap();
    let log = daemon
        .state_dir()
        .join("sandboxes")
        .join(id)
        .join("worker.log");
    assert!(log.exists());
    assert!(message.contains("exit code 125"), "{message}");
    assert!(message.contains(&log.display().to_string()), "{message}");
    assert!(
        message.ends_with("\nkumoba-worker: the hypervisor refused"),
        "{message}"
    );
}

#[tokio::test]
async fn a_worker_that_dies_before_reading_its_config_still_explains_itself() {
    let daemon = crate::testing::Daemon::with_worker_dying_at_once("ld: library not loaded", 6);
    let runtime = daemon.runtime().await;
    let service = daemon.service(runtime).await;
    let (mut sender, _connection) = connect(service).await;
    let (status, _, error) = reply(
        &mut sender,
        json_request(
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","start":true}"#,
        ),
    )
    .await;
    assert_eq!(status, 500, "{error}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("exit code 6"), "{message}");
    assert!(message.ends_with("\nld: library not loaded"), "{message}");
}

async fn leaves_no_sandbox_when_the_client_disconnects_during_boot(path: &str, body: &'static str) {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime().await;
    let service = daemon.service(runtime.clone()).await;
    let (mut sender, connection) = connect(service).await;
    let request = json_request("POST", path, body);
    let response = tokio::spawn(async move {
        let response = sender.send_request(request).await?;
        response.into_body().collect().await.map(|_| ())
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while runtime.list().await.unwrap().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{path} never created a sandbox"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        runtime.list().await.unwrap().len(),
        1,
        "the sandbox must still be booting when the client leaves"
    );
    response.abort();
    connection.abort();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !runtime.list().await.unwrap().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the sandbox outlived the disconnected {path}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(runtime.capacity().running, 0);
    assert_eq!(runtime.capacity().memory_mib_in_use, 0);
}

#[tokio::test]
async fn run_deletes_its_sandbox_when_the_client_disconnects_during_boot() {
    leaves_no_sandbox_when_the_client_disconnects_during_boot(
        "/v1/run",
        r#"{"argv":["true"],"network":{"mode":"blocked"}}"#,
    )
    .await;
}

#[tokio::test]
async fn create_with_start_deletes_its_sandbox_when_the_client_disconnects_during_boot() {
    leaves_no_sandbox_when_the_client_disconnects_during_boot(
        "/v1/sandboxes",
        r#"{"image":"default","start":true,"network":{"mode":"blocked"}}"#,
    )
    .await;
}

fn bytes_request(method: &str, path: &str, body: Vec<u8>) -> Request<Full<Bytes>> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer token")
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

fn reforge(archive: &[u8], change: impl FnOnce(&mut serde_json::Value)) -> Vec<u8> {
    use sha2::Digest;
    let length = usize::try_from(u32::from_be_bytes(archive[20..24].try_into().unwrap())).unwrap();
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&archive[24..24 + length]).unwrap();
    change(&mut manifest["host"]);
    let manifest = serde_json::to_vec(&manifest).unwrap();
    let mut forged = archive[..20].to_vec();
    forged.extend_from_slice(&u32::try_from(manifest.len()).unwrap().to_be_bytes());
    forged.extend_from_slice(&manifest);
    forged.extend_from_slice(&archive[24 + length..archive.len() - 32]);
    let digest = sha2::Sha256::digest(&forged);
    forged.extend_from_slice(&digest);
    forged
}

async fn export_bytes(service: &crate::service::Service, id: &str) -> (Vec<u8>, u64) {
    let (mut export, _operation, marker) = service.export(id).await.unwrap();
    let mut bytes = Vec::new();
    while let Some(chunk) = export.next().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    (bytes, marker)
}

#[tokio::test]
async fn an_import_keeps_the_clocks_and_refuses_forged_settings() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let created = service
        .create(
            serde_json::from_str(r#"{"image":"default","autoDeleteMinutes":1}"#).unwrap(),
            false,
        )
        .await
        .unwrap();
    let entry = service.entry(&created.meta.id).await.unwrap();
    let stopped = crate::service::now_ms() - 2 * 60_000;
    {
        let mut meta = entry.meta.lock().unwrap();
        meta.created_at_ms = stopped - 60_000;
        meta.started_at_ms = Some(stopped - 30_000);
        meta.stopped_at_ms = Some(stopped);
    }
    let (archive, marker) = export_bytes(&service, &created.meta.id).await;
    assert_eq!(marker, stopped);
    let imported = service.import(&archive[..], None).await.unwrap();
    assert_eq!(imported.meta.created_at_ms, stopped - 60_000);
    assert_eq!(imported.meta.stopped_at_ms, Some(stopped));
    let copy = service.entry(&imported.meta.id).await.unwrap();
    assert_eq!(
        crate::service::reap_action(
            kumoba::State::Stopped,
            &copy.meta(),
            copy.snapshot(),
            crate::service::now_ms()
        ),
        Some(crate::service::ReapAction::Delete)
    );

    let before = sandbox_dirs(&daemon);
    for (name, change) in [
        ("label key", serde_json::json!({"labels": {"a:b": "c"}})),
        ("image", serde_json::json!({"image": ""})),
        ("unknown field", serde_json::json!({"path": "/etc/passwd"})),
        (
            "network",
            serde_json::json!({"network": {"mode": "everything"}}),
        ),
    ] {
        let forged = reforge(&archive, |host| {
            for (key, value) in change.as_object().unwrap() {
                host[key] = value.clone();
            }
        });
        let result = service.import(&forged[..], None).await;
        assert!(
            matches!(&result, Err(error) if error.status() == 400),
            "{name}: {:?}",
            result.err()
        );
        assert_eq!(sandbox_dirs(&daemon), before, "{name}");
    }
}

#[tokio::test]
async fn disk_move_revision_is_mandatory_when_requested_and_needs_a_stop_marker() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let created = service
        .create(
            serde_json::from_str(r#"{"image":"default"}"#).unwrap(),
            false,
        )
        .await
        .unwrap();
    let id = &created.meta.id;
    let revision = crate::service::transfer::revision(&created.meta);
    let (mut sender, _connection) = connect(service.clone()).await;
    for (query, expected) in [
        (format!("ifRevision={revision}"), 400),
        ("ifStoppedAtMs=0&ifRevision=stale".to_owned(), 409),
        (format!("ifStoppedAtMs=0&ifRevision={revision}"), 200),
    ] {
        let (status, _, body) = reply(
            &mut sender,
            json_request("DELETE", &format!("/v1/sandboxes/{id}?{query}"), ""),
        )
        .await;
        assert_eq!(status, expected, "{body}");
        assert_eq!(service.entry(id).await.is_ok(), expected != 200);
    }
}

#[tokio::test]
async fn a_sandbox_changed_after_its_export_is_not_deleted_by_the_move() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let created = service
        .create(
            serde_json::from_str(r#"{"image":"default"}"#).unwrap(),
            false,
        )
        .await
        .unwrap();
    let id = created.meta.id.clone();
    let (exporting, operation, marker) = service.export(&id).await.unwrap();
    assert_eq!(marker, 0);
    let busy = service.delete(&id).await;
    assert!(
        matches!(&busy, Err(error) if error.status() == 409),
        "{:?}",
        busy.err()
    );
    let busy = service.delete_unchanged(&id, marker, None).await;
    assert!(matches!(&busy, Err(error) if error.status() == 409));
    drop((exporting, operation));
    tokio::time::sleep(Duration::from_millis(100)).await;

    service
        .entry(&id)
        .await
        .unwrap()
        .meta
        .lock()
        .unwrap()
        .stopped_at_ms = Some(crate::service::now_ms());
    let (mut sender, _connection) = connect(service.clone()).await;
    let (status, _, body) = reply(
        &mut sender,
        json_request(
            "DELETE",
            &format!("/v1/sandboxes/{id}?ifStoppedAtMs={marker}"),
            "",
        ),
    )
    .await;
    assert_eq!(status, 409, "{body}");
    assert!(service.entry(&id).await.is_ok());
    let current = crate::model::stop_marker(&service.entry(&id).await.unwrap().meta());
    let (status, _, _) = reply(
        &mut sender,
        json_request(
            "DELETE",
            &format!("/v1/sandboxes/{id}?ifStoppedAtMs={current}"),
            "",
        ),
    )
    .await;
    assert_eq!(status, 200);
    assert!(service.entry(&id).await.is_err());
}

#[tokio::test]
async fn a_refused_import_answers_its_error_while_the_body_is_still_coming() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    service.set_drain(crate::service::Drain::On { strict: false });
    let (mut sender, _connection) = connect(service).await;
    let large = vec![7u8; 8 * 1024 * 1024];
    let (status, _, body) = reply(
        &mut sender,
        bytes_request("POST", "/v1/sandboxes/import", large),
    )
    .await;
    assert_eq!((status, body["error"].as_str()), (409, Some("draining")));
}

#[tokio::test]
async fn a_stopped_sandbox_moves_through_export_and_import_with_its_settings() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let created = service
        .create(
            serde_json::from_str(
                r#"{"image":"default","labels":{"team":"a"},"autoStopMinutes":5,"autoDeleteMinutes":60,"network":{"mode":"allowlist","hosts":["pypi.org"]}}"#,
            )
            .unwrap(),
            false,
        )
        .await
        .unwrap();
    let (mut sender, _connection) = connect(service.clone()).await;
    let response = sender
        .send_request(bytes_request(
            "GET",
            &format!("/v1/sandboxes/{}/export", created.meta.id),
            Vec::new(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], super::ARCHIVE_TYPE);
    let declared: u64 = response.headers()["content-length"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    let archive = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(archive.len() as u64, declared);

    let mut damaged = archive.to_vec();
    let last = damaged.len() - 1;
    damaged[last] ^= 1;
    let before = sandbox_dirs(&daemon);
    let (status, _, body) = reply(
        &mut sender,
        bytes_request("POST", "/v1/sandboxes/import", damaged),
    )
    .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("invalid_request"))
    );
    assert_eq!(sandbox_dirs(&daemon), before);
    let (mut sender, _connection) = connect(service.clone()).await;

    let (status, _, imported) = reply(
        &mut sender,
        bytes_request(
            "POST",
            "/v1/sandboxes/import?host=ignored",
            archive.to_vec(),
        ),
    )
    .await;
    assert_eq!(status, 200, "{imported}");
    assert_ne!(imported["id"], created.meta.id.as_str());
    assert_eq!(imported["state"], "stopped");
    assert_eq!(imported["labels"], serde_json::json!({"team": "a"}));
    assert_eq!(imported["autoStopMinutes"], 5);
    assert_eq!(imported["autoDeleteMinutes"], 60);
    assert_eq!(
        imported["network"],
        serde_json::json!({"mode": "allowlist", "hosts": ["pypi.org"]})
    );
    assert_eq!(imported["image"], "default");
    let page = service.events_page(None, 100).await.unwrap();
    assert!(page.events.iter().any(|event| {
        let event = serde_json::to_value(event).unwrap();
        event["sandboxId"] == imported["id"] && event["type"] == "created"
    }));

    service.set_drain(crate::service::Drain::On { strict: false });
    let (status, _, body) = reply(
        &mut sender,
        bytes_request("POST", "/v1/sandboxes/import", archive.to_vec()),
    )
    .await;
    assert_eq!((status, body["error"].as_str()), (409, Some("draining")));
}

#[tokio::test]
async fn create_with_start_at_the_limit_is_refused_before_any_disk_is_copied() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime_with(Duration::from_secs(60), 1).await;
    let service = daemon.service(runtime.clone()).await;
    let holder = service
        .create(
            serde_json::from_str(r#"{"image":"default"}"#).unwrap(),
            false,
        )
        .await
        .unwrap();
    let _slot = runtime
        .reserve(&kumoba::SandboxConfig::new(daemon.image()), Duration::ZERO)
        .await
        .unwrap();
    std::fs::remove_file(daemon.image()).unwrap();
    let before = sandbox_dirs(&daemon);
    assert_eq!(before, std::slice::from_ref(&holder.meta.id));
    let (mut sender, _connection) = connect(service).await;
    for (path, body) in [
        (
            "/v1/sandboxes",
            r#"{"image":"default","start":true,"network":{"mode":"blocked"}}"#,
        ),
        (
            "/v1/run",
            r#"{"argv":["true"],"network":{"mode":"blocked"}}"#,
        ),
    ] {
        let begun = std::time::Instant::now();
        let (status, retry, body) = reply(&mut sender, json_request("POST", path, body)).await;
        assert!(begun.elapsed() < Duration::from_secs(1), "{path}");
        assert_eq!(status, 429, "{path}: {body}");
        assert_eq!(body["error"], "capacity", "{path}");
        assert_eq!(retry.as_deref(), Some("5"), "{path}");
        assert_eq!(sandbox_dirs(&daemon), before, "{path} left a disk behind");
    }
    let (status, retry, body) = reply(
        &mut sender,
        json_request(
            "POST",
            &format!("/v1/sandboxes/{}/start", holder.meta.id),
            "",
        ),
    )
    .await;
    assert_eq!((status, retry.as_deref()), (429, Some("5")), "{body}");
    assert_eq!(body["error"], "capacity");
}

#[tokio::test]
async fn a_memory_budget_refuses_a_create_that_would_overrun_it_before_any_disk_is_copied() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon
        .runtime_within(Duration::from_secs(60), 8, Some(16 * 1024 - 2 * 1024))
        .await;
    let service = daemon.service(runtime.clone()).await;
    let mut held = Vec::new();
    for memory_mib in [4096, 4096, 6144] {
        let mut config = kumoba::SandboxConfig::new(daemon.image());
        config.memory_mib = memory_mib;
        held.push(runtime.reserve(&config, Duration::ZERO).await.unwrap());
    }
    let (mut sender, _connection) = connect(service).await;
    let (_, _, capacity) = reply(&mut sender, json_request("GET", "/v1/capacity", "")).await;
    assert_eq!(
        (
            capacity["running"].clone(),
            capacity["maxRunning"].clone(),
            capacity["memoryMibInUse"].clone(),
            capacity["memoryMibBudget"].clone()
        ),
        (3.into(), 8.into(), 14336.into(), 14336.into())
    );
    for (path, body) in [
        (
            "/v1/sandboxes",
            r#"{"image":"default","memoryMib":4096,"start":true,"network":{"mode":"blocked"}}"#,
        ),
        (
            "/v1/run",
            r#"{"argv":["true"],"memoryMib":4096,"network":{"mode":"blocked"}}"#,
        ),
    ] {
        let begun = std::time::Instant::now();
        let (status, retry, body) = reply(&mut sender, json_request("POST", path, body)).await;
        assert!(begun.elapsed() < Duration::from_secs(1), "{path}");
        assert_eq!(status, 429, "{path}: {body}");
        assert_eq!(body["error"], "capacity", "{path}");
        assert_eq!(retry.as_deref(), Some("5"), "{path}");
        assert!(
            sandbox_dirs(&daemon).is_empty(),
            "{path} left a disk behind"
        );
    }
    for body in [
        r#"{"image":"default","memoryMib":16384,"start":true,"waitMs":60000,"network":{"mode":"blocked"}}"#,
        r#"{"image":"default","memoryMib":16384}"#,
    ] {
        let begun = std::time::Instant::now();
        let (status, retry, body) =
            reply(&mut sender, json_request("POST", "/v1/sandboxes", body)).await;
        assert!(begun.elapsed() < Duration::from_secs(1));
        assert_eq!(
            (status, body["error"].as_str(), retry),
            (422, Some("exceeds_host_memory"), None),
            "{body}"
        );
        assert!(
            body["message"].as_str().unwrap().contains("14336 MiB"),
            "{body}"
        );
        assert!(sandbox_dirs(&daemon).is_empty(), "{body}");
    }
    drop(held);
    let (_, _, capacity) = reply(&mut sender, json_request("GET", "/v1/capacity", "")).await;
    assert_eq!(capacity["memoryMibInUse"], 0);
}

#[tokio::test]
async fn a_running_sandbox_holds_its_memory_until_it_stops() {
    let daemon = crate::testing::Daemon::with_guest();
    let runtime = daemon
        .runtime_within(Duration::from_secs(60), 4, Some(8192))
        .await;
    let service = daemon.service(runtime.clone()).await;
    let (mut sender, _connection) = connect(service).await;
    let create = |body: &'static str| json_request("POST", "/v1/sandboxes", body);
    let (status, _, first) = reply(
        &mut sender,
        create(r#"{"image":"default","memoryMib":4096,"start":true,"network":{"mode":"blocked"}}"#),
    )
    .await;
    assert_eq!(status, 200, "{first}");
    let first = first["id"].as_str().unwrap().to_string();
    assert_eq!(runtime.capacity().memory_mib_in_use, 4096);
    let (status, _, body) = reply(
        &mut sender,
        create(r#"{"image":"default","memoryMib":6144,"start":true,"network":{"mode":"blocked"}}"#),
    )
    .await;
    assert_eq!(
        (status, &body["error"]),
        (429, &"capacity".into()),
        "{body}"
    );
    let (status, _, large) = reply(
        &mut sender,
        create(r#"{"image":"default","memoryMib":6144,"network":{"mode":"blocked"}}"#),
    )
    .await;
    assert_eq!(status, 200, "{large}");
    let large = large["id"].as_str().unwrap().to_string();
    let start = |id: &str| json_request("POST", &format!("/v1/sandboxes/{id}/start"), "");
    let (status, _, body) = reply(&mut sender, start(&large)).await;
    assert_eq!(status, 429, "{body}");
    let (status, _, body) = reply(
        &mut sender,
        json_request("POST", &format!("/v1/sandboxes/{first}/stop"), ""),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    until("the stopped sandbox kept its memory", || {
        runtime.capacity().memory_mib_in_use == 0
    })
    .await;
    let (status, _, body) = reply(&mut sender, start(&large)).await;
    assert_eq!(status, 200, "{body}");
    let (_, _, capacity) = reply(&mut sender, json_request("GET", "/v1/capacity", "")).await;
    assert_eq!(
        (
            capacity["running"].clone(),
            capacity["memoryMibInUse"].clone()
        ),
        (1.into(), 6144.into())
    );
    let (status, _, body) = reply(
        &mut sender,
        json_request("DELETE", &format!("/v1/sandboxes/{large}"), ""),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    until("the deleted sandbox kept its memory", || {
        runtime.capacity().memory_mib_in_use == 0
    })
    .await;
}

#[tokio::test]
async fn a_create_short_of_disk_is_refused_before_any_copy() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon
        .runtime_tuned(Duration::from_secs(60), |config| {
            config.min_free_disk_bytes = u64::MAX >> 1;
        })
        .await;
    let service = daemon.service(runtime.clone()).await;
    let (mut sender, _connection) = connect(service).await;
    for (path, body) in [
        ("/v1/sandboxes", r#"{"image":"default"}"#),
        (
            "/v1/sandboxes",
            r#"{"image":"default","start":true,"network":{"mode":"blocked"}}"#,
        ),
        (
            "/v1/run",
            r#"{"argv":["true"],"network":{"mode":"blocked"}}"#,
        ),
    ] {
        let begun = std::time::Instant::now();
        let (status, _, body) = reply(&mut sender, json_request("POST", path, body)).await;
        assert!(begun.elapsed() < Duration::from_secs(1), "{path}");
        assert_eq!(
            (status, body["error"].as_str()),
            (507, Some("disk_full")),
            "{path}: {body}"
        );
        assert!(
            body["message"].as_str().unwrap().contains("must stay free"),
            "{body}"
        );
        assert!(
            sandbox_dirs(&daemon).is_empty(),
            "{path} left a disk behind"
        );
    }
    assert_eq!(runtime.capacity().running, 0);
    let (_, _, capacity) = reply(&mut sender, json_request("GET", "/v1/capacity", "")).await;
    let disk = &capacity["disk"];
    assert!(disk["totalBytes"].as_u64().unwrap() > 0, "{capacity}");
    assert!(
        disk["freeBytes"].as_u64().unwrap() <= disk["totalBytes"].as_u64().unwrap(),
        "{capacity}"
    );
    assert_eq!(disk["minFreeBytes"], u64::MAX >> 1);
    assert_eq!(disk["stoppedSandboxBytes"], 0);
}

async fn pressured(
    daemon: &crate::testing::Daemon,
    older_than_ms: Option<u64>,
) -> (
    Arc<crate::service::Service>,
    Arc<std::sync::atomic::AtomicU64>,
) {
    let (runtime, budget) = daemon.runtime_with_disk_budget().await;
    let service = match older_than_ms {
        Some(age) => daemon.service_pruning_on_disk_pressure(runtime, age).await,
        None => daemon.service(runtime).await,
    };
    (service, budget)
}

fn fill_disk(daemon: &crate::testing::Daemon, budget: &std::sync::atomic::AtomicU64) {
    daemon.fill_disk(budget);
}

async fn create_blocked(
    sender: &mut hyper::client::conn::http1::SendRequest<Full<Bytes>>,
) -> (u16, serde_json::Value) {
    let (status, _, body) = reply(
        sender,
        json_request(
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","network":{"mode":"blocked"}}"#,
        ),
    )
    .await;
    (status, body)
}

async fn disk_pressure_deletes(service: &crate::service::Service) -> Vec<String> {
    service
        .events_page(None, 1000)
        .await
        .unwrap()
        .events
        .into_iter()
        .filter(|event| {
            event.kind == crate::events::EventKind::Deleted
                && event.reason
                    == Some(crate::events::Reason::Delete(
                        crate::events::DeleteReason::DiskPressure,
                    ))
        })
        .map(|event| event.sandbox_id)
        .collect()
}

#[tokio::test]
async fn a_create_under_disk_pressure_deletes_the_oldest_stopped_sandboxes_it_needs() {
    let daemon = crate::testing::Daemon::with_guest();
    let (service, budget) = pressured(&daemon, Some(0)).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let (status, _, running) = reply(
        &mut sender,
        json_request(
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","start":true,"network":{"mode":"blocked"}}"#,
        ),
    )
    .await;
    assert_eq!(status, 200, "{running}");
    let running = running["id"].as_str().unwrap().to_string();
    let mut stopped = Vec::new();
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let (status, created) = create_blocked(&mut sender).await;
        assert_eq!(status, 200, "{created}");
        stopped.push(created["id"].as_str().unwrap().to_string());
    }
    fill_disk(&daemon, &budget);
    let (status, created) = create_blocked(&mut sender).await;
    assert_eq!(status, 200, "{created}");
    let created = created["id"].as_str().unwrap().to_string();
    assert_eq!(disk_pressure_deletes(&service).await, [stopped[0].clone()]);
    let mut kept = vec![running, stopped[1].clone(), stopped[2].clone(), created];
    kept.sort();
    assert_eq!(sandbox_dirs(&daemon), kept);

    budget.store(
        crate::testing::DISK_FLOOR,
        std::sync::atomic::Ordering::SeqCst,
    );
    let (status, body) = create_blocked(&mut sender).await;
    assert_eq!((status, body["error"].as_str()), (507, Some("disk_full")));
    assert_eq!(
        sandbox_dirs(&daemon),
        kept,
        "pruning could not make room, so it deleted nothing"
    );
    assert_eq!(disk_pressure_deletes(&service).await.len(), 1);
}

#[tokio::test]
async fn a_create_under_disk_pressure_keeps_sandboxes_stopped_too_recently_or_with_pruning_off() {
    for older_than_ms in [Some(3_600_000), None] {
        let daemon = crate::testing::Daemon::new();
        let (service, budget) = pressured(&daemon, older_than_ms).await;
        let (mut sender, _connection) = connect(service.clone()).await;
        let (status, created) = create_blocked(&mut sender).await;
        assert_eq!(status, 200, "{created}");
        fill_disk(&daemon, &budget);
        let before = sandbox_dirs(&daemon);
        let (status, body) = create_blocked(&mut sender).await;
        assert_eq!(
            (status, body["error"].as_str()),
            (507, Some("disk_full")),
            "{older_than_ms:?}: {body}"
        );
        assert_eq!(sandbox_dirs(&daemon), before, "{older_than_ms:?}");
        assert_eq!(disk_pressure_deletes(&service).await, Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_create_under_disk_pressure_stops_deleting_when_deletes_free_nothing() {
    let daemon = crate::testing::Daemon::new();
    let free = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX >> 1));
    let measured = free.clone();
    let runtime = daemon
        .runtime_tuned(Duration::from_secs(60), |config| {
            config.min_free_disk_bytes = crate::testing::DISK_FLOOR;
            config.disk_probe = kumoba::DiskProbe::new(move |_| {
                Ok(kumoba::DiskSpace {
                    free_bytes: measured.load(std::sync::atomic::Ordering::SeqCst),
                    total_bytes: u64::MAX >> 1,
                })
            });
        })
        .await;
    let service = daemon.service_pruning_on_disk_pressure(runtime, 0).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let mut stopped = Vec::new();
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let (status, created) = create_blocked(&mut sender).await;
        assert_eq!(status, 200, "{created}");
        stopped.push(created["id"].as_str().unwrap().to_string());
    }
    free.store(
        crate::testing::DISK_FLOOR - 1,
        std::sync::atomic::Ordering::SeqCst,
    );
    for _ in 0..4 {
        let (status, body) = create_blocked(&mut sender).await;
        assert_eq!((status, body["error"].as_str()), (507, Some("disk_full")));
    }
    assert_eq!(disk_pressure_deletes(&service).await, [stopped[0].clone()]);
    let mut kept = vec![stopped[1].clone(), stopped[2].clone()];
    kept.sort();
    assert_eq!(sandbox_dirs(&daemon), kept);
}

async fn fixed_free_disk(
    daemon: &crate::testing::Daemon,
) -> (
    Arc<crate::service::Service>,
    Arc<std::sync::atomic::AtomicU64>,
) {
    let free = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX >> 1));
    let measured = free.clone();
    let runtime = daemon
        .runtime_tuned(Duration::from_secs(60), |config| {
            config.min_free_disk_bytes = crate::testing::DISK_FLOOR;
            config.disk_probe = kumoba::DiskProbe::new(move |_| {
                Ok(kumoba::DiskSpace {
                    free_bytes: measured.load(std::sync::atomic::Ordering::SeqCst),
                    total_bytes: u64::MAX >> 1,
                })
            });
        })
        .await;
    (
        daemon.service_pruning_on_disk_pressure(runtime, 0).await,
        free,
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn space_freed_elsewhere_during_a_delete_does_not_keep_the_pruning_going() {
    let daemon = crate::testing::Daemon::new();
    let (service, free) = fixed_free_disk(&daemon).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let mut stopped = Vec::new();
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let (status, created) = create_blocked(&mut sender).await;
        assert_eq!(status, 200, "{created}");
        stopped.push(created["id"].as_str().unwrap().to_string());
    }
    let (_, _, capacity) = reply(&mut sender, json_request("GET", "/v1/capacity", "")).await;
    let size = capacity["disk"]["stoppedSandboxBytes"].as_u64().unwrap() / 4;
    let ordering = std::sync::atomic::Ordering::SeqCst;
    free.store(crate::testing::DISK_FLOOR - 3 * size, ordering);
    let gate = service.delete_gate.write().await;
    let creating = {
        let service = service.clone();
        tokio::spawn(async move {
            service
                .create(
                    serde_json::from_str(r#"{"image":"default","network":{"mode":"blocked"}}"#)
                        .unwrap(),
                    false,
                )
                .await
        })
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while sandbox_dirs(&daemon).contains(&stopped[0]) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "nothing was deleted"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    free.fetch_add(2 * size, ordering);
    drop(gate);
    assert!(matches!(
        creating.await.unwrap(),
        Err(crate::service::ApiError::Sandbox(
            kumoba::Error::DiskFull { .. }
        ))
    ));
    assert_eq!(
        disk_pressure_deletes(&service).await,
        [stopped[0].clone(), stopped[1].clone()]
    );
    let (status, body) = create_blocked(&mut sender).await;
    assert_eq!((status, body["error"].as_str()), (507, Some("disk_full")));
    assert_eq!(disk_pressure_deletes(&service).await.len(), 2);
    let mut kept = vec![stopped[2].clone(), stopped[3].clone()];
    kept.sort();
    assert_eq!(sandbox_dirs(&daemon), kept);
}

#[tokio::test]
async fn a_create_under_disk_pressure_skips_busy_and_locked_sandboxes() {
    let daemon = crate::testing::Daemon::new();
    let (service, budget) = pressured(&daemon, Some(0)).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let mut stopped = Vec::new();
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let (status, created) = create_blocked(&mut sender).await;
        assert_eq!(status, 200, "{created}");
        stopped.push(created["id"].as_str().unwrap().to_string());
    }
    let exporting = service.export(&stopped[0]).await.unwrap();
    let locked = service.entry(&stopped[1]).await.unwrap();
    let held = locked.sandbox.lock().await;
    fill_disk(&daemon, &budget);
    let (status, created) = create_blocked(&mut sender).await;
    assert_eq!(status, 200, "{created}");
    assert_eq!(disk_pressure_deletes(&service).await, [stopped[2].clone()]);
    drop((held, exporting));
    let mut kept = vec![
        stopped[0].clone(),
        stopped[1].clone(),
        created["id"].as_str().unwrap().to_string(),
    ];
    kept.sort();
    assert_eq!(sandbox_dirs(&daemon), kept);
}

#[tokio::test]
async fn a_moved_sandbox_counts_its_age_under_disk_pressure_from_its_arrival() {
    let daemon = crate::testing::Daemon::new();
    let (runtime, budget) = daemon.runtime_with_disk_budget().await;
    let service = daemon
        .service_pruning_on_disk_pressure(runtime, 3_600_000)
        .await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let (status, created) = create_blocked(&mut sender).await;
    assert_eq!(status, 200, "{created}");
    let old = created["id"].as_str().unwrap().to_string();
    let stopped = crate::service::now_ms() - 2 * 3_600_000;
    {
        let entry = service.entry(&old).await.unwrap();
        let mut meta = entry.meta.lock().unwrap();
        meta.created_at_ms = stopped - 60_000;
        meta.started_at_ms = Some(stopped - 30_000);
        meta.stopped_at_ms = Some(stopped);
    }
    let (archive, _) = export_bytes(&service, &old).await;
    let moved = service.import(&archive[..], None).await.unwrap();
    assert_eq!(moved.meta.stopped_at_ms, Some(stopped));
    assert!(moved.meta.imported_at_ms.is_some());
    fill_disk(&daemon, &budget);
    let (status, created) = create_blocked(&mut sender).await;
    assert_eq!(status, 200, "{created}");
    assert_eq!(disk_pressure_deletes(&service).await, [old]);
    fill_disk(&daemon, &budget);
    let (status, body) = create_blocked(&mut sender).await;
    assert_eq!((status, body["error"].as_str()), (507, Some("disk_full")));
    assert!(sandbox_dirs(&daemon).contains(&moved.meta.id));
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_creates_under_disk_pressure_delete_only_what_they_need() {
    let daemon = crate::testing::Daemon::new();
    let (service, budget) = pressured(&daemon, Some(0)).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let mut stopped = Vec::new();
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let (status, created) = create_blocked(&mut sender).await;
        assert_eq!(status, 200, "{created}");
        stopped.push(created["id"].as_str().unwrap().to_string());
    }
    std::fs::write(
        daemon
            .state_dir()
            .join("sandboxes")
            .join(&stopped[0])
            .join("padding"),
        vec![1u8; 4 << 20],
    )
    .unwrap();
    fill_disk(&daemon, &budget);
    let gate = service.copy_gate.write().await;
    let creates: Vec<_> = (0..2)
        .map(|_| {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .create(
                        serde_json::from_str(r#"{"image":"default","network":{"mode":"blocked"}}"#)
                            .unwrap(),
                        false,
                    )
                    .await
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(gate);
    for create in creates {
        create.await.unwrap().unwrap();
    }
    assert_eq!(disk_pressure_deletes(&service).await, [stopped[0].clone()]);
    assert_eq!(sandbox_dirs(&daemon).len(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_under_disk_pressure_that_lost_its_client_keeps_its_deletes_and_discards_the_sandbox()
 {
    let daemon = crate::testing::Daemon::new();
    let (service, budget) = pressured(&daemon, Some(0)).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let (status, created) = create_blocked(&mut sender).await;
    assert_eq!(status, 200, "{created}");
    let old = created["id"].as_str().unwrap().to_string();
    fill_disk(&daemon, &budget);
    let gate = service.delete_gate.write().await;
    let (mut hanging, connection) = connect(service.clone()).await;
    let pending = tokio::spawn(async move {
        hanging
            .send_request(json_request(
                "POST",
                "/v1/sandboxes",
                r#"{"image":"default","network":{"mode":"blocked"}}"#,
            ))
            .await
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while sandbox_dirs(&daemon).contains(&old) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the disk was never deleted"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    pending.abort();
    connection.abort();
    let _ = pending.await;
    let _ = connection.await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(gate);
    let kinds = |events: Vec<crate::events::Event>| -> Vec<(crate::events::EventKind, bool)> {
        events
            .into_iter()
            .map(|event| (event.kind, event.sandbox_id == old))
            .collect()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let events = service.events_page(None, 1000).await.unwrap().events;
        let (_, _, listed) = reply(&mut sender, json_request("GET", "/v1/sandboxes", "")).await;
        if events.len() == 4 && listed["sandboxes"] == serde_json::json!([]) {
            use crate::events::EventKind::{Created, Deleted};
            assert_eq!(
                kinds(events),
                [
                    (Created, true),
                    (Deleted, true),
                    (Created, false),
                    (Deleted, false)
                ]
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the create was not discarded"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(disk_pressure_deletes(&service).await, [old]);
    assert_eq!(sandbox_dirs(&daemon), Vec::<String>::new());
}

#[tokio::test]
async fn disk_reports_count_what_stopped_sandboxes_hold() {
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon.service(daemon.runtime().await).await;
    let (mut sender, _connection) = connect(service).await;
    let stopped_bytes =
        |value: &serde_json::Value| value["disk"]["stoppedSandboxBytes"].as_u64().unwrap();
    let (_, _, capacity) = reply(&mut sender, json_request("GET", "/v1/capacity", "")).await;
    assert_eq!(stopped_bytes(&capacity), 0);
    let (status, _, created) = reply(
        &mut sender,
        json_request(
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","network":{"mode":"blocked"}}"#,
        ),
    )
    .await;
    assert_eq!(status, 200, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let (_, _, capacity) = reply(&mut sender, json_request("GET", "/v1/capacity", "")).await;
    let held = stopped_bytes(&capacity);
    assert!(held > 0, "{capacity}");
    let (_, _, info) = reply(&mut sender, json_request("GET", "/v1/info", "")).await;
    assert_eq!(stopped_bytes(&info), held);
    assert!(info["disk"]["freeBytes"].as_u64().is_some(), "{info}");
    let (status, _, body) = reply(
        &mut sender,
        json_request("POST", &format!("/v1/sandboxes/{id}/start"), ""),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (_, _, capacity) = reply(&mut sender, json_request("GET", "/v1/capacity", "")).await;
    assert_eq!(stopped_bytes(&capacity), 0);
    let (status, _, body) = reply(
        &mut sender,
        json_request("POST", &format!("/v1/sandboxes/{id}/stop"), ""),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (_, _, capacity) = reply(&mut sender, json_request("GET", "/v1/capacity", "")).await;
    assert!(stopped_bytes(&capacity) > 0, "{capacity}");
    let (status, _, _) = reply(
        &mut sender,
        json_request("DELETE", &format!("/v1/sandboxes/{id}"), ""),
    )
    .await;
    assert_eq!(status, 200);
    let (_, _, capacity) = reply(&mut sender, json_request("GET", "/v1/capacity", "")).await;
    assert_eq!(stopped_bytes(&capacity), 0);
}

#[tokio::test]
async fn prune_stopped_deletes_old_stopped_sandboxes_oldest_first() {
    let daemon = crate::testing::Daemon::with_guest();
    let runtime = daemon.runtime().await;
    let service = daemon.service(runtime.clone()).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let mut stopped = Vec::new();
    for _ in 0..2 {
        let (_, _, created) = reply(
            &mut sender,
            json_request(
                "POST",
                "/v1/sandboxes",
                r#"{"image":"default","network":{"mode":"blocked"}}"#,
            ),
        )
        .await;
        stopped.push(created["id"].as_str().unwrap().to_string());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (status, _, running) = reply(
        &mut sender,
        json_request(
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","start":true,"network":{"mode":"blocked"}}"#,
        ),
    )
    .await;
    assert_eq!(status, 200, "{running}");
    let running = running["id"].as_str().unwrap().to_string();
    let ids = |body: &serde_json::Value| -> Vec<String> {
        body["sandboxes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|sandbox| sandbox["id"].as_str().unwrap().to_string())
            .collect()
    };
    let prune =
        |query: &str| json_request("POST", &format!("/v1/sandboxes/prune-stopped{query}"), "");
    let (status, _, body) = reply(&mut sender, prune("")).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("invalid_request"))
    );
    let (status, _, body) = reply(&mut sender, prune("?olderThanMs=soon")).await;
    assert_eq!(status, 400, "{body}");
    let (_, _, recent) = reply(&mut sender, prune("?olderThanMs=3600000")).await;
    assert!(ids(&recent).is_empty(), "{recent}");
    let (status, _, dry) = reply(&mut sender, prune("?olderThanMs=0&dryRun=true")).await;
    assert_eq!(status, 200, "{dry}");
    assert_eq!(dry["dryRun"], true);
    assert_eq!(ids(&dry), stopped);
    assert!(dry["freedBytes"].as_u64().unwrap() > 0, "{dry}");
    assert_eq!(runtime.list().await.unwrap().len(), 3);
    let (status, _, body) = reply(&mut sender, prune("?olderThanMs=0&host=elsewhere")).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("invalid_request")),
        "a host id that is not this host's: {body}"
    );
    assert_eq!(runtime.list().await.unwrap().len(), 3);
    let own = format!("?olderThanMs=0&dryRun=true&host={}", service.host_id());
    let (status, _, mine) = reply(&mut sender, prune(&own)).await;
    assert_eq!(status, 200, "{mine}");
    assert_eq!(ids(&mine), stopped);
    let (status, _, pruned) = reply(&mut sender, prune("?olderThanMs=0")).await;
    assert_eq!(status, 200, "{pruned}");
    assert_eq!(pruned["dryRun"], false);
    assert_eq!(ids(&pruned), stopped);
    assert_eq!(pruned["freedBytes"], dry["freedBytes"]);
    let left: Vec<String> = runtime
        .list()
        .await
        .unwrap()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(left, std::slice::from_ref(&running));
    assert_eq!(sandbox_dirs(&daemon), [running]);
    let (_, _, again) = reply(&mut sender, prune("?olderThanMs=0")).await;
    assert!(ids(&again).is_empty(), "{again}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prune_finishes_after_its_client_hangs_up() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime().await;
    let service = daemon.service(runtime.clone()).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let (status, _, created) = reply(
        &mut sender,
        json_request("POST", "/v1/sandboxes", r#"{"image":"default"}"#),
    )
    .await;
    assert_eq!(status, 200, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let gate = service.delete_gate.write().await;
    let (mut hanging, connection) = connect(service.clone()).await;
    let pending = tokio::spawn(async move {
        hanging
            .send_request(json_request(
                "POST",
                "/v1/sandboxes/prune-stopped?olderThanMs=0",
                "",
            ))
            .await
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !runtime.list().await.unwrap().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the disk was never deleted"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    pending.abort();
    connection.abort();
    let _ = pending.await;
    let _ = connection.await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(gate);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let (status, _, body) = reply(
            &mut sender,
            json_request("GET", &format!("/v1/sandboxes/{id}"), ""),
        )
        .await;
        if status == 404 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the pruned sandbox is still listed: {body}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(sandbox_dirs(&daemon), Vec::<String>::new());
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_client_that_leaves_during_the_copy_frees_its_slot_at_once() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime_with(Duration::from_secs(60), 1).await;
    let service = daemon.service(runtime.clone()).await;
    let copying = service.copy_gate.write().await;
    let (mut sender, connection) = connect(service.clone()).await;
    let request = json_request(
        "POST",
        "/v1/sandboxes",
        r#"{"image":"default","start":true,"network":{"mode":"blocked"}}"#,
    );
    let pending = tokio::spawn(async move { sender.send_request(request).await });
    until("the create never took a slot", || {
        runtime.capacity().running == 1
    })
    .await;
    pending.abort();
    connection.abort();
    until("the slot outlived the client during the copy", || {
        runtime.capacity().running == 0
    })
    .await;
    let retry = runtime
        .reserve(&kumoba::SandboxConfig::new(daemon.image()), Duration::ZERO)
        .await
        .expect("a retry gets the slot while the copy still runs");
    drop(retry);
    drop(copying);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !runtime.list().await.unwrap().is_empty() || !sandbox_dirs(&daemon).is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the copy finished for a client that left and was kept"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(runtime.capacity().running, 0);
}

#[tokio::test]
async fn a_client_that_leaves_while_waiting_leaves_the_queue_and_nothing_behind() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime_with(Duration::from_secs(60), 1).await;
    let service = daemon.service(runtime.clone()).await;
    let slot = runtime
        .reserve(&kumoba::SandboxConfig::new(daemon.image()), Duration::ZERO)
        .await
        .unwrap();
    let (mut sender, connection) = connect(service).await;
    let request = json_request(
        "POST",
        "/v1/sandboxes",
        r#"{"image":"default","start":true,"waitMs":60000,"network":{"mode":"blocked"}}"#,
    );
    let pending = tokio::spawn(async move { sender.send_request(request).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    pending.abort();
    connection.abort();
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(slot);
    let next = runtime
        .reserve(&kumoba::SandboxConfig::new(daemon.image()), Duration::ZERO)
        .await
        .expect("the freed slot went to a client that had left");
    drop(next);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(runtime.list().await.unwrap(), Vec::new());
    assert_eq!(sandbox_dirs(&daemon), Vec::<String>::new());
    assert_eq!(runtime.capacity().running, 0);
}

#[tokio::test]
async fn a_create_with_start_stays_ephemeral_until_its_reply_is_delivered() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime().await;
    let service = daemon.service(runtime.clone()).await;
    let ephemeral_on_disk = |id: &str| {
        let meta: crate::model::Meta = serde_json::from_slice(
            &std::fs::read(daemon.meta_dir().join(format!("{id}.json"))).unwrap(),
        )
        .unwrap();
        meta.ephemeral
    };
    let request = || serde_json::from_str(r#"{"image":"default","start":true}"#).unwrap();

    let id = service.create(request(), true).await.unwrap().meta.id;
    assert!(
        ephemeral_on_disk(&id),
        "a restart before the reply deletes it"
    );
    let (reply, response) = tokio::sync::oneshot::channel();
    super::deliver(
        &service,
        reply,
        super::json_response(200, serde_json::json!({})),
        &id,
        false,
    )
    .await;
    assert!(response.await.unwrap().is_ok());
    assert!(
        !ephemeral_on_disk(&id),
        "a delivered sandbox survives a restart"
    );
    assert!(!service.entry(&id).await.unwrap().meta().ephemeral);

    let lost = service.create(request(), true).await.unwrap().meta.id;
    let (reply, response) = tokio::sync::oneshot::channel();
    drop(response);
    super::deliver(
        &service,
        reply,
        super::json_response(200, serde_json::json!({})),
        &lost,
        false,
    )
    .await;
    assert!(service.entry(&lost).await.is_err());
    assert!(!daemon.meta_dir().join(format!("{lost}.json")).exists());
    assert_eq!(runtime.list().await.unwrap().len(), 1);
}

async fn assert_event_feed_errors(
    sender: &mut hyper::client::conn::http1::SendRequest<Full<Bytes>>,
) {
    for path in [
        "/v1/events?cursor=junk",
        "/v1/events?limit=-1",
        "/v1/events?since=1",
    ] {
        let (status, _, body) = reply(sender, json_request("GET", path, "")).await;
        assert_eq!(status, 400, "{path}: {body}");
    }
    let (_, _, body) = reply(sender, json_request("GET", "/v1/events?cursor=junk", "")).await;
    assert_eq!(
        (body["error"].as_str(), body["reason"].as_str()),
        (Some("invalid_request"), Some("invalid_cursor"))
    );
    let (status, _, body) = reply(
        sender,
        json_request("POST", "/v1/sandboxes", r#"{"image":"nope"}"#),
    )
    .await;
    assert_eq!(
        (status, body["reason"].as_str()),
        (400, Some("unknown_image")),
        "{body}"
    );
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains("nope") && message.contains("default"),
        "{message}"
    );
    let (status, _, body) =
        reply(sender, json_request("GET", "/v1/sandboxes/missing-one", "")).await;
    assert_eq!(
        (status, body["reason"].as_str(), body["message"].as_str()),
        (
            404,
            Some("sandbox_not_found"),
            Some("sandbox missing-one not found")
        )
    );
    let anonymous = Request::get("/v1/events")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (status, _, body) = reply(sender, anonymous).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (401, Some("unauthorized"))
    );
    assert!(body["message"].is_string(), "{body}");
}

#[tokio::test]
async fn the_event_feed_resumes_from_its_cursor_and_keeps_it_when_caught_up() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let (mut sender, _connection) = connect(service).await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        let (status, _, body) = reply(
            &mut sender,
            json_request(
                "POST",
                "/v1/sandboxes",
                r#"{"image":"default","labels":{"team":"a"}}"#,
            ),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        ids.push(body["id"].as_str().unwrap().to_string());
    }
    let page = |cursor: Option<&str>| {
        let mut path = "/v1/events?limit=2".to_string();
        if let Some(cursor) = cursor {
            let _ = std::fmt::Write::write_fmt(&mut path, format_args!("&cursor={cursor}"));
        }
        json_request("GET", &path, "")
    };
    let (status, _, first) = reply(&mut sender, page(None)).await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["truncated"], true);
    let events = first["events"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["type"], "created");
    assert_eq!(events[0]["sandboxId"], ids[0].as_str());
    assert_eq!(events[0]["labels"], serde_json::json!({"team": "a"}));
    assert!(events[0]["atMs"].as_u64().unwrap() > 0);
    let cursor = first["nextCursor"].as_str().unwrap().to_string();
    let (_, _, second) = reply(&mut sender, page(Some(&cursor))).await;
    assert_eq!(second["events"].as_array().unwrap().len(), 1);
    assert_eq!(second["events"][0]["sandboxId"], ids[2].as_str());
    assert_eq!(second["truncated"], false);
    let caught_up = second["nextCursor"].as_str().unwrap().to_string();
    let (_, _, idle) = reply(&mut sender, page(Some(&caught_up))).await;
    assert_eq!(idle["events"], serde_json::json!([]));
    assert_eq!(idle["nextCursor"], caught_up.as_str());
    assert_eq!(
        (&idle["reset"], &idle["gap"]),
        (&serde_json::json!(false), &serde_json::json!(false))
    );
    let (_, _, foreign) = reply(&mut sender, page(Some("00ff:1:0"))).await;
    assert_eq!(foreign["reset"], true);
    assert_eq!(foreign["events"][0]["sandboxId"], ids[0].as_str());

    let (status, _, _) = reply(
        &mut sender,
        json_request("DELETE", &format!("/v1/sandboxes/{}", ids[1]), ""),
    )
    .await;
    assert_eq!(status, 200);
    let (_, _, after) = reply(&mut sender, page(Some(&caught_up))).await;
    assert_eq!(after["events"][0]["type"], "deleted");
    assert_eq!(after["events"][0]["sandboxId"], ids[1].as_str());

    assert_event_feed_errors(&mut sender).await;
}

#[tokio::test]
async fn info_reports_the_host_its_images_limits_and_labels() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime_with(Duration::from_secs(60), 3).await;
    let labels = std::collections::BTreeMap::from([("zone".to_string(), "a".to_string())]);
    let service = daemon
        .service_with(runtime, labels, crate::service::Drain::Off)
        .await;
    let (mut sender, _connection) = connect(service).await;
    let mut body = serde_json::Value::Null;
    for _ in 0..200 {
        let (status, _, reply) = reply(&mut sender, json_request("GET", "/v1/info", "")).await;
        assert_eq!(status, 200, "{reply}");
        body = reply;
        if !body["images"][0]["digest"].is_null() && body["images"][0]["baseReady"] == true {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let host_id = std::fs::read_to_string(daemon.meta_dir().with_file_name("host-id")).unwrap();
    assert_eq!(body["hostId"], host_id.trim());
    assert!(!host_id.contains('.'));
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(body["guestProtocolVersion"], kumoba_protocol::VERSION);
    assert_eq!(
        body["images"],
        serde_json::json!([{
            "name": "default",
            "kind": "linux",
            "digest": "sha256:789a49fcfe20dccddb0f9266345989ae51c3333847df3bc45400d1b04033a565",
            "baseReady": true
        }])
    );
    assert!(
        matches!(body["diskMode"].as_str(), Some("reflink" | "layer")),
        "{body}"
    );
    let bases = daemon.state_dir().join("bases");
    let shared = || {
        let mut files: Vec<(std::ffi::OsString, u64)> = std::fs::read_dir(&bases)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "raw"))
            .map(|entry| {
                let inode = std::os::unix::fs::MetadataExt::ino(&entry.metadata().unwrap());
                (entry.file_name(), inode)
            })
            .collect();
        files.sort();
        files
    };
    let before = shared();
    assert_eq!(before.len(), 1, "{before:?}");
    for _ in 0..3 {
        let (status, _, reply) = reply(&mut sender, json_request("GET", "/v1/info", "")).await;
        assert_eq!(status, 200);
        assert_eq!(reply["images"][0]["baseReady"], true);
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(shared(), before);
    assert_eq!(body["platform"]["os"], std::env::consts::OS);
    assert_eq!(body["platform"]["arch"], std::env::consts::ARCH);
    assert!(body["platform"]["cpus"].as_u64().unwrap() > 0);
    assert!(body["platform"]["memoryMib"].as_u64().unwrap() > 0);
    assert!(body["platform"]["hypervisorAvailable"].is_boolean());
    assert_eq!(body["limits"]["maxRunning"], 3);
    assert_eq!(
        body["limits"].get("macosMaxRunning").is_some(),
        cfg!(target_os = "macos")
    );
    assert_eq!(
        body["limits"]["defaults"],
        serde_json::json!({"cpu": crate::model::DEFAULT_CPU, "memoryMib": crate::model::DEFAULT_MEMORY_MIB})
    );
    assert_eq!(
        body["limits"]["max"],
        serde_json::json!({
            "cpu": kumoba::SANDBOX_VCPUS.end(),
            "memoryMib": kumoba::SANDBOX_MEMORY_MIB.end(),
        })
    );
    assert_eq!(body["labels"], serde_json::json!({"zone": "a"}));
}

#[tokio::test]
async fn info_needs_the_token_and_takes_no_query() {
    let unauthorized = Request::get("/v1/info")
        .body(http_body_util::Empty::<Bytes>::new())
        .unwrap();
    assert_eq!(api_error(unauthorized).await.0, 401);
    let (status, body) = api_error(get("/v1/info?verbose=1")).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("invalid_request"))
    );
}

#[tokio::test]
async fn the_create_defaults_and_maximums_info_reports_are_the_ones_enforced() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let limits = service.info().limits;
    let defaults: crate::model::CreateRequest =
        serde_json::from_str(r#"{"image":"default"}"#).unwrap();
    assert_eq!(
        (defaults.cpu, defaults.memory_mib),
        (limits.defaults.cpu, limits.defaults.memory_mib)
    );
    let mut config = kumoba::SandboxConfig::new(daemon.image());
    config.vcpus = limits.max.cpu;
    config.memory_mib = limits.max.memory_mib;
    assert!(service.runtime.create(config.clone()).await.is_ok());
    for (cpu, memory_mib) in [
        (limits.max.cpu + 1, limits.max.memory_mib),
        (limits.max.cpu, limits.max.memory_mib + 1),
    ] {
        config.vcpus = cpu;
        config.memory_mib = memory_mib;
        assert!(matches!(
            service.runtime.create(config.clone()).await,
            Err(kumoba::Error::InvalidInput(_))
        ));
    }
}

async fn assert_drain_state(
    sender: &mut hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    draining: bool,
    strict: bool,
) {
    for path in ["/v1/capacity", "/v1/info"] {
        let (_, _, body) = reply(sender, json_request("GET", path, "")).await;
        assert_eq!(
            (&body["draining"], &body["drainStrict"]),
            (&draining.into(), &strict.into()),
            "{path}"
        );
    }
}

#[tokio::test]
async fn a_draining_host_refuses_new_sandboxes_with_its_own_code() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime_booting_for(Duration::from_millis(300)).await;
    let service = daemon.service(runtime.clone()).await;
    let (mut sender, _connection) = connect(service).await;
    let (_, _, stopped) = reply(
        &mut sender,
        json_request("POST", "/v1/sandboxes", r#"{"image":"default"}"#),
    )
    .await;
    let id = stopped["id"].as_str().unwrap().to_string();
    let (_, _, other) = reply(
        &mut sender,
        json_request("POST", "/v1/sandboxes", r#"{"image":"default"}"#),
    )
    .await;
    let other = format!("/v1/sandboxes/{}", other["id"].as_str().unwrap());
    let (status, _, body) = reply(&mut sender, json_request("POST", "/v1/drain", "")).await;
    assert_eq!(
        (status, body),
        (200, serde_json::json!({"draining": true, "strict": false}))
    );
    let before = sandbox_dirs(&daemon);
    for (path, body) in [
        ("/v1/sandboxes", r#"{"image":"default"}"#),
        (
            "/v1/sandboxes",
            r#"{"image":"default","start":true,"waitMs":60000}"#,
        ),
        ("/v1/run", r#"{"argv":["true"],"waitMs":60000}"#),
    ] {
        let begun = std::time::Instant::now();
        let (status, retry, reply) = reply(&mut sender, json_request("POST", path, body)).await;
        assert!(begun.elapsed() < Duration::from_secs(1), "{path} {body}");
        assert_eq!(status, 409, "{path} {body}: {reply}");
        assert_eq!(reply["error"], "draining", "{path} {body}");
        assert_eq!(retry, None);
        assert_eq!(sandbox_dirs(&daemon), before, "{path} {body} made a disk");
    }
    assert_drain_state(&mut sender, true, false).await;
    let exec = format!("/v1/sandboxes/{id}/exec");
    let (status, _, body) = reply(
        &mut sender,
        Request::post(exec.as_str())
            .header("authorization", "Bearer token")
            .body(Full::new(Bytes::from_static(br#"{"argv":["true"]}"#)))
            .unwrap(),
    )
    .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (409, Some("conflict")),
        "other conflicts keep their code"
    );
    let start = format!("/v1/sandboxes/{id}/start");
    let (status, _, body) = reply(&mut sender, json_request("POST", &start, "")).await;
    assert_ne!(
        body["error"], "draining",
        "a plain drain still starts stopped sandboxes"
    );
    assert_eq!(status, 500, "the test worker never boots: {body}");

    let (status, _, body) = reply(
        &mut sender,
        json_request("POST", "/v1/drain?strict=true", ""),
    )
    .await;
    assert_eq!((status, body["strict"].as_bool()), (200, Some(true)));
    let other_start = format!("{other}/start");
    let (status, _, body) = reply(&mut sender, json_request("POST", &other_start, "")).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (409, Some("draining")),
        "{body}"
    );
    let (_, _, body) = reply(&mut sender, json_request("GET", &other, "")).await;
    assert_eq!(body["state"], "stopped");
    assert_drain_state(&mut sender, true, true).await;
    let (_, _, body) = reply(&mut sender, json_request("POST", "/v1/drain", "")).await;
    assert_eq!(
        body["strict"], false,
        "a drain without strict is a plain one"
    );
    assert_drain_state(&mut sender, true, false).await;

    let (status, _, body) = reply(&mut sender, json_request("DELETE", "/v1/drain", "")).await;
    assert_eq!(
        (status, body),
        (200, serde_json::json!({"draining": false}))
    );
    let (status, _, body) = reply(
        &mut sender,
        json_request("POST", "/v1/sandboxes", r#"{"image":"default"}"#),
    )
    .await;
    assert_eq!((status, body["state"].as_str()), (200, Some("stopped")));
    let (_, _, body) = reply(&mut sender, json_request("GET", "/v1/capacity", "")).await;
    assert_eq!(body["draining"], false);
}

#[tokio::test]
async fn a_drain_answers_creates_already_waiting_for_a_slot() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime_with(Duration::from_secs(60), 1).await;
    let service = daemon.service(runtime.clone()).await;
    let _slot = runtime
        .reserve(&kumoba::SandboxConfig::new(daemon.image()), Duration::ZERO)
        .await
        .unwrap();
    let (mut waiter, _waiting) = connect(service.clone()).await;
    let waiting = tokio::spawn(async move {
        reply(
            &mut waiter,
            json_request(
                "POST",
                "/v1/sandboxes",
                r#"{"image":"default","start":true,"waitMs":600000}"#,
            ),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiting.is_finished());
    let (mut sender, _connection) = connect(service).await;
    reply(&mut sender, json_request("POST", "/v1/drain", "")).await;
    let (status, _, body) = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("the waiting create is answered once the drain begins")
        .unwrap();
    assert_eq!((status, body["error"].as_str()), (409, Some("draining")));
    assert_eq!(sandbox_dirs(&daemon), Vec::<String>::new());
}

#[tokio::test]
async fn a_strict_drain_lets_an_admitted_create_with_start_boot() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime_booting_for(Duration::from_millis(300)).await;
    let service = daemon.service(runtime.clone()).await;
    let copying = service.copy_gate.write().await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let pending = tokio::spawn(async move {
        reply(
            &mut sender,
            json_request(
                "POST",
                "/v1/sandboxes",
                r#"{"image":"default","start":true,"network":{"mode":"blocked"}}"#,
            ),
        )
        .await
    });
    until("the create never took a slot", || {
        runtime.capacity().running == 1
    })
    .await;
    service.set_drain(crate::service::Drain::On { strict: true });
    drop(copying);
    let (status, _, body) = tokio::time::timeout(Duration::from_secs(10), pending)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(body["error"], "draining", "{body}");
    assert_eq!(
        status, 500,
        "the test worker never boots, so the boot itself fails: {body}"
    );
}

#[tokio::test]
async fn drain_and_undrain_need_the_token() {
    for method in ["POST", "DELETE"] {
        let request = Request::builder()
            .method(method)
            .uri("/v1/drain")
            .body(http_body_util::Empty::<Bytes>::new())
            .unwrap();
        assert_eq!(api_error(request).await.0, 401, "{method}");
    }
}

#[tokio::test]
async fn drain_takes_only_a_boolean_strict() {
    for query in ["?strict=yes", "?strict=", "?force=true"] {
        let (status, body) =
            api_error(json_request("POST", &format!("/v1/drain{query}"), "")).await;
        assert_eq!(
            (status, body["error"].as_str()),
            (400, Some("invalid_request")),
            "{query}"
        );
    }
}

#[tokio::test]
async fn a_host_started_draining_refuses_creates_until_undrained() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon
        .service_with(
            daemon.runtime().await,
            std::collections::BTreeMap::new(),
            crate::service::Drain::On { strict: false },
        )
        .await;
    let (mut sender, _connection) = connect(service).await;
    let create = || json_request("POST", "/v1/sandboxes", r#"{"image":"default"}"#);
    let (status, _, body) = reply(&mut sender, create()).await;
    assert_eq!((status, body["error"].as_str()), (409, Some("draining")));
    reply(&mut sender, json_request("DELETE", "/v1/drain", "")).await;
    assert_eq!(reply(&mut sender, create()).await.0, 200);
}

async fn summary_of(
    sender: &mut hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    id: &str,
) -> serde_json::Value {
    let (status, _, body) = reply(
        sender,
        json_request("GET", &format!("/v1/sandboxes/{id}"), ""),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    body
}

async fn idle_ids(
    sender: &mut hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    query: &str,
) -> Vec<String> {
    let (status, _, body) = reply(
        sender,
        json_request("GET", &format!("/v1/sandboxes?{query}"), ""),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    body["sandboxes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|summary| summary["id"].as_str().unwrap().to_string())
        .collect()
}

async fn stop_if_idle(
    sender: &mut hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    id: &str,
    query: &str,
) -> (u16, serde_json::Value) {
    let (status, _, body) = reply(
        sender,
        json_request("POST", &format!("/v1/sandboxes/{id}/stop?{query}"), ""),
    )
    .await;
    (status, body)
}

#[tokio::test]
async fn conditional_stop_and_hibernate_leave_an_open_preview_running() {
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon.service(daemon.runtime().await).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let body = r#"{"image":"default","start":true,"network":{"mode":"blocked"}}"#;
    let (status, _, busy) = reply(&mut sender, json_request("POST", "/v1/sandboxes", body)).await;
    assert_eq!(status, 200, "{busy}");
    let busy = busy["id"].as_str().unwrap().to_string();
    assert!(idle_ids(&mut sender, "idle=true").await.contains(&busy));

    let (_, _, link) = reply(
        &mut sender,
        json_request(
            "POST",
            &format!("/v1/sandboxes/{busy}/preview"),
            r#"{"port":8080,"ttlSeconds":600}"#,
        ),
    )
    .await;
    let (mut viewer, viewing) = connect(service.clone()).await;
    let response = viewer
        .send_request(
            Request::get(link["path"].as_str().unwrap())
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut stream = response.into_body();
    let _ = stream.frame().await;

    let (status, _, refused) = reply(
        &mut sender,
        json_request(
            "POST",
            &format!("/v1/sandboxes/{busy}/hibernate?ifIdleForMs=0"),
            "",
        ),
    )
    .await;
    assert_eq!(
        (status, refused["error"].as_str()),
        (409, Some("not_idle")),
        "{refused}"
    );
    let (status, refused) = stop_if_idle(&mut sender, &busy, "ifIdleForMs=0").await;
    assert_eq!(
        (status, refused["error"].as_str()),
        (409, Some("not_idle")),
        "{refused}"
    );
    let still = summary_of(&mut sender, &busy).await;
    assert_eq!(
        (&still["state"], &still["activeOperations"]),
        (&"started".into(), &1.into())
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), stream.frame())
            .await
            .is_err(),
        "the refused stop closed the open preview"
    );

    drop(stream);
    drop(viewer);
    viewing.abort();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while summary_of(&mut sender, &busy).await["activeOperations"] != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the tunnel never closed"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (status, recent) = stop_if_idle(&mut sender, &busy, "ifIdleForMs=60000").await;
    assert_eq!(
        (status, recent["error"].as_str()),
        (409, Some("not_idle")),
        "{recent}"
    );
    let (status, stopped) = stop_if_idle(&mut sender, &busy, "ifIdleForMs=0").await;
    assert_eq!(
        (status, &stopped["state"]),
        (200, &"stopped".into()),
        "{stopped}"
    );
    let (status, again) = stop_if_idle(&mut sender, &busy, "ifIdleForMs=0").await;
    assert_eq!(
        (status, &again["state"]),
        (200, &"stopped".into()),
        "{again}"
    );
    let (status, invalid) = stop_if_idle(&mut sender, &busy, "ifIdleForMs=-1").await;
    assert_eq!(
        (status, invalid["error"].as_str()),
        (400, Some("invalid_request"))
    );
}

#[tokio::test]
async fn an_exec_begun_after_an_idle_listing_survives_conditional_stop_and_hibernate() {
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon.service(daemon.runtime().await).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let body = r#"{"image":"default","start":true,"network":{"mode":"blocked"}}"#;
    let (_, _, created) = reply(&mut sender, json_request("POST", "/v1/sandboxes", body)).await;
    let id = created["id"].as_str().unwrap().to_string();
    assert!(idle_ids(&mut sender, "idle=true").await.contains(&id));

    let (mut runner, running) = connect(service.clone()).await;
    let response = runner
        .send_request(json_request(
            "POST",
            &format!("/v1/sandboxes/{id}/exec"),
            r#"{"argv":["sleep","600"]}"#,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut output = response.into_body();
    let first = output.frame().await.unwrap().unwrap().into_data().unwrap();
    assert!(
        String::from_utf8_lossy(&first).contains("stdout"),
        "{first:?}"
    );

    let (status, _, refused) = reply(
        &mut sender,
        json_request(
            "POST",
            &format!("/v1/sandboxes/{id}/hibernate?ifIdleForMs=0"),
            "",
        ),
    )
    .await;
    assert_eq!(
        (status, refused["error"].as_str()),
        (409, Some("not_idle")),
        "{refused}"
    );
    let (status, refused) = stop_if_idle(&mut sender, &id, "ifIdleForMs=0").await;
    assert_eq!(
        (status, refused["error"].as_str()),
        (409, Some("not_idle")),
        "{refused}"
    );
    let still = summary_of(&mut sender, &id).await;
    assert_eq!(
        (&still["state"], &still["activeOperations"]),
        (&"started".into(), &1.into())
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), output.frame())
            .await
            .is_err(),
        "the refused stop ended the exec"
    );

    drop(output);
    drop(runner);
    running.abort();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while summary_of(&mut sender, &id).await["activeOperations"] != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the exec never ended"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (status, stopped) = stop_if_idle(&mut sender, &id, "ifIdleForMs=0").await;
    assert_eq!(
        (status, &stopped["state"]),
        (200, &"stopped".into()),
        "{stopped}"
    );
}

#[tokio::test]
async fn a_conditional_stop_counts_an_operation_that_took_its_agent_before_the_stop() {
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon.service(daemon.runtime().await).await;
    let created = service
        .create(
            serde_json::from_str(r#"{"image":"default","network":{"mode":"blocked"}}"#).unwrap(),
            false,
        )
        .await
        .unwrap();
    let id = created.meta.id;
    service.start(&id).await.unwrap();
    let (operation, _agent, _) = service.running_agent(&id, None, false).await.unwrap();
    let refused = service.stop_if_idle(&id, 0).await.unwrap_err();
    assert_eq!((refused.status(), refused.code()), (409, "not_idle"));
    assert_eq!(service.summary(operation.entry()).unwrap().state, "started");
    drop(operation);
    let stopped = service.stop_if_idle(&id, 0).await.unwrap();
    assert_eq!(stopped.state, "stopped");
}

#[tokio::test]
async fn an_open_preview_counts_as_an_operation_and_keeps_its_sandbox_out_of_idle() {
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon.service(daemon.runtime().await).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let body = r#"{"image":"default","start":true,"network":{"mode":"blocked"}}"#;
    let (status, _, watched) =
        reply(&mut sender, json_request("POST", "/v1/sandboxes", body)).await;
    assert_eq!(status, 200, "{watched}");
    let watched = watched["id"].as_str().unwrap().to_string();
    let (_, _, quiet) = reply(&mut sender, json_request("POST", "/v1/sandboxes", body)).await;
    let quiet = quiet["id"].as_str().unwrap().to_string();
    let (_, _, stopped) = reply(
        &mut sender,
        json_request("POST", "/v1/sandboxes", r#"{"image":"default"}"#),
    )
    .await;
    let stopped = stopped["id"].as_str().unwrap().to_string();
    let fresh = summary_of(&mut sender, &watched).await;
    assert_eq!(
        (&fresh["activeOperations"], &fresh["openPreviews"]),
        (&0.into(), &0.into())
    );

    let (_, _, link) = reply(
        &mut sender,
        json_request(
            "POST",
            &format!("/v1/sandboxes/{watched}/preview"),
            r#"{"port":8080,"ttlSeconds":600}"#,
        ),
    )
    .await;
    let (mut viewer, viewing) = connect(service.clone()).await;
    let response = viewer
        .send_request(
            Request::get(link["path"].as_str().unwrap())
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut stream = response.into_body();
    let _ = stream.frame().await;

    let open = summary_of(&mut sender, &watched).await;
    assert_eq!(
        (&open["activeOperations"], &open["openPreviews"]),
        (&1.into(), &1.into())
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    let idle = idle_ids(&mut sender, "idle=true&idleForMs=100").await;
    assert_eq!(
        idle,
        std::slice::from_ref(&quiet),
        "only the started sandbox nobody watches"
    );
    assert!(!idle_ids(&mut sender, "idle=true").await.contains(&watched));
    assert_eq!(
        idle_ids(&mut sender, "").await.len(),
        3,
        "without idle every sandbox is listed"
    );

    drop(stream);
    drop(viewer);
    viewing.abort();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let closed = summary_of(&mut sender, &watched).await;
        if closed["activeOperations"] == 0 {
            assert_eq!(closed["openPreviews"], 0);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the tunnel never closed"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !idle_ids(&mut sender, "idle=true&idleForMs=300")
            .await
            .contains(&watched)
    );
    tokio::time::sleep(Duration::from_millis(350)).await;
    let idle = idle_ids(&mut sender, "idle=true&idleForMs=300").await;
    assert!(idle.contains(&watched) && idle.contains(&quiet));
    assert!(!idle.contains(&stopped));

    for query in ["idle=yes", "idleForMs=10", "idle=true&idleForMs=-1"] {
        let (status, _, body) = reply(
            &mut sender,
            json_request("GET", &format!("/v1/sandboxes?{query}"), ""),
        )
        .await;
        assert_eq!(status, 400, "{query}: {body}");
    }
}

async fn scrape(
    sender: &mut hyper::client::conn::http1::SendRequest<Full<Bytes>>,
) -> std::collections::BTreeMap<String, f64> {
    let response = sender
        .send_request(json_request("GET", "/metrics", ""))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; version=0.0.4; charset=utf-8"
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8(body.to_vec()).unwrap();
    crate::metrics::tests::check_format(&text);
    text.lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| {
            let (name, value) = line.rsplit_once(' ').unwrap();
            (name.to_string(), value.parse().unwrap())
        })
        .collect()
}

#[tokio::test]
async fn metrics_count_lifecycle_refusals_and_boots_without_naming_a_sandbox() {
    let daemon = crate::testing::Daemon::with_guest();
    let runtime = daemon.runtime_with(Duration::from_secs(60), 1).await;
    let service = daemon.service(runtime).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let unauthorized = sender
        .send_request(
            Request::get("/metrics")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401);
    let (mut sender, _connection) = connect(service.clone()).await;
    let (status, _, started) = reply(
        &mut sender,
        json_request(
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","start":true,"network":{"mode":"blocked"},"labels":{"team":"secret-team"}}"#,
        ),
    )
    .await;
    assert_eq!(status, 200, "{started}");
    let started = started["id"].as_str().unwrap().to_string();
    let (_, _, waiting) = reply(
        &mut sender,
        json_request("POST", "/v1/sandboxes", r#"{"image":"default"}"#),
    )
    .await;
    let waiting = waiting["id"].as_str().unwrap().to_string();
    let (status, _, _) = reply(
        &mut sender,
        json_request("POST", &format!("/v1/sandboxes/{waiting}/start"), ""),
    )
    .await;
    assert_eq!(status, 429);
    let (status, _, _) = reply(
        &mut sender,
        json_request("POST", "/v1/run", r#"{"argv":["true"]}"#),
    )
    .await;
    assert_eq!(status, 429);

    let metrics = scrape(&mut sender).await;
    for (series, value) in [
        ("kumobad_sandboxes_created_total", 2.0),
        ("kumobad_sandboxes_started_total", 1.0),
        ("kumobad_sandboxes_stopped_total{reason=\"api\"}", 0.0),
        ("kumobad_sandboxes_stopped_total{reason=\"crash\"}", 0.0),
        ("kumobad_sandboxes_deleted_total", 0.0),
        ("kumobad_capacity_refusals_total", 2.0),
        ("kumobad_boot_failures_total", 0.0),
        ("kumobad_boot_seconds_count", 1.0),
        ("kumobad_boot_seconds_bucket{le=\"+Inf\"}", 1.0),
        ("kumobad_disk_copy_seconds_count", 2.0),
        ("kumobad_running", 1.0),
        ("kumobad_max_running", 1.0),
        ("kumobad_sandboxes{state=\"running\"}", 1.0),
        ("kumobad_sandboxes{state=\"stopped\"}", 1.0),
        ("kumobad_active_operations", 0.0),
        ("kumobad_open_previews", 0.0),
        ("kumobad_draining", 0.0),
    ] {
        assert_eq!(metrics.get(series), Some(&value), "{series}: {metrics:?}");
    }
    assert!(metrics["kumobad_disk_free_bytes"] > 0.0);
    assert!(metrics["kumobad_disk_total_bytes"] >= metrics["kumobad_disk_free_bytes"]);
    assert!(
        metrics.keys().all(|series| !series.contains(&started)
            && !series.contains(&waiting)
            && !series.contains("secret-team")),
        "{metrics:?}"
    );

    let (status, _, _) = reply(
        &mut sender,
        json_request("POST", &format!("/v1/sandboxes/{started}/stop"), ""),
    )
    .await;
    assert_eq!(status, 200);
    let (status, _, _) = reply(
        &mut sender,
        json_request("DELETE", &format!("/v1/sandboxes/{waiting}"), ""),
    )
    .await;
    assert_eq!(status, 200);
    service.set_drain(crate::service::Drain::On { strict: false });
    let metrics = scrape(&mut sender).await;
    for (series, value) in [
        ("kumobad_sandboxes_stopped_total{reason=\"api\"}", 1.0),
        ("kumobad_sandboxes_deleted_total", 1.0),
        ("kumobad_running", 0.0),
        ("kumobad_sandboxes{state=\"running\"}", 0.0),
        ("kumobad_sandboxes{state=\"stopped\"}", 1.0),
        ("kumobad_draining", 1.0),
    ] {
        assert_eq!(metrics.get(series), Some(&value), "{series}: {metrics:?}");
    }
}

#[tokio::test]
async fn capacity_counts_the_slots_in_use_against_the_limit() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime_with(Duration::from_secs(60), 3).await;
    let service = daemon.service(runtime.clone()).await;
    let (mut sender, _connection) = connect(service).await;
    let (status, _, body) = reply(&mut sender, json_request("GET", "/v1/capacity", "")).await;
    assert_eq!(status, 200);
    assert_eq!(
        (body["running"].clone(), body["maxRunning"].clone()),
        (0.into(), 3.into())
    );
    assert_eq!(
        body["maxRunningSource"],
        serde_json::json!({"mode": "fixed"})
    );
    let _slot = runtime
        .reserve(&kumoba::SandboxConfig::new(daemon.image()), Duration::ZERO)
        .await
        .unwrap();
    let (_, _, body) = reply(&mut sender, json_request("GET", "/v1/capacity", "")).await;
    assert_eq!(body["running"], 1);
    assert_eq!(
        body.get("macosRunning").is_some(),
        cfg!(target_os = "macos")
    );
}

#[tokio::test]
async fn capacity_says_how_an_auto_limit_was_derived() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime_with(Duration::from_secs(60), 2).await;
    let source = crate::max_running::Source::Auto {
        host_memory_mib: 65536,
        memory_from: crate::max_running::CountedFrom::Host,
        reserved_mib: 2048,
        sandbox_mib: 8192,
        host_cpus: 4,
        cpus_from: crate::max_running::CountedFrom::Cgroup,
        sandbox_cpus: 2,
    };
    let service = daemon.service_limited_by(runtime, source).await;
    let (mut sender, _connection) = connect(service).await;
    let (status, _, body) = reply(&mut sender, json_request("GET", "/v1/capacity", "")).await;
    assert_eq!(status, 200);
    assert_eq!(body["maxRunning"], 2);
    assert_eq!(
        body["maxRunningSource"],
        serde_json::json!({
            "mode": "auto",
            "hostMemoryMib": 65536,
            "memoryFrom": "host",
            "reservedMib": 2048,
            "sandboxMib": 8192,
            "hostCpus": 4,
            "cpusFrom": "cgroup",
            "sandboxCpus": 2,
        })
    );
}

#[tokio::test]
async fn a_create_takes_and_ignores_fleet_placement() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let (mut sender, _connection) = connect(service).await;
    let (status, _, body) = reply(
        &mut sender,
        json_request(
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","placement":{"zone":"a","weights":{"gpu":2}}}"#,
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.get("placement").is_none(), "{body}");
    for (path, request) in [
        (
            "/v1/sandboxes",
            r#"{"image":"default","placement":"zone=a"}"#,
        ),
        ("/v1/sandboxes", r#"{"image":"default","placment":{}}"#),
        ("/v1/run", r#"{"argv":["true"],"placement":["a"]}"#),
    ] {
        let (status, _, body) = reply(&mut sender, json_request("POST", path, request)).await;
        assert_eq!(status, 400, "{request}: {body}");
    }
    let run: crate::model::RunRequest =
        serde_json::from_str(r#"{"argv":["true"],"placement":{"zone":"a"}}"#).unwrap();
    assert_eq!(run.split().0.placement["zone"], "a");
}

#[tokio::test]
async fn create_with_start_waits_for_a_slot_when_asked() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime_with(Duration::from_secs(60), 1).await;
    let service = daemon.service(runtime.clone()).await;
    let slot = runtime
        .reserve(&kumoba::SandboxConfig::new(daemon.image()), Duration::ZERO)
        .await
        .unwrap();
    let (mut sender, _connection) = connect(service).await;
    let request = json_request(
        "POST",
        "/v1/sandboxes",
        r#"{"image":"default","start":true,"waitMs":10000,"network":{"mode":"blocked"}}"#,
    );
    let waiting = tokio::spawn(async move { sender.send_request(request).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiting.is_finished());
    assert!(
        sandbox_dirs(&daemon).is_empty(),
        "nothing is copied while waiting"
    );
    drop(slot);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while runtime.list().await.unwrap().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the waiting create never got the freed slot"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(runtime.capacity().running, 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !waiting.is_finished(),
        "the boot asked for a second slot instead of using the one it waited for"
    );
    assert_eq!(runtime.capacity().running, 1);
    waiting.abort();
}

#[tokio::test]
async fn create_refuses_a_wait_without_start_or_over_the_cap() {
    for body in [
        r#"{"image":"default","waitMs":1000}"#,
        r#"{"image":"default","start":true,"waitMs":600001}"#,
        r#"{"argv":["true"],"waitMs":600001}"#,
    ] {
        let path = if body.contains("argv") {
            "/v1/run"
        } else {
            "/v1/sandboxes"
        };
        let (status, body) = api_error(json_request("POST", path, body)).await;
        assert_eq!(status, 400, "{body}");
        assert!(
            body["message"].as_str().unwrap().contains("waitMs"),
            "{body}"
        );
    }
}

#[tokio::test]
async fn a_create_with_start_that_fails_to_boot_leaves_no_sandbox() {
    let daemon = crate::testing::Daemon::new();
    let runtime = daemon.runtime_booting_for(Duration::from_millis(300)).await;
    let service = daemon.service(runtime.clone()).await;
    let (mut sender, _connection) = connect(service).await;
    let (status, _, body) = reply(
        &mut sender,
        json_request(
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","start":true,"network":{"mode":"blocked"}}"#,
        ),
    )
    .await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(runtime.list().await.unwrap(), Vec::new());
    assert_eq!(sandbox_dirs(&daemon), Vec::<String>::new());
    assert_eq!(runtime.capacity().running, 0);
}

async fn api_error<B>(request: Request<B>) -> (u16, serde_json::Value)
where
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    use hyper_util::rt::TokioIo;
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let (server, client) = UnixStream::pair().unwrap();
    crate::listen::serve(
        server,
        Arc::new(super::Api {
            service,
            tokens: Arc::new(crate::tokens::Tokens::fixed(b"token")),
        }),
        super::Listener::Api,
        crate::listen::Limits::default(),
    );
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(client))
        .await
        .unwrap();
    tokio::spawn(connection);
    let response = sender.send_request(request).await.unwrap();
    let status = response.status().as_u16();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

fn json_request(method: &str, path: &str, body: &'static str) -> Request<Full<Bytes>> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer token")
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from_static(body.as_bytes())))
        .unwrap()
}

fn get(path: &str) -> Request<http_body_util::Empty<Bytes>> {
    Request::get(path)
        .header("authorization", "Bearer token")
        .body(http_body_util::Empty::new())
        .unwrap()
}

#[tokio::test]
async fn create_run_and_update_refuse_a_label_key_a_filter_cannot_match() {
    for (method, path, body) in [
        (
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","labels":{"task:id":"1"}}"#,
        ),
        (
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","labels":{"":"1"}}"#,
        ),
        (
            "POST",
            "/v1/run",
            r#"{"argv":["true"],"labels":{"task:id":"1"}}"#,
        ),
        (
            "PATCH",
            "/v1/sandboxes/missing",
            r#"{"labels":{"task:id":"1"}}"#,
        ),
    ] {
        let (status, reply) = api_error(json_request(method, path, body)).await;
        assert_eq!(status, 400, "{method} {path} {body}: {reply}");
        assert_eq!(reply["error"], "invalid_request", "{method} {path}");
        assert!(
            reply["message"]
                .as_str()
                .unwrap()
                .contains("must not be empty or contain `:`"),
            "{reply}"
        );
    }
}

#[tokio::test]
async fn list_refuses_query_parameters_it_does_not_take() {
    let (status, body) = api_error(get("/v1/sandboxes?labels=task:x")).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "invalid_request");
    assert_eq!(
        body["message"],
        "unknown query parameter labels: this route takes label, limit, idle, idleForMs"
    );
}

#[tokio::test]
async fn list_refuses_a_limit_that_is_not_a_whole_number() {
    for limit in ["abc", "-1", "1.5", ""] {
        let (status, body) = api_error(get(&format!("/v1/sandboxes?limit={limit}"))).await;
        assert_eq!(status, 400, "limit={limit}");
        assert_eq!(body["error"], "invalid_request", "limit={limit}");
    }
}

#[tokio::test]
async fn list_takes_the_parameters_it_declares() {
    let (status, body) = api_error(get("/v1/sandboxes?label=task:x&limit=0")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["sandboxes"], serde_json::json!([]));
}

#[tokio::test]
async fn a_route_without_query_parameters_refuses_any() {
    let (status, body) = api_error(get("/v1/images?verbose=1")).await;
    assert_eq!(status, 400);
    assert_eq!(
        body["message"],
        "unknown query parameter verbose: this route takes none"
    );
}

#[tokio::test]
async fn a_misspelled_file_parameter_is_refused_before_the_sandbox_is_looked_up() {
    let (status, body) =
        api_error(get("/v1/sandboxes/missing/files?path=/etc/hosts&usr=root")).await;
    assert_eq!(status, 400);
    assert_eq!(
        body["message"],
        "unknown query parameter usr: this route takes path, user"
    );
}

#[tokio::test]
async fn a_bad_preview_token_is_forbidden_not_internal() {
    let request = Request::get("/v1/preview/not-a-token/")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (status, body) = api_error(request).await;
    assert_eq!(status, 403);
    assert_eq!(body["error"], "forbidden");
}

#[test]
fn gateway_statuses_have_their_own_codes() {
    for (status, code) in [
        (403, "forbidden"),
        (502, "bad_gateway"),
        (504, "gateway_timeout"),
        (500, "internal"),
    ] {
        assert_eq!(
            crate::service::ApiError::Status(status, String::new()).code(),
            code
        );
    }
}

#[tokio::test]
async fn a_request_body_over_the_limit_is_request_too_large() {
    let request = Request::post("/v1/sandboxes")
        .header("authorization", "Bearer token")
        .body(Full::new(Bytes::from(vec![b' '; super::JSON_LIMIT + 1])))
        .unwrap();
    let (status, body) = api_error(request).await;
    assert_eq!(status, 413);
    assert_eq!(body["error"], "request_too_large");
}

#[tokio::test(start_paused = true)]
async fn a_request_body_that_never_arrives_is_request_timeout() {
    let (_open, receiver) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, Infallible>>(1);
    let request = Request::post("/v1/sandboxes")
        .header("authorization", "Bearer token")
        .body(StreamBody::new(
            tokio_stream::wrappers::ReceiverStream::new(receiver),
        ))
        .unwrap();
    let (status, body) = api_error(request).await;
    assert_eq!(status, 408);
    assert_eq!(body["error"], "request_timeout");
}

#[test]
fn the_desktop_link_prefers_the_stream_viewer_only_when_it_runs() {
    use super::{STREAM_VIEW, VNC_VIEW, desktop_view};
    use crate::model::DesktopViewer::{Stream, Vnc};
    use serde_json::{Value, json};
    let both = json!({"view": true, "novnc": true});
    assert_eq!(desktop_view(Stream, &both), STREAM_VIEW);
    assert_eq!(desktop_view(Vnc, &both), VNC_VIEW);
    assert_eq!(desktop_view(Stream, &json!({"novnc": true})), VNC_VIEW);
    assert_eq!(desktop_view(Stream, &json!({"view": false})), VNC_VIEW);
    assert_eq!(desktop_view(Stream, &Value::Null), VNC_VIEW);
}

#[test]
fn only_a_stream_view_whose_engine_took_the_watch_token_offers_a_watch_link() {
    use super::{STREAM_VIEW, VNC_VIEW, offers_watch};
    use serde_json::{Value, json};
    let watching = json!({"view": true, "novnc": true, "watch": true});
    assert!(offers_watch(STREAM_VIEW, &watching));
    assert!(!offers_watch(VNC_VIEW, &watching));
    assert!(!offers_watch(
        STREAM_VIEW,
        &json!({"view": true, "novnc": true})
    ));
    assert!(!offers_watch(
        STREAM_VIEW,
        &json!({"view": true, "watch": false})
    ));
    assert!(!offers_watch(
        STREAM_VIEW,
        &json!({"view": true, "watch": "yes"})
    ));
    assert!(!offers_watch(STREAM_VIEW, &Value::Null));
}

#[test]
fn the_view_token_replaces_whatever_token_the_browser_sent() {
    use super::with_view_token;
    assert_eq!(with_view_token(None, "ours"), "token=ours");
    assert_eq!(with_view_token(Some(""), "ours"), "token=ours");
    assert_eq!(
        with_view_token(Some("token=guess&view=1&token=again&&x"), "ours"),
        "view=1&x&token=ours"
    );
    assert_eq!(
        with_view_token(Some("mytoken=keep"), "ours"),
        "mytoken=keep&token=ours"
    );
}

async fn link_body(link: super::DesktopLink<'_>) -> (serde_json::Value, Arc<super::Service>) {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let response = super::desktop_link(&service, "s1", &link);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (serde_json::from_slice(&bytes).unwrap(), service)
}

fn claims_of(service: &super::Service, path: &str) -> crate::preview::PreviewClaims {
    let token = path
        .trim_start_matches("/v1/preview/")
        .split('/')
        .next()
        .unwrap();
    service
        .preview_key
        .verify(token, crate::service::now_ms())
        .unwrap()
}

#[tokio::test]
async fn the_desktop_link_says_whether_the_screen_has_drawn() {
    use super::{DesktopLink, STREAM_VIEW};
    use serde_json::json;
    let processes = json!({"view": true});
    let link = |painted| DesktopLink {
        view: STREAM_VIEW,
        host_view: false,
        watch: false,
        ttl_seconds: 60,
        processes: &processes,
        painted,
        size: None,
    };
    let (drawn, _) = link_body(link(Some(true))).await;
    assert_eq!(drawn["painted"], true);
    assert!(drawn.get("warning").is_none());
    let (dark, _) = link_body(link(Some(false))).await;
    assert_eq!(dark["painted"], false);
    assert!(
        dark["warning"]
            .as_str()
            .unwrap()
            .contains("did not draw within 20 s")
    );
    let (host, _) = link_body(link(None)).await;
    assert!(host.get("painted").is_none() && host.get("warning").is_none());
}

#[test]
fn a_desktop_size_comes_whole_and_within_the_allowed_range() {
    use super::requested_size;
    assert_eq!(requested_size(None, None).unwrap(), None);
    for (width, height) in [(1920, 1080), (1366, 768), (4096, 4096), (320, 240)] {
        assert_eq!(
            requested_size(Some(width), Some(height)).unwrap(),
            Some((width, height))
        );
    }
    for (width, height) in [(319, 480), (4097, 1600), (1920, 239), (1920, 4097)] {
        let error = requested_size(Some(width), Some(height)).unwrap_err();
        assert_eq!(error.status(), 400);
        assert!(error.to_string().contains("320 to 4096"));
    }
    for (width, height) in [(Some(1920), None), (None, Some(1080))] {
        assert!(
            requested_size(width, height)
                .unwrap_err()
                .to_string()
                .contains("together")
        );
    }
}

#[tokio::test]
async fn the_desktop_link_reports_the_screen_size_it_found() {
    use super::{DesktopLink, STREAM_VIEW};
    use serde_json::json;
    let processes = json!({"view": true});
    let link = |size| DesktopLink {
        view: STREAM_VIEW,
        host_view: false,
        watch: false,
        ttl_seconds: 60,
        processes: &processes,
        painted: Some(true),
        size,
    };
    let (sized, _) = link_body(link(Some((1920, 1080)))).await;
    assert_eq!(
        (sized["width"].clone(), sized["height"].clone()),
        (json!(1920), json!(1080))
    );
    let (unknown, _) = link_body(link(None)).await;
    assert!(unknown.get("width").is_none() && unknown.get("height").is_none());
}

#[tokio::test]
async fn the_desktop_link_carries_a_watch_link_only_when_one_was_offered() {
    use super::{DesktopLink, STREAM_VIEW, VNC_VIEW};
    use crate::preview::Access;
    use serde_json::json;
    let processes = json!({"view": true});
    let link = |view, host_view, watch| DesktopLink {
        view,
        host_view,
        watch,
        ttl_seconds: 60,
        processes: &processes,
        painted: None,
        size: None,
    };
    for host_view in [false, true] {
        let (body, service) = link_body(link(STREAM_VIEW, host_view, true)).await;
        let control = claims_of(&service, body["path"].as_str().unwrap());
        let watch = claims_of(&service, body["watchPath"].as_str().unwrap());
        assert_eq!(control.access, Access::Control);
        assert_eq!(watch.access, Access::Watch);
        assert_eq!(
            (watch.port, watch.host_view, watch.exp_ms),
            (control.port, host_view, control.exp_ms)
        );
        assert!(control.view && watch.view);
        assert_ne!(body["watchPath"], body["path"]);
        assert!(body.get("watchUrl").is_some());
    }
    for (view, watch) in [(STREAM_VIEW, false), (VNC_VIEW, true)] {
        let (body, service) = link_body(link(view, false, watch)).await;
        assert!(body.get("watchUrl").is_none() && body.get("watchPath").is_none());
        let control = claims_of(&service, body["path"].as_str().unwrap());
        assert_eq!(control.access, Access::Control);
        assert_eq!(control.view, view == STREAM_VIEW);
    }
}

#[tokio::test]
async fn a_watch_link_opens_nothing_but_a_live_view() {
    use crate::preview::{Access, PreviewClaims};
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    for port in [3000, 6090] {
        let token = service.preview_key.sign(&PreviewClaims {
            sandbox_id: "s1".into(),
            port,
            exp_ms: crate::service::now_ms() + 60_000,
            host_view: false,
            view: false,
            access: Access::Watch,
        });
        let (server, client) = UnixStream::pair().unwrap();
        crate::listen::serve(
            server,
            Arc::new(super::Api {
                service: service.clone(),
                tokens: Arc::new(crate::tokens::Tokens::fixed(b"token")),
            }),
            super::Listener::Browser,
            crate::listen::Limits::default(),
        );
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(client))
                .await
                .unwrap();
        tokio::spawn(connection);
        let request = Request::builder()
            .uri(format!("/v1/preview/{token}/"))
            .header("host", "127.0.0.1:7789")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = sender.send_request(request).await.unwrap();
        assert_eq!(response.status(), 403, "port {port}");
    }
}

fn claim(
    port: u16,
    host_view: bool,
    view: bool,
    access: crate::preview::Access,
) -> crate::preview::PreviewClaims {
    crate::preview::PreviewClaims {
        sandbox_id: "s1".into(),
        port,
        exp_ms: 1,
        host_view,
        view,
        access,
    }
}

#[test]
fn each_link_reaches_the_engine_with_its_own_token_and_exposed_apps_keep_theirs() {
    use super::forwarded_target;
    use crate::preview::{Access, PreviewKey};
    let key = PreviewKey::from_bytes(&[7; 32]);
    let tokens = key.view_tokens("s1");
    let query = Some("token=app&x=1");
    let sent =
        |claims, guest_stream| forwarded_target(&key, &claims, guest_stream, "stream", query);
    let control = format!("/stream?x=1&token={}", tokens.control);
    let watch = format!("/stream?x=1&token={}", tokens.watch);
    assert_eq!(
        sent(claim(6090, false, false, Access::Control), true),
        control
    );
    assert_eq!(
        sent(claim(6090, false, false, Access::Control), false),
        "/stream?token=app&x=1"
    );
    assert_eq!(
        sent(claim(3000, false, false, Access::Control), false),
        "/stream?token=app&x=1"
    );
    assert_eq!(
        forwarded_target(
            &key,
            &claim(3000, false, false, Access::Control),
            false,
            "",
            None
        ),
        "/"
    );
    assert_eq!(
        sent(claim(6090, false, false, Access::Watch), true),
        "/stream?token=app&x=1"
    );
    for (host_view, view) in [(false, true), (true, false), (true, true)] {
        for guest_stream in [false, true] {
            assert_eq!(
                sent(claim(6090, host_view, view, Access::Control), guest_stream),
                control
            );
            assert_eq!(
                sent(claim(6090, host_view, view, Access::Watch), guest_stream),
                watch
            );
        }
    }
}

#[test]
fn a_watch_link_asks_the_engine_only_for_its_page_and_stream() {
    use super::watch_may_ask;
    use crate::preview::Access;
    use hyper::Method;
    let view = claim(6090, false, true, Access::Watch);
    let host = claim(6090, true, false, Access::Watch);
    for rest in ["", "index.html", "viewer.js", "view.js", "stream"] {
        assert!(watch_may_ask(&view, &Method::GET, rest), "{rest}");
        assert!(watch_may_ask(&host, &Method::GET, rest), "{rest}");
        assert!(!watch_may_ask(&view, &Method::POST, rest), "{rest}");
        assert!(!watch_may_ask(&view, &Method::HEAD, rest), "{rest}");
    }
    for rest in [
        "admin",
        "stream/",
        "./stream",
        "index.html/x",
        "vnc.html",
        "api/state",
    ] {
        assert!(!watch_may_ask(&view, &Method::GET, rest), "{rest}");
    }
    assert!(!watch_may_ask(
        &claim(6090, false, false, Access::Watch),
        &Method::GET,
        ""
    ));
}

struct Relayed {
    status: u16,
    headers: hyper::HeaderMap,
}

async fn through_proxy(
    socket: &std::path::Path,
    claims: &crate::preview::PreviewClaims,
    method: &str,
    forwarded: &str,
    upgrade: bool,
) -> Result<Relayed, u16> {
    let mut builder = Request::builder().method(method).uri("/v1/preview/tok/x");
    if upgrade {
        builder = builder
            .header("upgrade", "websocket")
            .header("connection", "upgrade")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("sec-websocket-version", "13");
    }
    let mut request = builder.body(Full::new(Bytes::from_static(b"x"))).unwrap();
    let connect = || async { Ok(UnixStream::connect(socket).await?) };
    let tunnel = super::forward_request(&mut request, connect, forwarded, claims.port)
        .await
        .unwrap();
    super::relay_response(tunnel, &mut request, "tok", "/x", true, claims.access, ())
        .await
        .map(|response| Relayed {
            status: response.status().as_u16(),
            headers: response.headers().clone(),
        })
        .map_err(|error| error.status())
}

async fn relayed_stream(
    socket: &std::path::Path,
    claims: &crate::preview::PreviewClaims,
    forwarded: &str,
) -> Result<u16, u16> {
    through_proxy(socket, claims, "GET", forwarded, true)
        .await
        .map(|relayed| relayed.status)
}

fn guest_app(socket: &std::path::Path, head: &'static str) {
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = super::read_head(&mut conn).await;
                let _ = conn.write_all(head.as_bytes()).await;
            });
        }
    });
}

#[tokio::test]
async fn a_watch_link_gets_an_answer_only_when_the_engine_says_it_granted_watching() {
    use super::forwarded_target;
    use crate::preview::{Access, PreviewKey};
    let dir = tempfile::tempdir().unwrap();
    let key = PreviewKey::from_bytes(&[7; 32]);
    let tokens = key.view_tokens("s1");
    let (tokened, open) = (
        dir.path().join("tokened.sock"),
        dir.path().join("open.sock"),
    );
    engine(&tokened, Some(&tokens));
    engine(&open, None);
    let watch = claim(6090, false, true, Access::Watch);
    let control = claim(6090, false, true, Access::Control);
    let exposed = claim(6090, false, false, Access::Control);
    let to = |claims, rest| forwarded_target(&key, claims, true, rest, Some("token=guess"));
    let stream = |claims| to(claims, "stream");
    assert_eq!(
        relayed_stream(&tokened, &watch, &stream(&watch)).await,
        Ok(101)
    );
    assert_eq!(
        relayed_stream(&tokened, &control, &stream(&control)).await,
        Ok(101)
    );
    assert_eq!(
        relayed_stream(&tokened, &exposed, &stream(&exposed)).await,
        Ok(101)
    );
    assert_eq!(
        relayed_stream(&open, &watch, &stream(&watch)).await,
        Err(409)
    );
    assert_eq!(
        relayed_stream(&open, &control, &stream(&control)).await,
        Ok(101)
    );
    assert_eq!(
        relayed_stream(&tokened, &watch, &stream(&control)).await,
        Err(409)
    );
    for rest in ["", "viewer.js", "view.js"] {
        let page = through_proxy(&tokened, &watch, "GET", &to(&watch, rest), false)
            .await
            .unwrap();
        assert_eq!(page.status, 200, "{rest}");
        assert!(page.headers.get("x-kumoba-access").is_none());
        assert_eq!(
            through_proxy(&open, &watch, "GET", &to(&watch, rest), false)
                .await
                .err(),
            Some(409)
        );
    }
    let streamed = through_proxy(&tokened, &watch, "GET", &stream(&watch), true)
        .await
        .unwrap();
    assert!(streamed.headers.get("x-kumoba-access").is_none());
}

#[test]
fn the_helper_gets_the_control_token_then_the_watch_token_on_stdin() {
    let tokens = crate::preview::PreviewKey::from_bytes(&[7; 32]).view_tokens("s1");
    let (name, value, input) = super::helper_tokens(&tokens);
    assert_eq!((name, value), ("KUMOBA_DESKTOP_VIEW_TOKENS", "stdin"));
    assert_eq!(input, format!("{}\n{}\n", tokens.control, tokens.watch));
}

#[tokio::test]
async fn a_watch_link_reaches_no_other_app_on_the_live_view_port() {
    use crate::preview::Access;
    let dir = tempfile::tempdir().unwrap();
    let watch = claim(6090, false, true, Access::Watch);
    let plain = dir.path().join("plain.sock");
    guest_app(&plain, "HTTP/1.0 200 OK\r\ncontent-length: 2\r\n\r\nhi");
    let upgraded = dir.path().join("upgraded.sock");
    guest_app(
        &upgraded,
        "HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: upgrade\r\n\r\n",
    );
    for method in ["GET", "POST"] {
        assert_eq!(
            through_proxy(&plain, &watch, method, "/admin", false)
                .await
                .err(),
            Some(409)
        );
    }
    assert_eq!(relayed_stream(&upgraded, &watch, "/stream").await, Err(409));
    let exposed = claim(6090, false, false, Access::Control);
    assert_eq!(
        through_proxy(&plain, &exposed, "POST", "/admin", false)
            .await
            .ok()
            .map(|r| r.status),
        Some(200)
    );
}

fn engine(socket: &std::path::Path, tokens: Option<&crate::preview::ViewTokens>) {
    let config = kumoba_view::Config {
        listen: format!("unix:{}", socket.display()),
        screen: Some("/dev/null".into()),
        token: tokens.map(|tokens| tokens.control.clone()),
        watch_token: tokens.map(|tokens| tokens.watch.clone()),
        ..kumoba_view::Config::default()
    };
    std::thread::spawn(move || kumoba_view::serve(&config));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::os::unix::net::UnixStream::connect(socket).is_err() {
        assert!(
            std::time::Instant::now() < deadline,
            "the engine did not listen"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

async fn stream_status(socket: &std::path::Path, query: &str) -> String {
    let mut engine = UnixStream::connect(socket).await.unwrap();
    engine
        .write_all(
            format!("GET /stream?{query} HTTP/1.1\r\nhost: 127.0.0.1:6090\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
    let (head, _) = super::read_head(&mut engine).await.unwrap();
    String::from_utf8_lossy(&head)
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn the_engine_takes_the_daemon_tokens_and_only_a_tokened_engine_passes_the_probe() {
    use super::{grants_watching, with_view_token};
    let dir = tempfile::tempdir().unwrap();
    let tokens = crate::preview::PreviewKey::from_bytes(&[7; 32]).view_tokens("s1");
    let (tokened, open) = (
        dir.path().join("tokened.sock"),
        dir.path().join("open.sock"),
    );
    engine(&tokened, Some(&tokens));
    engine(&open, None);
    let watch = tokens.watch.clone();
    let probe = |socket: std::path::PathBuf| {
        let watch = watch.clone();
        async move { grants_watching(UnixStream::connect(socket).await.unwrap(), &watch).await }
    };
    assert!(probe(tokened.clone()).await);
    assert!(!probe(open.clone()).await);
    let older = dir.path().join("older.sock");
    guest_app(&older, "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
    assert!(!probe(older).await);
    for token in [&tokens.watch, &tokens.control] {
        let query = with_view_token(Some("token=guess&view=1"), token);
        assert_eq!(stream_status(&tokened, &query).await, "400");
    }
    assert_eq!(stream_status(&tokened, "token=guess").await, "403");
    assert_eq!(stream_status(&tokened, "").await, "403");
}

async fn serve_once(response: hyper::Response<super::Body>) -> Served {
    use http_body_util::Empty;
    use hyper_util::rt::TokioIo;
    let (client_io, server_io) = tokio::io::duplex(1 << 16);
    let response = std::sync::Mutex::new(Some(response));
    tokio::spawn(async move {
        let service = hyper::service::service_fn(move |_request| {
            let response = response.lock().unwrap().take().unwrap();
            async move { Ok::<_, Infallible>(response) }
        });
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(server_io), service)
            .await;
    });
    let (mut request_sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(client_io))
            .await
            .unwrap();
    tokio::spawn(connection);
    request_sender
        .send_request(Request::get("/").body(Empty::<Bytes>::new()).unwrap())
        .await
}

async fn fetch_download(
    size: u64,
    sent: &[&'static [u8]],
) -> (Option<String>, Result<usize, String>) {
    let (sender, receiver) = tokio::sync::mpsc::channel(8);
    for chunk in sent {
        sender.send(Bytes::from_static(chunk)).await.unwrap();
    }
    let response = serve_once(super::sized_stream_response(size, receiver))
        .await
        .unwrap();
    let declared = response
        .headers()
        .get("x-file-size")
        .map(|value| value.to_str().unwrap().to_string());
    drop(sender);
    let body = response
        .into_body()
        .collect()
        .await
        .map(|collected| collected.to_bytes().len())
        .map_err(|error| error.to_string());
    (declared, body)
}

#[tokio::test]
async fn a_download_cut_short_fails_at_the_client() {
    let (declared, body) = fetch_download(10, &[b"abc"]).await;
    assert_eq!(declared.as_deref(), Some("10"));
    assert!(body.is_err(), "{body:?}");
}

#[tokio::test]
async fn a_complete_download_ends_cleanly() {
    let (declared, body) = fetch_download(10, &[b"abcd", b"efghij"]).await;
    assert_eq!(declared.as_deref(), Some("10"));
    assert_eq!(body, Ok(10));
    let (declared, body) = fetch_download(0, &[b""]).await;
    assert_eq!(declared.as_deref(), Some("0"));
    assert_eq!(body, Ok(0));
}

#[test]
fn reads_the_declared_body_length() {
    use super::declared_length;
    assert_eq!(
        declared_length("HTTP/1.0 200 OK\r\nContent-Type: text/html\r\nContent-Length: 42\r\n"),
        Some(42)
    );
    assert_eq!(
        declared_length("HTTP/1.0 200 OK\r\ncontent-length:7"),
        Some(7)
    );
    assert_eq!(
        declared_length("HTTP/1.0 200 OK\r\nContent-Type: text/html"),
        None
    );
}

#[test]
fn preview_redirects_stay_inside_their_preview() {
    use super::preview_location;
    let at = |location: &str| preview_location("tok", "/app/page?x=1", location);
    assert_eq!(
        at("/login?next=1").as_deref(),
        Some("/v1/preview/tok/login?next=1")
    );
    assert_eq!(at("step2").as_deref(), Some("/v1/preview/tok/app/step2"));
    assert_eq!(at("../up#top").as_deref(), Some("/v1/preview/tok/up#top"));
    for hostile in [
        "https://evil.example/",
        "//evil.example/",
        "/\\evil.example",
        "/\t/evil.example",
        "javascript:alert(1)",
        "http://guest.invalid:81/",
        "http://user@guest.invalid/",
        "data:text/html,hi",
    ] {
        assert_eq!(at(hostile), None, "{hostile}");
    }
}

fn mark_hibernated(state_dir: &std::path::Path, id: &str) {
    let dir = state_dir.join("sandboxes").join(id);
    let memory = dir.join("memory");
    std::fs::create_dir_all(&memory).unwrap();
    let manifest_path = dir.join("manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest["memory"] = serde_json::json!({
        "directory": memory,
        "fork": false,
    });
    std::fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

async fn create_hibernated(
    daemon: &crate::testing::Daemon,
    max_running: usize,
) -> (Arc<crate::service::Service>, String) {
    let runtime = daemon
        .runtime_with(Duration::from_secs(60), max_running)
        .await;
    let service = daemon.service(runtime.clone()).await;
    let id = service
        .create(
            serde_json::from_str(r#"{"image":"default","network":{"mode":"blocked"}}"#).unwrap(),
            false,
        )
        .await
        .unwrap()
        .meta
        .id;
    daemon.shut(&runtime, service).await;
    mark_hibernated(&daemon.state_dir(), &id);
    (daemon.service(runtime).await, id)
}

#[tokio::test]
async fn disconnect_during_restore_finishes_boot_without_an_open_operation() {
    for action in ["exec", "start", "resume"] {
        disconnect_during_restore(action).await;
    }
}

async fn disconnect_during_restore(action: &str) {
    let daemon = crate::testing::Daemon::with_deferred_guest();
    let (service, id) = create_hibernated(&daemon, 1).await;
    let (server, mut client) = UnixStream::pair().unwrap();
    let api = Arc::new(super::Api {
        service: service.clone(),
        tokens: Arc::new(crate::tokens::Tokens::fixed(b"token")),
    });
    let connection = Arc::downgrade(&api);
    crate::listen::serve(
        server,
        api,
        super::Listener::Api,
        crate::listen::Limits::default(),
    );
    let body = if action == "exec" {
        r#"{"argv":["/bin/true"]}"#
    } else {
        ""
    };
    let request = format!(
        "POST /v1/sandboxes/{id}/{action} HTTP/1.1\r\nHost: d\r\nAuthorization: Bearer token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    client.write_all(request.as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        // The worker has the restore path, but no agent has answered Hello yet.
        while daemon.boots().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(client);
        while connection.strong_count() != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        daemon.serve_guests();
        let entry = service.entry(&id).await.unwrap();
        drop(entry.sandbox.lock().await);
        let summary = service.summary(&entry).unwrap();
        assert_eq!(summary.state, "started");
        assert!(summary.meta.running());
        assert_eq!(summary.active_operations, 0);
        let _next = service.running_agent(&id, None, false).await.unwrap();
        assert_eq!(daemon.boots().len(), 1);
    })
    .await
    .expect("restore did not finish after disconnect");
}

#[tokio::test]
async fn patch_clears_auto_delete_only_for_an_explicit_null() {
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let (mut sender, _connection) = connect(service).await;
    let (_, _, created) = reply(
        &mut sender,
        json_request(
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","autoDeleteMinutes":1}"#,
        ),
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let path = format!("/v1/sandboxes/{id}");
    let clear = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        r#"{"autoHibernateMinutes":5,"autoDeleteMinutes":null}"#
    } else {
        r#"{"autoHibernateMinutes":0,"autoDeleteMinutes":null}"#
    };
    for (patch, expected) in [
        ("{}", serde_json::json!(1)),
        (clear, serde_json::Value::Null),
        (r#"{"autoDeleteMinutes":0}"#, serde_json::json!(0)),
        ("{}", serde_json::json!(0)),
    ] {
        let (status, _, updated) = reply(&mut sender, json_request("PATCH", &path, patch)).await;
        assert_eq!(status, 200, "{updated}");
        assert_eq!(updated["autoDeleteMinutes"], expected);
        assert_eq!(
            summary_of(&mut sender, id).await["autoDeleteMinutes"],
            expected
        );
    }
}

#[tokio::test]
async fn concurrent_commands_restore_once_and_leave_plain_stopped_sandboxes_alone() {
    let daemon = crate::testing::Daemon::with_guest();
    let (service, id) = create_hibernated(&daemon, 1).await;
    service.set_drain(crate::service::Drain::On { strict: true });
    let Err(error) = service.running_agent(&id, None, false).await else {
        panic!("strict drain allowed a restore");
    };
    assert_eq!(error.code(), "draining");
    service.set_drain(crate::service::Drain::Off);
    let command = || service.running_agent(&id, Some(kumoba::Command::new("/bin/true")), false);
    let (first, second) = tokio::try_join!(command(), command()).unwrap();
    let summary = service.summary(first.0.entry()).unwrap();
    assert_eq!(summary.active_operations, 2);
    assert_eq!(summary.state, "started");
    assert!(!summary.hibernated);
    assert!(summary.meta.stopped_at_ms.is_none());
    assert_eq!(
        service.hibernate(&id, Some(0)).await.unwrap_err().code(),
        "not_idle"
    );
    drop((first, second));
    let (mut sender, _connection) = connect(service.clone()).await;
    let (_, _, page) = reply(&mut sender, json_request("GET", "/v1/events", "")).await;
    let lifecycle: Vec<_> = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["type"].as_str())
        .filter(|kind| matches!(*kind, "started" | "resumed"))
        .collect();
    assert_eq!(lifecycle, ["started", "resumed"]);
    service.stop(&id).await.unwrap();
    let Err(error) = command().await else {
        panic!("command booted a stopped sandbox")
    };
    assert_eq!(error.reason(), Some("not_started"));
}

#[tokio::test]
async fn a_settled_screenshot_can_retry_if_the_desktop_epoch_changes_during_restore() {
    let daemon = crate::testing::Daemon::with_guest();
    let (service, id) = create_hibernated(&daemon, 2).await;
    let entry = service.entry(&id).await.unwrap();
    let (mut sender, _connection) = connect(service.clone()).await;
    let lock = entry.sandbox.lock().await;
    let path = format!("/v1/sandboxes/{id}/desktop/screenshot?settle=true");
    let read =
        tokio::spawn(async move { reply(&mut sender, json_request("GET", &path, "")).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while !entry.has_guest_reader() {
            tokio::task::yield_now().await;
        }
        // Queue behind the platform check and ahead of the first guest command.
        let next = entry.sandbox.lock();
        tokio::pin!(next);
        assert!(futures_util::poll!(&mut next).is_pending());
        let start = service.start(&id);
        tokio::pin!(start);
        assert!(futures_util::poll!(&mut start).is_pending());
        drop(lock);
        let guard = next.await;
        while entry.desktop.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
        entry
            .desktop_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        drop(guard);
        start.await.unwrap();
        let (status, _, response) = read.await.unwrap();
        assert_eq!(status, 503, "{response}");
        assert_eq!(response["reason"], "sandbox_restored");
    })
    .await
    .expect("screenshot stalled");
}

#[tokio::test]
async fn a_reset_read_waits_for_this_sandbox_to_restore_and_ignores_past_resumes() {
    let daemon = crate::testing::Daemon::with_guest();
    let (service, id) = create_hibernated(&daemon, 2).await;
    let entry = service.entry(&id).await.unwrap();
    let reset = || async {
        Err::<(), _>(crate::service::ApiError::Sandbox(
            kumoba::Error::OutcomeUnknown("unexpected end of file".into()),
        ))
    };
    let (mut sender, _connection) = connect(service.clone()).await;
    let (read, resumed) = tokio::join!(
        biased;
        entry.guest_read(reset()),
        reply(&mut sender, json_request("POST", &format!("/v1/sandboxes/{id}/resume"), "")),
    );
    assert_eq!(resumed.0, 200);
    let error = read.unwrap_err();
    assert_eq!(
        (error.status(), error.reason()),
        (503, Some("sandbox_restored"))
    );
    let previous = entry.guest_read(reset()).await.unwrap_err();
    assert_eq!(previous.reason(), Some("outcome_unknown"));
    let (_, _, events) = reply(&mut sender, json_request("GET", "/v1/events", "")).await;
    let kinds: Vec<_> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["sandboxId"] == id)
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    assert!(kinds.ends_with(&["started", "resumed"]), "{events}");
}

#[tokio::test]
async fn a_preview_request_restores_a_hibernated_sandbox_and_records_the_reason() {
    let daemon = crate::testing::Daemon::with_guest();
    let (service, id) = create_hibernated(&daemon, 2).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let before = summary_of(&mut sender, &id).await;
    assert_eq!(before["state"], "stopped");
    assert_eq!(before["hibernated"], true);

    let (status, _, link) = reply(
        &mut sender,
        json_request(
            "POST",
            &format!("/v1/sandboxes/{id}/preview"),
            r#"{"port":8080,"ttlSeconds":600}"#,
        ),
    )
    .await;
    assert_eq!(status, 200, "{link}");

    let (mut viewer, _viewing) = connect(service.clone()).await;
    let response = viewer
        .send_request(
            Request::get(link["path"].as_str().unwrap())
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut stream = response.into_body();
    let first = tokio::time::timeout(Duration::from_secs(5), next_data(&mut stream))
        .await
        .unwrap();
    assert_eq!(first.as_deref(), Some(&b": open\n\n"[..]));
    drop(stream);

    let after = summary_of(&mut sender, &id).await;
    assert_eq!(after["state"], "started");
    assert!(after.get("hibernated").is_none(), "{after}");

    let (status, _, events) = reply(&mut sender, json_request("GET", "/v1/events", "")).await;
    assert_eq!(status, 200, "{events}");
    let resumed: Vec<&serde_json::Value> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["sandboxId"] == id && event["type"] == "resumed")
        .collect();
    assert_eq!(resumed.len(), 1, "{events}");
    assert_eq!(resumed[0]["reason"], "preview");
}

#[tokio::test]
async fn a_preview_request_on_a_hibernated_sandbox_answers_503_when_no_slot_is_free() {
    let daemon = crate::testing::Daemon::with_guest();
    let (service, hibernated_id) = create_hibernated(&daemon, 1).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let (status, _, occupant) = reply(
        &mut sender,
        json_request(
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","start":true,"network":{"mode":"blocked"}}"#,
        ),
    )
    .await;
    assert_eq!(status, 200, "{occupant}");

    let (status, _, link) = reply(
        &mut sender,
        json_request(
            "POST",
            &format!("/v1/sandboxes/{hibernated_id}/preview"),
            r#"{"port":8080,"ttlSeconds":600}"#,
        ),
    )
    .await;
    assert_eq!(status, 200, "{link}");

    let (status, _, body) = reply(
        &mut sender,
        Request::get(link["path"].as_str().unwrap())
            .body(Full::new(Bytes::new()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 503, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or("")
            .contains("no free sandbox slot"),
        "{body}"
    );
    let still = summary_of(&mut sender, &hibernated_id).await;
    assert_eq!(still["state"], "stopped");
    assert_eq!(still["hibernated"], true);
}

#[tokio::test]
async fn a_preview_request_on_a_hibernated_sandbox_answers_503_when_restore_fails() {
    let daemon = crate::testing::Daemon::with_failing_worker("restore boom", 1);
    let (service, id) = create_hibernated(&daemon, 2).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let (status, _, link) = reply(
        &mut sender,
        json_request(
            "POST",
            &format!("/v1/sandboxes/{id}/preview"),
            r#"{"port":8080,"ttlSeconds":600}"#,
        ),
    )
    .await;
    assert_eq!(status, 200, "{link}");

    let (status, _, body) = reply(
        &mut sender,
        Request::get(link["path"].as_str().unwrap())
            .body(Full::new(Bytes::new()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 503, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or("")
            .contains("could not be resumed"),
        "{body}"
    );
}

#[tokio::test]
async fn a_preview_request_on_a_plain_stopped_sandbox_stays_409() {
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon.service(daemon.runtime().await).await;
    let (mut sender, _connection) = connect(service.clone()).await;
    let (status, _, created) = reply(
        &mut sender,
        json_request(
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","network":{"mode":"blocked"}}"#,
        ),
    )
    .await;
    assert_eq!(status, 200, "{created}");
    let id = created["id"].as_str().unwrap();

    let (status, _, link) = reply(
        &mut sender,
        json_request(
            "POST",
            &format!("/v1/sandboxes/{id}/preview"),
            r#"{"port":8080,"ttlSeconds":600}"#,
        ),
    )
    .await;
    assert_eq!(status, 200, "{link}");

    let (status, _, body) = reply(
        &mut sender,
        Request::get(link["path"].as_str().unwrap())
            .body(Full::new(Bytes::new()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["reason"], "not_started");
}

#[tokio::test]
async fn a_preview_request_bounds_the_resume_wait_with_503() {
    let daemon = crate::testing::Daemon::with_guest();
    let (service, id) = create_hibernated(&daemon, 2).await;
    let entry = service.entry(&id).await.unwrap();
    let _held = entry.sandbox.lock().await;
    let error = service
        .preview_agent(&id, Duration::from_millis(50))
        .await
        .err()
        .expect("timed out");
    assert_eq!(error.status(), 503);
    assert!(error.to_string().contains("timed out waiting"), "{error}");
}

async fn dashboard_get(service: &Arc<super::Service>, path: &str) -> hyper::Response<Incoming> {
    let (mut client, _connection) =
        connect_listener(service.clone(), super::Listener::Browser).await;
    client
        .send_request(
            Request::get(path)
                .header("host", "127.0.0.1:7789")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn dashboard_state(service: &Arc<super::Service>, path: &str) -> serde_json::Value {
    let response = dashboard_get(service, &format!("{path}state")).await;
    assert_eq!(response.status(), 200);
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

#[tokio::test]
async fn dashboard_links_are_scoped_signed_and_expiring() {
    use crate::preview::Access;
    let daemon = crate::testing::Daemon::new();
    let service = daemon.service(daemon.runtime().await).await;
    let (mut api, _connection) = connect(service.clone()).await;
    let (status, _, body) = reply(
        &mut api,
        json_request("POST", "/v1/dashboard", r#"{"watchOnly":true}"#),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["path"], body["watchPath"]);
    let path = body["path"].as_str().unwrap();
    let page = dashboard_get(&service, path).await;
    assert_eq!(page.status(), 200);
    assert_eq!(page.headers()["cache-control"], "no-store");
    assert_eq!(page.headers()["referrer-policy"], "no-referrer");
    assert!(
        page.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'")
    );
    let key = &service.preview_key;
    let now = crate::service::now_ms();
    let token = path
        .trim_start_matches("/v1/dashboard/")
        .trim_end_matches('/');
    assert!(key.verify(token, now).is_none());
    let (_, exp) = key.verify_dashboard(token, now).unwrap();
    assert_eq!(key.verify_dashboard(token, exp), None);
    let control = key.sign_dashboard(Access::Control, exp);
    let forged = format!(
        "{}.{}",
        control.split_once('.').unwrap().0,
        token.split_once('.').unwrap().1
    );
    for invalid in [
        String::new(),
        forged,
        key.sign_dashboard(Access::Watch, now),
        key.sign(&claim(6090, false, true, Access::Control)),
    ] {
        for rest in ["", "state"] {
            assert_eq!(
                dashboard_get(&service, &format!("/v1/dashboard/{invalid}/{rest}"))
                    .await
                    .status(),
                403
            );
        }
    }
}

#[tokio::test]
async fn dashboard_lists_only_active_watchable_streams_with_scoped_links() {
    use crate::preview::Access;
    let daemon = crate::testing::Daemon::with_guest();
    let service = daemon
        .service(daemon.runtime_with(Duration::from_secs(60), 4).await)
        .await;
    let (mut api, _connection) = connect(service.clone()).await;
    let (_, _, links) = reply(&mut api, json_request("POST", "/v1/dashboard", "{}")).await;
    let watch = links["watchPath"].as_str().unwrap();
    let control = links["path"].as_str().unwrap();
    assert_eq!(
        dashboard_state(&service, watch).await["sandboxes"],
        serde_json::json!([])
    );
    for i in 0..3 {
        let request = json_request(
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","labels":{"name":"<test>"},"start":true,"network":{"mode":"blocked"}}"#,
        );
        let (status, _, body) = reply(&mut api, request).await;
        assert_eq!(status, 200, "{body}");
        if i != 2 {
            let tokens = service
                .preview_key
                .view_tokens(body["id"].as_str().unwrap());
            engine(&daemon.last_boot().join("view.sock"), Some(&tokens));
        }
    }
    for (path, watch_only) in [(watch, true), (control, false)] {
        let state = dashboard_state(&service, path).await;
        assert_eq!(state["watchOnly"], watch_only);
        let tiles = state["sandboxes"].as_array().unwrap();
        assert_eq!(tiles.len(), 2, "{state}");
        assert_ne!(tiles[0]["id"], tiles[1]["id"]);
        let viewer = tiles[0]["watchUrl"].as_str().unwrap();
        for asset in ["viewer.js", "view.js"] {
            let module = dashboard_get(&service, &format!("{viewer}{asset}?token=ignored")).await;
            assert_eq!(module.status(), 200);
            assert_eq!(module.headers()["access-control-allow-origin"], "null");
            assert_eq!(
                module.headers()["content-security-policy"],
                "frame-ancestors 'self'"
            );
        }
        assert_eq!(
            dashboard_get(&service, &format!("{viewer}other"))
                .await
                .status(),
            403
        );
        for tile in tiles {
            assert_eq!(tile["name"], "<test>");
            let claims = claims_of(&service, tile["watchUrl"].as_str().unwrap());
            assert_eq!(claims.access, Access::Watch);
            assert_eq!(claims.sandbox_id, tile["id"]);
            assert_eq!(claims.exp_ms, links["expiresAtMs"]);
            if watch_only {
                assert!(tile.get("url").is_none());
            } else {
                assert_eq!(
                    claims_of(&service, tile["url"].as_str().unwrap()).access,
                    Access::Control
                );
            }
        }
    }
}

#[tokio::test]
async fn a_public_client_cannot_upload_vmm_state_or_request_a_remote_fork() {
    for endpoint in ["send", "receive", "commit", "probe"] {
        let path = format!("/internal/memory/{endpoint}");
        let request = json_request("POST", &path, "{}");
        assert_eq!(api_error(request).await.0, 404);
    }
    let request = json_request("POST", "/v1/sandboxes/example/fork", r#"{"host":"beta"}"#);
    let (status, body) = api_error(request).await;
    assert_eq!(status, 400);
    assert!(body["message"].as_str().unwrap().contains("fleet"));
}

#[tokio::test]
async fn a_stale_memory_move_cannot_delete_a_hibernated_source() {
    let daemon = crate::testing::Daemon::new();
    let (service, id) = create_hibernated(&daemon, 1).await;
    let result = service
        .commit_move(crate::service::transfer::Commit {
            id: id.clone(),
            revision: "stale".to_string(),
        })
        .await;
    assert_eq!(result.unwrap_err().status(), 409);
    assert!(
        service
            .summary(&service.entry(&id).await.unwrap())
            .unwrap()
            .hibernated
    );
}

#[tokio::test]
async fn move_commit_serializes_label_and_timer_updates_in_both_orders() {
    for change in [
        r#"{"labels":{"team":"new"}}"#,
        r#"{"autoStopMinutes":12,"autoDeleteMinutes":40}"#,
    ] {
        let daemon = crate::testing::Daemon::new();
        let (service, id) = create_hibernated(&daemon, 1).await;
        let entry = service.entry(&id).await.unwrap();
        let commit = || crate::service::transfer::Commit {
            id: id.clone(),
            revision: crate::service::transfer::revision(&entry.meta()),
        };
        let stale = commit();
        service
            .update(&id, serde_json::from_str(change).unwrap())
            .await
            .unwrap();
        assert_eq!(service.commit_move(stale).await.unwrap_err().status(), 409);
        let held = entry.sandbox.lock().await;
        let deletion = service.commit_move(commit());
        let patch = service.update(&id, serde_json::from_str(change).unwrap());
        tokio::pin!(deletion, patch);
        assert!(futures_util::poll!(&mut deletion).is_pending());
        assert!(futures_util::poll!(&mut patch).is_pending());
        drop(held);
        deletion.await.unwrap();
        assert_eq!(patch.await.unwrap_err().status(), 404);
        assert!(service.entry(&id).await.is_err());
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn checkpoints_api_boot_reset_metrics_events_and_export_import() {
    let daemon = crate::testing::Daemon::with_checkpoint_guest();
    let runtime = daemon
        .runtime_tuned(Duration::from_secs(30), |config| {
            config.max_running = 2;
            config.stop_timeout = Duration::from_millis(50);
            config.disk_mode = Some(kumoba::DiskMode::Layer);
        })
        .await;
    let service = daemon.service(runtime).await;
    let (mut sender, _connection) = connect(service.clone()).await;

    // 1. Create request rejects both image+checkpoint and neither.
    let (status, _, _) = reply(
        &mut sender,
        json_request(
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","checkpoint":"c1"}"#,
        ),
    )
    .await;
    assert_eq!(status, 400);
    let (status, _, _) = reply(&mut sender, json_request("POST", "/v1/sandboxes", "{}")).await;
    assert_eq!(status, 400);

    // 2. Start a source sandbox and capture a named checkpoint.
    let (status, _, source) = reply(
        &mut sender,
        json_request(
            "POST",
            "/v1/sandboxes",
            r#"{"image":"default","cpu":1,"memoryMib":512,"start":true}"#,
        ),
    )
    .await;
    assert_eq!(status, 200, "{source}");
    let source_id = source["id"].as_str().unwrap().to_string();

    let ckpt_body = serde_json::json!({
        "sandboxId": source_id,
        "name": "env-v1",
        "labels": {"suite": "rl"}
    })
    .to_string();
    let (status, _, ckpt) = reply(
        &mut sender,
        Request::builder()
            .method("POST")
            .uri("/v1/checkpoints")
            .header("authorization", "Bearer token")
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(ckpt_body)))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{ckpt}");
    let ckpt_id = ckpt["id"].as_str().unwrap().to_string();
    assert_eq!(ckpt["name"], "env-v1");
    assert_eq!(ckpt["image"], "default");
    assert_eq!(ckpt["hasMemory"], true);
    assert_eq!(ckpt["activeRefs"], 0);
    assert_eq!(ckpt["activeMmaps"], 0);

    // 3. List, get by id/name, and verify GET /v1/info advertises the checkpoint.
    let (status, _, listed) = reply(&mut sender, json_request("GET", "/v1/checkpoints", "")).await;
    assert_eq!(status, 200);
    assert_eq!(listed["checkpoints"].as_array().unwrap().len(), 1);
    let (status, _, by_name) = reply(
        &mut sender,
        json_request("GET", "/v1/checkpoints/env-v1", ""),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(by_name["id"], ckpt_id);
    let (status, _, info) = reply(&mut sender, json_request("GET", "/v1/info", "")).await;
    assert_eq!(status, 200);
    assert_eq!(info["checkpoints"][0]["id"], ckpt_id);
    assert_eq!(info["checkpoints"][0]["name"], "env-v1");

    // 4. Boot a new sandbox from the checkpoint with labels and network policy.
    let (status, _, clone) = reply(
        &mut sender,
        json_request(
            "POST",
            "/v1/sandboxes",
            r#"{"checkpoint":"env-v1","labels":{"worker":"a"},"network":{"mode":"allowlist","hosts":["example.com"]},"start":true}"#,
        ),
    )
    .await;
    assert_eq!(status, 200, "{clone}");
    let clone_id = clone["id"].as_str().unwrap().to_string();
    assert_eq!(clone["state"], "started");
    assert_eq!(clone["checkpointId"], ckpt_id);
    assert_eq!(clone["labels"]["worker"], "a");
    assert_eq!(clone["network"]["mode"], "allowlist");

    // 5. Refuse DELETE /v1/checkpoints/{id} while a live VM mmaps/links it.
    let (status, _, conflict) = reply(
        &mut sender,
        json_request("DELETE", "/v1/checkpoints/env-v1", ""),
    )
    .await;
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(conflict["reason"], "checkpoint_in_use");

    // 6. Reset in place: increments desktop_epoch, clears stale desktop observation,
    // preserves id/labels/network, emits reset event, and records kumobad_reset_seconds!
    let entry = service.entry(&clone_id).await.unwrap();
    let epoch_before = entry
        .desktop_epoch
        .load(std::sync::atomic::Ordering::SeqCst);
    let (status, _, reset_reply) = reply(
        &mut sender,
        json_request("POST", &format!("/v1/sandboxes/{clone_id}/reset"), "{}"),
    )
    .await;
    assert_eq!(status, 200, "{reset_reply}");
    assert_eq!(reset_reply["id"], clone_id);
    assert_eq!(reset_reply["state"], "started");
    assert_eq!(reset_reply["labels"]["worker"], "a");
    assert_eq!(reset_reply["network"]["mode"], "allowlist");
    assert_eq!(reset_reply["checkpointId"], ckpt_id);
    assert!(
        entry
            .desktop_epoch
            .load(std::sync::atomic::Ordering::SeqCst)
            > epoch_before
    );
    assert!(entry.desktop.lock().await.is_none());

    let (status, _, events) = reply(&mut sender, json_request("GET", "/v1/events", "")).await;
    assert_eq!(status, 200);
    assert!(
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|ev| ev["type"] == "reset" && ev["sandboxId"] == clone_id),
        "expected reset event in {events}"
    );

    sender.ready().await.unwrap();
    let metrics_resp = sender
        .send_request(json_request("GET", "/metrics", ""))
        .await
        .unwrap();
    assert_eq!(metrics_resp.status().as_u16(), 200);
    let metrics_bytes = metrics_resp.into_body().collect().await.unwrap().to_bytes();
    let metrics_text = String::from_utf8(metrics_bytes.to_vec()).unwrap();
    crate::metrics::tests::check_format(&metrics_text);
    assert!(
        metrics_text.contains("kumobad_reset_seconds_count 1\n"),
        "expected kumobad_reset_seconds_count 1 in {metrics_text}"
    );

    // 7. Export checkpoint; verify POST /v1/checkpoints/import refuses API-token-only requests
    //    (both on plain TCP Listener::Api and on SecureApi without a distinct transfer token).
    sender.ready().await.unwrap();
    let export_resp = sender
        .send_request(json_request(
            "GET",
            &format!("/v1/checkpoints/{ckpt_id}/export"),
            "",
        ))
        .await
        .unwrap();
    assert_eq!(export_resp.status().as_u16(), 200);
    assert_eq!(
        export_resp.headers()["content-type"],
        crate::http::CHECKPOINT_ARCHIVE_TYPE
    );
    let exported_bytes = export_resp.into_body().collect().await.unwrap().to_bytes();

    let daemon2 = crate::testing::Daemon::with_checkpoint_guest();
    let runtime2 = daemon2.runtime().await;
    let service2 = daemon2.service(runtime2).await;
    let (mut sender2_api, _conn2_api) = connect(service2.clone()).await;
    let import_req_api = Request::builder()
        .method("POST")
        .uri("/v1/checkpoints/import")
        .header("authorization", "Bearer token")
        .header("content-type", crate::http::CHECKPOINT_ARCHIVE_TYPE)
        .body(Full::new(exported_bytes.clone()))
        .unwrap();
    let (status, _, refused_api) = reply(&mut sender2_api, import_req_api).await;
    assert_eq!(status, 403, "{refused_api}");

    let (mut sender2_secure, _conn2_secure) =
        connect_listener(service2.clone(), super::Listener::SecureApi).await;
    let import_req_no_transfer = Request::builder()
        .method("POST")
        .uri("/v1/checkpoints/import")
        .header("authorization", "Bearer token")
        .header("content-type", crate::http::CHECKPOINT_ARCHIVE_TYPE)
        .body(Full::new(exported_bytes.clone()))
        .unwrap();
    let (status, _, refused_secure) = reply(&mut sender2_secure, import_req_no_transfer).await;
    assert_eq!(status, 403, "{refused_secure}");

    // With a valid private mode-0600 transfer token on SecureApi, authorization succeeds
    // and streams into Runtime::import_checkpoint (200 on x86_64 Linux; 400 on macOS where
    // x86_64 Linux host profiles are unavailable).
    {
        use std::os::unix::fs::PermissionsExt;
        let _env_guard = crate::http::transfer::TEST_ENV_LOCK.lock().await;
        let token_dir = tempfile::tempdir().unwrap();
        let token_path = token_dir.path().join("transfer-token");
        let transfer_secret = "private-checkpoint-transfer-token-0123456789abcdef";
        std::fs::write(&token_path, transfer_secret).unwrap();
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        // SAFETY: isolated to this test block and restored before leaving scope.
        unsafe {
            std::env::set_var("KUMOBAD_TRANSFER_TOKEN_FILE", &token_path);
        }
        // `refuse_upload` closes the previous HTTP/1.1 connection; open a fresh SecureApi sender.
        let (mut sender2_authed, _conn2_authed) =
            connect_listener(service2.clone(), super::Listener::SecureApi).await;
        let import_req_authed = Request::builder()
            .method("POST")
            .uri("/v1/checkpoints/import")
            .header("authorization", "Bearer token")
            .header(crate::http::transfer::TOKEN, transfer_secret)
            .header("content-type", crate::http::CHECKPOINT_ARCHIVE_TYPE)
            .body(Full::new(exported_bytes))
            .unwrap();
        let (status, _, authed_reply) = reply(&mut sender2_authed, import_req_authed).await;
        // SAFETY: restoring test env var.
        unsafe {
            std::env::remove_var("KUMOBAD_TRANSFER_TOKEN_FILE");
        }
        assert_ne!(
            status, 403,
            "valid SecureApi transfer token must pass authorization: {authed_reply}"
        );
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            assert_eq!(status, 200, "{authed_reply}");
            assert_eq!(authed_reply["id"], ckpt_id);
        }
    }

    // 8. Delete clone sandbox, then DELETE /v1/checkpoints/env-v1 succeeds!
    let (status, _, _) = reply(
        &mut sender,
        json_request("DELETE", &format!("/v1/sandboxes/{clone_id}"), ""),
    )
    .await;
    assert_eq!(status, 200);
    let (status, _, deleted) = reply(
        &mut sender,
        json_request("DELETE", "/v1/checkpoints/env-v1", ""),
    )
    .await;
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted["deleted"], true);
}
