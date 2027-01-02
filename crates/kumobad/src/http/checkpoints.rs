use super::{
    Body, closing, detached, error_response, files, json_bytes_response, json_typed_response,
    read_json,
};
use crate::{
    model::{CheckpointSummary, CreateCheckpointRequest, ResetRequest},
    service::{ApiError, ApiResult, Service},
};
use bytes::Bytes;
use http_body_util::{BodyExt, StreamBody};
use hyper::{
    Request, Response,
    body::{Frame, Incoming},
};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_stream::{StreamExt, wrappers::ReceiverStream};

pub const CHECKPOINT_ARCHIVE_TYPE: &str = "application/vnd.kumoba.checkpoint";

#[derive(serde::Serialize)]
struct ListCheckpointsResponse {
    checkpoints: Vec<CheckpointSummary>,
}

pub(super) async fn create(
    request: Request<Incoming>,
    service: Arc<Service>,
) -> ApiResult<Response<Body>> {
    let body: CreateCheckpointRequest = read_json(request.into_body()).await?;
    let summary = detached(service, move |service| async move {
        service.create_checkpoint(body).await
    })
    .await?;
    Ok(json_typed_response(200, &summary))
}

pub(super) fn list(service: &Service) -> Response<Body> {
    json_typed_response(
        200,
        &ListCheckpointsResponse {
            checkpoints: service.list_checkpoints(),
        },
    )
}

pub(super) fn get(service: &Service, id: &str) -> ApiResult<Response<Body>> {
    let summary = service.get_checkpoint(id)?;
    Ok(json_typed_response(200, &summary))
}

pub(super) async fn delete(service: Arc<Service>, id: String) -> ApiResult<Response<Body>> {
    detached(service, move |service| async move {
        service.delete_checkpoint(&id).await
    })
    .await?;
    Ok(json_bytes_response(
        200,
        Bytes::from_static(b"{\"deleted\":true}"),
    ))
}

pub(super) async fn export(service: Arc<Service>, id: &str) -> ApiResult<Response<Body>> {
    let mut export = service.export_checkpoint(id).await?;
    let length = export.len();
    let ckpt_id = export.info().id;
    let (sender, receiver) = mpsc::channel::<std::io::Result<Bytes>>(4);
    tokio::spawn(async move {
        while let Some(chunk) = export.next().await {
            if !matches!(
                tokio::time::timeout(files::UPLOAD_IDLE, sender.send(chunk)).await,
                Ok(Ok(()))
            ) {
                return;
            }
        }
    });
    let stream = ReceiverStream::new(receiver).map(|item| item.map(Frame::data));
    Ok(Response::builder()
        .status(200)
        .header("content-type", CHECKPOINT_ARCHIVE_TYPE)
        .header("content-length", length)
        .header("x-file-size", length)
        .header(
            "content-disposition",
            format!("attachment; filename=\"{ckpt_id}.kumoba-ckpt\""),
        )
        .header("cache-control", "no-store")
        .body(BodyExt::boxed(StreamBody::new(stream)))
        .expect("static response headers"))
}

pub(super) async fn import(
    request: Request<Incoming>,
    service: Arc<Service>,
    listener: super::Listener,
    tokens: &crate::tokens::Tokens,
) -> ApiResult<Response<Body>> {
    if listener != super::Listener::SecureApi {
        return Ok(super::refuse_upload(
            request.into_body(),
            ApiError::Status(
                403,
                "checkpoint import requires a Unix socket or mutual TLS with a transfer token"
                    .into(),
            ),
        )
        .await);
    }
    if let Err(error) = super::transfer::authorize_transfer(&request, tokens) {
        return Ok(super::refuse_upload(request.into_body(), error).await);
    }
    let (reader, task) = files::body_reader(request.into_body());
    let result = detached(service, move |service| async move {
        service.import_checkpoint(reader).await
    })
    .await;
    match result {
        Ok(summary) => Ok(json_typed_response(200, &summary)),
        Err(error) => {
            task.abort();
            Ok(closing(error_response(error)))
        }
    }
}

pub(super) async fn reset(
    request: Request<Incoming>,
    service: Arc<Service>,
    id: String,
) -> ApiResult<Response<Body>> {
    let body: ResetRequest = read_json(request.into_body()).await?;
    let summary = detached(service, move |service| async move {
        service.reset(&id, body).await
    })
    .await?;
    Ok(json_typed_response(200, &summary))
}

pub(crate) fn validate_checkpoint_host_param(
    service: &Service,
    host: Option<&str>,
) -> ApiResult<()> {
    if let Some(host) = host
        && host != service.host_id()
    {
        return Err(ApiError::bad_request(format!(
            "this is host {}, not {host}",
            service.host_id()
        )));
    }
    Ok(())
}
