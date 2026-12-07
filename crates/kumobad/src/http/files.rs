use super::{Body, closing, error_response, json_response, stream_response};
use crate::service::{ApiError, ApiResult, Service};
use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, StreamBody};
use hyper::{
    Response,
    body::{Frame, Incoming},
};
use kumoba_protocol::MAX_DATA;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_stream::{StreamExt, wrappers::ReceiverStream};

pub(super) async fn download(
    service: Arc<Service>,
    id: &str,
    path: &str,
    user: Option<String>,
) -> ApiResult<Response<Body>> {
    let (operation, agent, _) = service.running_agent(id, None, false).await?;
    let mut first = agent.read_at(path, 0, MAX_DATA, user.as_deref()).await?;
    let path = path.to_string();
    let (sender, receiver) = mpsc::channel::<Bytes>(4);
    let size = first.size;
    first.data.truncate(remaining(size, 0));
    tokio::spawn(async move {
        let _operation = operation;
        let mut offset = first.data.len() as u64;
        if sender.send(Bytes::from(first.data)).await.is_err() {
            return;
        }
        while offset < size {
            match agent
                .read_at(&path, offset, MAX_DATA, user.as_deref())
                .await
            {
                Ok(mut chunk) if !chunk.data.is_empty() => {
                    chunk.data.truncate(remaining(size, offset));
                    offset += chunk.data.len() as u64;
                    if sender.send(Bytes::from(chunk.data)).await.is_err() {
                        return;
                    }
                }
                _ => return,
            }
        }
    });
    Ok(sized_stream_response(size, receiver))
}

pub const ARCHIVE_TYPE: &str = "application/vnd.kumoba.sandbox";

pub(super) async fn export(service: Arc<Service>, id: &str) -> ApiResult<Response<Body>> {
    let (mut export, operation, stopped_at_ms) = service.export(id).await?;
    let length = export.len();
    let (sender, receiver) = mpsc::channel::<std::io::Result<Bytes>>(4);
    tokio::spawn(async move {
        let _operation = operation;
        while let Some(chunk) = export.next().await {
            if !matches!(
                tokio::time::timeout(UPLOAD_IDLE, sender.send(chunk)).await,
                Ok(Ok(()))
            ) {
                return;
            }
        }
    });
    let stream = ReceiverStream::new(receiver).map(|item| item.map(Frame::data));
    Ok(Response::builder()
        .status(200)
        .header("content-type", ARCHIVE_TYPE)
        .header("content-length", length)
        .header("x-file-size", length)
        .header(STOP_MARKER, stopped_at_ms)
        .header(
            "content-disposition",
            format!("attachment; filename=\"{id}.kumoba\""),
        )
        .header("cache-control", "no-store")
        .body(BodyExt::boxed(StreamBody::new(stream)))
        .expect("static response headers"))
}

pub(crate) async fn refuse_upload(mut body: Incoming, error: ApiError) -> Response<Body> {
    let mut discarded = 0u64;
    while discarded < REFUSED_BODY_DRAIN {
        match tokio::time::timeout(UPLOAD_IDLE, body.frame()).await {
            Ok(Some(Ok(frame))) => {
                if let Ok(data) = frame.into_data() {
                    discarded += data.len() as u64;
                }
            }
            _ => break,
        }
    }
    closing(error_response(error))
}

pub const STOP_MARKER: &str = "kumoba-stopped-at-ms";
const REFUSED_BODY_DRAIN: u64 = 64 * 1024 * 1024;

pub(super) fn body_reader(
    mut body: Incoming,
) -> (
    impl tokio::io::AsyncRead + Unpin,
    tokio::task::JoinHandle<()>,
) {
    let (sender, receiver) = mpsc::channel::<std::io::Result<Bytes>>(4);
    let task = tokio::spawn(async move {
        let mut forwarding = true;
        let mut discarded = 0u64;
        loop {
            let item = match tokio::time::timeout(UPLOAD_IDLE, body.frame()).await {
                Err(_) => Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "request body timed out",
                )),
                Ok(None) => return,
                Ok(Some(Err(error))) => Err(std::io::Error::other(error)),
                Ok(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => Ok(data),
                    Err(_) => continue,
                },
            };
            if !forwarding {
                match item {
                    Ok(data) if discarded < REFUSED_BODY_DRAIN => {
                        discarded += data.len() as u64;
                        continue;
                    }
                    _ => return,
                }
            }
            let failed = item.is_err();
            if failed {
                let _ = sender.send(item).await;
                return;
            }
            if sender.send(item).await.is_err() {
                forwarding = false;
            }
        }
    });
    (
        tokio_util::io::StreamReader::new(ReceiverStream::new(receiver)),
        task,
    )
}

pub(super) fn remaining(size: u64, offset: u64) -> usize {
    usize::try_from(size.saturating_sub(offset)).unwrap_or(usize::MAX)
}

pub(super) fn sized_stream_response(size: u64, receiver: mpsc::Receiver<Bytes>) -> Response<Body> {
    let mut response = stream_response("application/octet-stream", receiver);
    let headers = response.headers_mut();
    headers.insert(hyper::header::CONTENT_LENGTH, size.into());
    headers.insert("x-file-size", size.into());
    response
}

pub(super) const UPLOAD_IDLE: Duration = Duration::from_secs(60);
const UPLOAD_KEEPALIVE: Duration = Duration::from_secs(30);

pub(super) async fn upload(
    service: Arc<Service>,
    id: &str,
    path: &str,
    user: Option<&str>,
    mut body: Incoming,
) -> ApiResult<Response<Body>> {
    let (operation, agent, _) = service.running_agent(id, None, false).await?;
    let _slot = operation.entry().upload_slot().await;
    let mut upload = None;
    let mut buffer = BytesMut::with_capacity(MAX_DATA);
    let mut written = 0u64;
    let mut sent = tokio::time::Instant::now();
    while let Some(frame) = tokio::time::timeout(UPLOAD_IDLE, body.frame())
        .await
        .map_err(|_| ApiError::Status(408, "request body timed out".into()))?
    {
        let frame = frame.map_err(|error| ApiError::bad_request(error.to_string()))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        buffer.extend_from_slice(&data);
        while buffer.len() >= MAX_DATA
            || (upload.is_some() && !buffer.is_empty() && sent.elapsed() >= UPLOAD_KEEPALIVE)
        {
            let chunk = buffer.split_to(buffer.len().min(MAX_DATA));
            if upload.is_none() {
                upload = Some(agent.upload(path, user).await?);
            }
            if let Some(upload) = upload.as_mut() {
                upload.write(&chunk).await?;
            }
            written += chunk.len() as u64;
            sent = tokio::time::Instant::now();
        }
    }
    let mut upload = match upload {
        Some(upload) => upload,
        None => agent.upload(path, user).await?,
    };
    if !buffer.is_empty() {
        upload.write(&buffer).await?;
        written += buffer.len() as u64;
    }
    upload.commit().await?;
    Ok(json_response(200, json!({"written": written})))
}
