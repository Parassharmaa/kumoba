use super::{Body, desktop, full};
use crate::service::{ApiError, ApiResult, Service};
use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use hyper::{
    Request, Response,
    body::{Frame, Incoming},
};
use std::{pin::Pin, sync::Arc, task::Poll, time::Duration};

const PREVIEW_HEAD_TIMEOUT: Duration = Duration::from_secs(30);
const PREVIEW_RESUME_TIMEOUT: Duration = Duration::from_secs(30);
const PREVIEW_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const PREVIEW_READ_CHUNK: usize = 64 * 1024;
pub(super) const PREVIEW_REQUEST_LIMIT: usize = 10 * 1024 * 1024;
const FORWARDED_REQUEST_HEADERS: &[&str] = &[
    "accept",
    "accept-encoding",
    "accept-language",
    "connection",
    "content-type",
    "sec-websocket-extensions",
    "sec-websocket-key",
    "sec-websocket-protocol",
    "sec-websocket-version",
    "upgrade",
    "user-agent",
];
const UPGRADE_RESPONSE_HEADERS: &[&str] = &[
    "connection",
    "sec-websocket-accept",
    "sec-websocket-extensions",
    "sec-websocket-protocol",
    "upgrade",
];
const PLAIN_RESPONSE_HEADERS: &[&str] = &[];

const GUEST_ORIGIN: &str = "http://guest.invalid";

pub(super) fn declared_length(head: &str) -> Option<usize> {
    head.split("\r\n").skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse().ok())
            .flatten()
    })
}

pub(super) fn preview_location(token: &str, requested: &str, location: &str) -> Option<String> {
    if location.chars().any(char::is_control) {
        return None;
    }
    let base = url::Url::parse(&format!("{GUEST_ORIGIN}{requested}")).ok()?;
    let resolved = base.join(location).ok()?;
    if resolved.scheme() != "http"
        || resolved.host_str() != Some("guest.invalid")
        || resolved.port().is_some()
        || !resolved.username().is_empty()
        || resolved.password().is_some()
    {
        return None;
    }
    let mut target = format!(
        "/v1/preview/{token}/{}",
        resolved.path().trim_start_matches('/')
    );
    if let Some(query) = resolved.query() {
        target.push('?');
        target.push_str(query);
    }
    if let Some(fragment) = resolved.fragment() {
        target.push('#');
        target.push_str(fragment);
    }
    Some(target)
}
const BROWSER_RESPONSE_HEADERS: &[&str] = &[
    "content-type",
    "content-encoding",
    "content-language",
    "location",
];

pub(super) async fn read_head(
    stream: &mut tokio::net::UnixStream,
) -> ApiResult<(Vec<u8>, Vec<u8>)> {
    use tokio::io::AsyncReadExt;
    let read = async {
        let mut buffer = Vec::with_capacity(4096);
        let mut chunk = [0u8; 4096];
        loop {
            let count = stream.read(&mut chunk).await?;
            if count == 0 {
                return Err(ApiError::Status(
                    502,
                    "guest preview closed the connection".into(),
                ));
            }
            let search_start = buffer.len().saturating_sub(3);
            buffer.extend_from_slice(&chunk[..count]);
            if let Some(offset) = buffer[search_start..]
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
            {
                let end = search_start + offset;
                let rest = buffer.split_off(end + 4);
                return Ok((buffer, rest));
            }
            if buffer.len() > 64 * 1024 {
                return Err(ApiError::Status(
                    502,
                    "guest preview header too large".into(),
                ));
            }
        }
    };
    tokio::time::timeout(PREVIEW_HEAD_TIMEOUT, read)
        .await
        .map_err(|_| ApiError::Status(504, "guest preview did not respond".into()))?
}

struct GuestBody<G> {
    tunnel: tokio::net::UnixStream,
    pending: Bytes,
    remaining: Option<u64>,
    scratch: Box<[u8]>,
    idle: Pin<Box<tokio::time::Sleep>>,
    _keep: G,
}

impl<G> GuestBody<G> {
    fn new(
        tunnel: tokio::net::UnixStream,
        mut pending: Bytes,
        length: Option<u64>,
        keep: G,
    ) -> Self {
        if let Some(length) = length {
            pending.truncate(usize::try_from(length).unwrap_or(usize::MAX));
        }
        Self {
            tunnel,
            pending,
            remaining: length,
            scratch: vec![0; PREVIEW_READ_CHUNK].into_boxed_slice(),
            idle: Box::pin(tokio::time::sleep(PREVIEW_IDLE_TIMEOUT)),
            _keep: keep,
        }
    }

