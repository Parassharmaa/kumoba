use super::{Body, detached, json_response, json_typed_response, read_json};
use crate::{
    model::{ClaimPoolRequest, CreatePoolRequest},
    service::{ApiResult, Service},
};
use hyper::{Request, Response, body::Incoming};
use serde_json::json;
use std::sync::Arc;

pub(super) async fn create_pool(
    request: Request<Incoming>,
    service: Arc<Service>,
) -> ApiResult<Response<Body>> {
    let body: CreatePoolRequest = read_json(request.into_body()).await?;
    let status = detached(service, move |service| async move {
        service.pools().upsert(body).await
    })
    .await?;
    Ok(json_typed_response(200, &status))
}

pub(super) fn list_pools(service: &Service) -> Response<Body> {
    let pools = service.pools().list();
    json_response(200, json!({"pools": pools}))
}

pub(super) fn get_pool(service: &Service, name: &str) -> ApiResult<Response<Body>> {
    let status = service.pools().get(name)?;
    Ok(json_typed_response(200, &status))
}

pub(super) async fn delete_pool(service: Arc<Service>, name: String) -> ApiResult<Response<Body>> {
    let deleted = detached(service, move |service| async move {
        service.pools().delete(&name).await
    })
    .await?;
    Ok(json_typed_response(200, &deleted))
}

pub(super) async fn claim_pool(
    request: Request<Incoming>,
    service: Arc<Service>,
    name: String,
) -> ApiResult<Response<Body>> {
    let body: ClaimPoolRequest = read_json(request.into_body()).await?;
    let claimed = detached(service, move |service| async move {
        service.pools().claim(&name, body).await
    })
    .await?;
    Ok(json_typed_response(200, &claimed))
}
