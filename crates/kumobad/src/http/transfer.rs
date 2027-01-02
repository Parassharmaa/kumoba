//! Private to the fleet. A host API token, a public archive, or credentials
//! for another fleet member must never suffice to submit VMM state.
use super::{ApiError, ApiResult, Body, Service, detached, files, json_response, read_json};
use bytes::Bytes;
use http_body_util::{BodyExt, StreamBody};
use hyper::{
    Request, Response,
    body::{Frame, Incoming},
};
use serde_json::json;
use std::{path::PathBuf, sync::Arc};
use tokio_stream::{StreamExt, wrappers::ReceiverStream};

pub const TOKEN: &str = "kumoba-transfer-token";
pub const REVISION: &str = "kumoba-source-revision";
pub const TYPE: &str = "application/vnd.kumoba.memory";
pub const PREFIX: &str = "/internal/memory/";

#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn credentials(path: PathBuf) -> ApiResult<crate::tokens::Tokens> {
    let tokens = crate::tokens::Tokens::open(path, false, None)
        .map_err(|_| ApiError::Status(403, "missing or invalid transfer token file".into()))?;
    if !tokens.readable_by_others().is_empty() {
        return Err(ApiError::Status(
            403,
            "transfer token must be private (mode 0600)".into(),
        ));
    }
    Ok(tokens)
}

pub fn authorize_transfer(
    request: &Request<Incoming>,
    api: &crate::tokens::Tokens,
) -> ApiResult<()> {
    let forbidden = || ApiError::Status(403, "memory transfer is disabled or unauthorized".into());
    let token = request
        .headers()
        .get(TOKEN)
        .ok_or_else(forbidden)?
        .as_bytes();
    let path = std::env::var_os("KUMOBAD_TRANSFER_TOKEN_FILE").ok_or_else(forbidden)?;
    if api.accepts(token) || !credentials(path.into())?.accepts(token) {
        return Err(forbidden());
    }
    Ok(())
}

pub async fn handle(
    service: Arc<Service>,
    request: Request<Incoming>,
    api: &crate::tokens::Tokens,
) -> ApiResult<Response<Body>> {
    authorize_transfer(&request, api)?;
    if request.method() != hyper::Method::POST {
        return Err(ApiError::Status(
            403,
            "memory transfer is disabled or unauthorized".into(),
        ));
    }
    match request.uri().path().strip_prefix(PREFIX) {
        Some("probe") => {
            let image: String = read_json(request.into_body()).await?;
            let probe = service.probe_memory(&image).await?;
            Ok(json_response(200, json!(probe)))
        }
        Some("send") => {
            let body = read_json(request.into_body()).await?;
            let (transfer, revision) = detached(service, move |service| async move {
                service.send_memory(body).await
            })
            .await?;
            let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(4);
            let mut chunks = transfer.chunks;
            tokio::spawn(async move {
                while let Some(item) = chunks.recv().await {
                    if !matches!(
                        tokio::time::timeout(std::time::Duration::from_secs(60), tx.send(item))
                            .await,
                        Ok(Ok(()))
                    ) {
                        break;
                    }
                }
            });
            let stream = ReceiverStream::new(rx).map(|item| item.map(Frame::data));
            Ok(Response::builder()
                .header("content-type", TYPE)
                .header("content-length", transfer.length)
                .header("cache-control", "no-store")
                .header(REVISION, revision)
                .body(BodyExt::boxed(StreamBody::new(stream)))
                .unwrap())
        }
        Some("receive")
            if request
                .headers()
                .get("content-type")
                .is_some_and(|t| t == TYPE) =>
        {
            let (reader, task) = files::body_reader(request.into_body());
            let result = detached(service, move |service| async move {
                service.receive_memory(reader).await
            })
            .await;
            if result.is_err() {
                task.abort();
            }
            Ok(json_response(200, json!({"sandboxes":result?})))
        }
        Some("commit") => {
            let body = read_json(request.into_body()).await?;
            detached(service, move |service| async move {
                service.commit_move(body).await
            })
            .await?;
            Ok(json_response(200, json!({"deleted":true})))
        }
        _ => Err(ApiError::Status(404, "route not found".into())),
    }
}