    fn sent(&mut self, data: Bytes) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        if let Some(remaining) = self.remaining.as_mut() {
            *remaining = remaining.saturating_sub(data.len() as u64);
        }
        Poll::Ready(Some(Ok(Frame::data(data))))
    }
}

impl<G: Unpin> hyper::body::Body for GuestBody<G> {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        use std::{future::Future, io::ErrorKind};
        use tokio::io::AsyncRead;
        let this = self.get_mut();
        if !this.pending.is_empty() {
            let data = std::mem::take(&mut this.pending);
            return this.sent(data);
        }
        let wanted = match this.remaining {
            Some(0) => return Poll::Ready(None),
            Some(remaining) => usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(PREVIEW_READ_CHUNK),
            None => PREVIEW_READ_CHUNK,
        };
        let mut read = tokio::io::ReadBuf::new(&mut this.scratch[..wanted]);
        let polled = Pin::new(&mut this.tunnel)
            .poll_read(cx, &mut read)
            .map_ok(|()| Bytes::copy_from_slice(read.filled()));
        match polled {
            Poll::Ready(Ok(data)) if data.is_empty() && this.remaining.is_some() => {
                Poll::Ready(Some(Err(std::io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "guest preview closed before the declared length",
                ))))
            }
            Poll::Ready(Ok(data)) if data.is_empty() => Poll::Ready(None),
            Poll::Ready(Ok(data)) => {
                this.idle
                    .as_mut()
                    .reset(tokio::time::Instant::now() + PREVIEW_IDLE_TIMEOUT);
                this.sent(data)
            }
            Poll::Ready(Err(error)) => Poll::Ready(Some(Err(error))),
            Poll::Pending => match this.idle.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Some(Err(std::io::Error::new(
                    ErrorKind::TimedOut,
                    "guest preview went quiet",
                )))),
                Poll::Pending => Poll::Pending,
            },
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == Some(0)
    }
}

pub(super) async fn forward_request<B, C, F>(
    request: &mut Request<B>,
    connect: C,
    target: &str,
    port: u16,
) -> ApiResult<tokio::net::UnixStream>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    C: FnOnce() -> F,
    F: Future<Output = ApiResult<tokio::net::UnixStream>>,
{
    use tokio::io::AsyncWriteExt;
    let upgrading = request.headers().contains_key("upgrade");
    let body = if upgrading {
        Bytes::new()
    } else {
        tokio::time::timeout(
            Duration::from_secs(30),
            Limited::new(request.body_mut(), PREVIEW_REQUEST_LIMIT).collect(),
        )
        .await
        .map_err(|_| ApiError::Status(408, "request body timed out".into()))?
        .map_err(|error| {
            if error.is::<http_body_util::LengthLimitError>() {
                ApiError::Status(413, "preview request body too large".into())
            } else {
                ApiError::bad_request(error.to_string())
            }
        })?
        .to_bytes()
    };
    let framed = ["content-length", "transfer-encoding"]
        .iter()
        .any(|name| request.headers().contains_key(*name));
    let version = if upgrading { "HTTP/1.1" } else { "HTTP/1.0" };
    let mut head = format!("{} {target} {version}\r\n", request.method());
    for (name, value) in request.headers() {
        if !FORWARDED_REQUEST_HEADERS.contains(&name.as_str())
            || (!upgrading && name.as_str() == "connection")
        {
            continue;
        }
        if let Ok(value) = value.to_str() {
            let _ = std::fmt::Write::write_fmt(&mut head, format_args!("{name}: {value}\r\n"));
        }
    }
    if framed || !body.is_empty() {
        let _ = std::fmt::Write::write_fmt(
            &mut head,
            format_args!("content-length: {}\r\n", body.len()),
        );
    }
    let _ = std::fmt::Write::write_fmt(&mut head, format_args!("host: 127.0.0.1:{port}\r\n\r\n"));
    let mut tunnel = connect().await?;
    tunnel.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        let _ = tokio::time::timeout(Duration::from_secs(30), tunnel.write_all(&body)).await;
    }
    Ok(tunnel)
}

pub(crate) fn preview_head(
    status: u16,
    browse: bool,
) -> (hyper::http::response::Builder, &'static [&'static str]) {
    let allowed: &[&str] = match (status, browse) {
        (101, _) => UPGRADE_RESPONSE_HEADERS,
        (_, true) => BROWSER_RESPONSE_HEADERS,
        (_, false) => PLAIN_RESPONSE_HEADERS,
    };
    let mut builder = Response::builder()
        .status(status)
        .header("cache-control", "no-store")
        .header("x-content-type-options", "nosniff");
    if status != 101 && !browse {
        builder = builder
            .header("content-type", "application/octet-stream")
            .header("content-security-policy", "sandbox")
            .header("content-disposition", "attachment");
    }
    (builder, allowed)
}

pub(super) async fn relay_response<B, G>(
    mut tunnel: tokio::net::UnixStream,
    request: &mut Request<B>,
    token: &str,
    target: &str,
    browse: bool,
    access: crate::preview::Access,
    keep: G,
) -> ApiResult<Response<Body>>
where
    G: Send + Sync + Unpin + 'static,
{
    use tokio::io::AsyncWriteExt;
    let (response_head, leftover) = read_head(&mut tunnel).await?;
    let text = String::from_utf8_lossy(&response_head);
    let mut lines = text.split("\r\n");
    let status: u16 = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| ApiError::Status(502, "guest preview sent an invalid status".into()))?;
    if access == crate::preview::Access::Watch && !desktop::grants_watch(&text) {
        return Err(ApiError::Status(
            409,
            "the live view was started without watch links; ask for the desktop link again".into(),
        ));
    }
    let (mut builder, allowed) = preview_head(status, browse);
    for line in lines.filter(|line| !line.is_empty()) {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            if name == "location" && allowed.contains(&"location") {
                if let Some(target) = preview_location(token, target, value.trim()) {
                    builder = builder.header(name, target);
                }
            } else if allowed.contains(&name.as_str()) {
                builder = builder.header(name, value.trim());
            }
        }
    }
    if status != 101 {
        let bodyless =
            request.method() == hyper::Method::HEAD || matches!(status, 100..=199 | 204 | 304);
        if bodyless {
            return builder
                .body(full(Bytes::new()))
                .map_err(|error| ApiError::Status(502, error.to_string()));
        }
        let length = declared_length(&text).map(|length| length as u64);
        if let Some(length) = length {
            builder = builder.header("content-length", length);
        }
        return builder
            .body(GuestBody::new(tunnel, Bytes::from(leftover), length, keep).boxed())
            .map_err(|error| ApiError::Status(502, error.to_string()));
    }
    let upgrade = hyper::upgrade::on(request);
    tokio::spawn(async move {
        let _keep = keep;
        let Ok(upgraded) = upgrade.await else {
            return;
        };
        let mut client = hyper_util::rt::TokioIo::new(upgraded);
        if !leftover.is_empty() && client.write_all(&leftover).await.is_err() {
            return;
        }
        let _ = tokio::io::copy_bidirectional(&mut client, &mut tunnel).await;
    });
    builder
        .body(full(Bytes::new()))
        .map_err(|error| ApiError::Status(502, error.to_string()))
}

pub(super) async fn preview(
    mut request: Request<Incoming>,
    service: Arc<Service>,
    browse: bool,
) -> ApiResult<Response<Body>> {
    let path = request
        .uri()
        .path()
        .trim_start_matches("/v1/preview/")
        .to_string();
    let (token, rest) = path.split_once('/').unwrap_or((path.as_str(), ""));
    let claims = service
        .preview_key
        .verify(token, crate::service::now_ms())
        .ok_or_else(|| ApiError::Status(403, "preview token is invalid or expired".into()))?;
    if claims.access == crate::preview::Access::Watch
        && !desktop::watch_may_ask(&claims, request.method(), rest)
    {
        return Err(ApiError::Status(
            403,
            "a watch link opens only a live view".into(),
        ));
    }
    let (operation, agent) = service
        .preview_agent(&claims.sandbox_id, PREVIEW_RESUME_TIMEOUT)
        .await?;
    let guest_stream = claims.port == desktop::DESKTOP_STREAM_PORT
        && !claims.host_view
        && service.live_socket(&claims.sandbox_id).await?.is_none();
    let connect = || async {
        if claims.host_view {
            let Some(live) = service.live_socket(&claims.sandbox_id).await? else {
                return Err(ApiError::not_started(&claims.sandbox_id));
            };
            if let Ok(stream) = tokio::net::UnixStream::connect(&live).await {
                return Ok(stream);
            }
            // Hibernate retires the old screen socket and its view process.
            // A valid link can start the viewer against the restored screen.
            let Some((_view, live)) = service.live_view(&claims.sandbox_id).await? else {
                return Err(ApiError::not_started(&claims.sandbox_id));
            };
            Ok(tokio::net::UnixStream::connect(live).await?)
        } else {
            Ok(agent.connect(claims.port).await?)
        }
    };
    let target = match request.uri().query() {
        Some(query) => format!("/{rest}?{query}"),
        None => format!("/{rest}"),
    };
    let forwarded = desktop::forwarded_target(
        &service.preview_key,
        &claims,
        guest_stream,
        rest,
        request.uri().query(),
    );
    let tunnel = forward_request(&mut request, connect, &forwarded, claims.port).await?;
    let mut response = relay_response(
        tunnel,
        &mut request,
        token,
        &target,
        browse,
        claims.access,
        operation,
    )
    .await?;
    if browse && (claims.view || claims.host_view) && response.status() != 101 {
        let headers = response.headers_mut();
        headers.insert(
            "content-security-policy",
            hyper::header::HeaderValue::from_static("frame-ancestors 'self'"),
        );
        headers.insert(
            "referrer-policy",
            hyper::header::HeaderValue::from_static("no-referrer"),
        );
        // Dashboard frames have opaque origins. Only their two ES modules need CORS.
        if matches!(rest, "viewer.js" | "view.js") {
            headers.insert(
                "access-control-allow-origin",
                hyper::header::HeaderValue::from_static("null"),
            );
        }
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn read_head_handles_split_terminator_at_every_offset_and_preserves_body() {
        let prefix = b"HTTP/1.1 200 OK\r\ncontent-type: text/plain";
        let body = b"hello world\r\n\r\ntrailing";
        let mut full = Vec::new();
        full.extend_from_slice(prefix);
        full.extend_from_slice(b"\r\n\r\n");
        full.extend_from_slice(body);
        let head_len = prefix.len() + 4;

        // Test splitting right before and inside the \r\n\r\n terminator.
        for split in (prefix.len().saturating_sub(2))..=(head_len + 2) {
            let (mut writer, mut reader) = tokio::net::UnixStream::pair().unwrap();
            let first = full[..split].to_vec();
            let second = full[split..].to_vec();
            let send = tokio::spawn(async move {
                writer.write_all(&first).await.unwrap();
                tokio::task::yield_now().await;
                writer.write_all(&second).await.unwrap();
            });
            let (head, mut rest) = read_head(&mut reader).await.unwrap();
            send.await.unwrap();
            reader.read_to_end(&mut rest).await.unwrap();
            assert_eq!(head, &full[..head_len], "split={split}");
            assert_eq!(rest, body, "split={split}");
        }
    }

    #[tokio::test]
    async fn read_head_handles_trickled_large_headers_up_to_cap() {
        let mut payload = b"HTTP/1.1 200 OK\r\n".to_vec();
        let line = b"x-padding: 0123456789abcdef0123456789abcdef\r\n";
        while payload.len() + line.len() + 2 <= 64 * 1024 {
            payload.extend_from_slice(line);
        }
        payload.extend_from_slice(b"\r\n");
        let head_len = payload.len();
        payload.extend_from_slice(b"body-bytes");

        let (mut writer, mut reader) = tokio::net::UnixStream::pair().unwrap();
        let to_send = payload.clone();
        let send = tokio::spawn(async move {
            for chunk in to_send.chunks(16) {
                writer.write_all(chunk).await.unwrap();
            }
        });
        let (head, rest) = read_head(&mut reader).await.unwrap();
        send.await.unwrap();
        assert_eq!(head, &payload[..head_len]);
        assert_eq!(rest, b"body-bytes");
    }

    #[tokio::test]
    async fn read_head_rejects_oversized_header_and_mid_header_eof() {
        // Mid-header EOF
        let (mut writer, mut reader) = tokio::net::UnixStream::pair().unwrap();
        writer.write_all(b"HTTP/1.1 200 OK\r\n\r").await.unwrap();
        drop(writer);
        let err = read_head(&mut reader).await.unwrap_err();
        assert!(matches!(err, ApiError::Status(502, _)));

        // Oversized header (> 64 KiB without terminator)
        let (mut writer, mut reader) = tokio::net::UnixStream::pair().unwrap();
        let oversized = vec![b'a'; 64 * 1024 + 128];
        let send = tokio::spawn(async move {
            let _ = writer.write_all(&oversized).await;
        });
        let err = read_head(&mut reader).await.unwrap_err();
        send.await.unwrap();
        assert!(matches!(err, ApiError::Status(502, _)));
    }
}
