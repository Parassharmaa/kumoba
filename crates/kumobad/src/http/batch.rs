use super::{Body, detached, exec, json_typed_response, optional_param, query, read_json};
use crate::{
    model::{
        BatchAction, BatchFailure, BatchRequest, BatchResponse, BatchSuccess, CreateRequest,
        DEFAULT_CPU, DEFAULT_MEMORY_MIB, MAX_BATCH_SIZE, MAX_WAIT_MS, RenewLeasesRequest, Summary,
        check_label_keys,
    },
    service::{ApiError, ApiResult, Service},
};
use hyper::{Request, Response, body::Incoming};
use std::sync::Arc;

const BATCH_PARALLEL: usize = 32;

pub(super) async fn renew_leases(
    request: Request<Incoming>,
    service: Arc<Service>,
) -> ApiResult<Response<Body>> {
    let body: RenewLeasesRequest = read_json(request.into_body()).await?;
    let result = detached(service, move |service| async move {
        service.renew_leases(body).await
    })
    .await?;
    Ok(json_typed_response(200, &result))
}

pub(super) async fn bulk_delete(
    request: &Request<Incoming>,
    service: Arc<Service>,
) -> ApiResult<Response<Body>> {
    let params = query(request);
    let filter = crate::model::label_filter(
        params
            .iter()
            .filter(|(key, _)| key == "label")
            .map(|(_, value)| value.as_str()),
    )
    .map_err(ApiError::bad_request)?;
    if filter.is_empty() {
        return Err(ApiError::bad_request(
            "at least one label filter is required for bulk delete",
        ));
    }
    let dry_run = match optional_param(&params, "dryRun").as_deref() {
        None | Some("false" | "0") => false,
        Some("true" | "1") => true,
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "invalid dryRun {other:?}: expected true or false"
            )));
        }
    };
    let result = detached(service, move |service| async move {
        service.bulk_delete_by_label(&filter, dry_run).await
    })
    .await?;
    Ok(json_typed_response(200, &result))
}

pub(super) async fn batch(
    request: Request<Incoming>,
    service: Arc<Service>,
) -> ApiResult<Response<Body>> {
    let body: BatchRequest = read_json(request.into_body()).await?;
    let result = detached(service, move |service| async move {
        execute_batch(&service, body).await
    })
    .await?;
    Ok(json_typed_response(200, &result))
}

fn expand_create_requests(body: BatchRequest) -> ApiResult<Vec<CreateRequest>> {
    if !body.ids.is_empty() {
        return Err(ApiError::bad_request(
            "ids cannot be used with action create",
        ));
    }
    if body.if_idle_for_ms.is_some() {
        return Err(ApiError::bad_request(
            "ifIdleForMs is only supported with stop or hibernate",
        ));
    }
    if body.wait_ms > 0 && !body.start {
        return Err(ApiError::bad_request("waitMs needs start"));
    }
    if body.wait_ms > MAX_WAIT_MS {
        return Err(ApiError::bad_request(format!(
            "waitMs is at most {MAX_WAIT_MS}"
        )));
    }
    let count = match (body.count, body.items.len()) {
        (Some(count), 0) => count,
        (None, 0) => {
            return Err(ApiError::bad_request(
                "batch create requires count (1 to 256) or non-empty items",
            ));
        }
        (None, len) => len,
        (Some(count), len) if count == len => count,
        (Some(count), len) => {
            return Err(ApiError::bad_request(format!(
                "count ({count}) must match items length ({len}) when both are provided"
            )));
        }
    };
    if count == 0 || count > MAX_BATCH_SIZE {
        return Err(ApiError::bad_request(format!(
            "count must be between 1 and {MAX_BATCH_SIZE}"
        )));
    }
    check_label_keys(&body.labels).map_err(ApiError::bad_request)?;
    let image = body.image.unwrap_or_else(|| "default".into());
    let cpu = body.cpu.unwrap_or(DEFAULT_CPU);
    let memory_mib = body.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB);
    let auto_stop_minutes = body.auto_stop_minutes.unwrap_or(0);
    let auto_hibernate_minutes = body.auto_hibernate_minutes.unwrap_or(0);
    let network = body.network.unwrap_or_default();

    let mut items = body.items.into_iter();
    let mut requests = Vec::with_capacity(count);
    for _ in 0..count {
        let item = items.next().unwrap_or_default();
        check_label_keys(&item.labels).map_err(ApiError::bad_request)?;
        let mut labels = body.labels.clone();
        labels.extend(item.labels);
        let mut placement = body.placement.clone();
        placement.extend(item.placement);
        let max_lifetime_seconds = item.max_lifetime_seconds.or(body.max_lifetime_seconds);
        let lease_seconds = item.lease_seconds.or(body.lease_seconds);
        if max_lifetime_seconds == Some(0) {
            return Err(ApiError::bad_request(
                "maxLifetimeSeconds must be at least 1",
            ));
        }
        if lease_seconds == Some(0) {
            return Err(ApiError::bad_request("leaseSeconds must be at least 1"));
        }
        requests.push(CreateRequest {
            image: image.clone(),
            labels,
            cpu,
            memory_mib,
            auto_stop_minutes,
            auto_hibernate_minutes,
            auto_delete_minutes: body.auto_delete_minutes,
            max_lifetime_seconds,
            lease_seconds,
            delete_on_expiry: item.delete_on_expiry.unwrap_or(body.delete_on_expiry),
            network: network.clone(),
            egress_routes: body.egress_routes.clone(),
            start: body.start,
            wait_ms: body.wait_ms,
            placement,
        });
    }
    Ok(requests)
}

async fn create_one(service: &Service, request: CreateRequest) -> ApiResult<Summary> {
    if !request.start {
        return service.create(request, false).await;
    }
    let reservation = service.reserve(&request).await?;
    let created = service.create(request, true).await?;
    let id = created.meta.id.clone();
    match service.start_reserved(&id, reservation).await {
        Ok(mut summary) => {
            if let Err(error) = service.keep(&id).await {
                exec::discard(service, &id, false).await;
                return Err(error);
            }
            summary.meta.ephemeral = false;
            Ok(summary)
        }
        Err(mut error) => {
            exec::discard(service, &id, false).await;
            if let ApiError::Sandbox(kumoba::Error::BootFailed(failure)) = &mut error {
                failure.forget_removed_log();
            }
            Err(error)
        }
    }
}

async fn execute_batch(service: &Arc<Service>, body: BatchRequest) -> ApiResult<BatchResponse> {
    if body.action == BatchAction::Create {
        return execute_batch_create(service, body).await;
    }
    execute_batch_existing(service, body).await
}

async fn execute_batch_create(
    service: &Arc<Service>,
    body: BatchRequest,
) -> ApiResult<BatchResponse> {
    let requests = expand_create_requests(body)?;
    let count = requests.len();
    let slots = Arc::new(tokio::sync::Semaphore::new(BATCH_PARALLEL));
    let mut tasks = tokio::task::JoinSet::new();
    for (index, request) in requests.into_iter().enumerate() {
        let service = service.clone();
        let slots = slots.clone();
        tasks.spawn(async move {
            let _permit = slots
                .acquire_owned()
                .await
                .expect("batch semaphore is never closed");
            (index, create_one(&service, request).await)
        });
    }
    let mut outcomes = Vec::with_capacity(count);
    let mut seen = vec![false; count];
    while let Some(joined) = tasks.join_next().await {
        if let Ok((index, outcome)) = joined {
            if let Some(slot) = seen.get_mut(index) {
                *slot = true;
            }
            outcomes.push((index, outcome));
        }
    }
    for (index, completed) in seen.into_iter().enumerate() {
        if !completed {
            outcomes.push((
                index,
                Err(ApiError::Status(
                    500,
                    "batch create task panicked before completing".into(),
                )),
            ));
        }
    }
    outcomes.sort_by_key(|(index, _)| *index);
    let mut sandboxes = Vec::new();
    let mut succeeded = Vec::new();
    let mut failed = Vec::new();
    for (index, outcome) in outcomes {
        match outcome {
            Ok(summary) => {
                let id = summary.meta.id.clone();
                sandboxes.push(summary.clone());
                succeeded.push(BatchSuccess {
                    index: Some(index),
                    id,
                    deleted: None,
                    sandbox: Some(summary),
                });
            }
            Err(error) => failed.push(BatchFailure {
                index: Some(index),
                id: None,
                status: error.status(),
                error: error.code().to_string(),
                message: error.to_string(),
                may_exist: false,
            }),
        }
    }
    Ok(BatchResponse {
        action: BatchAction::Create,
        sandboxes,
        succeeded,
        failed,
    })
}

#[allow(clippy::too_many_lines)]
async fn execute_batch_existing(
    service: &Arc<Service>,
    body: BatchRequest,
) -> ApiResult<BatchResponse> {
    let action = body.action;
    if body.count.is_some() || !body.items.is_empty() {
        return Err(ApiError::bad_request(
            "count and items are only used with action create",
        ));
    }
    if body.if_idle_for_ms.is_some()
        && !matches!(action, BatchAction::Stop | BatchAction::Hibernate)
    {
        return Err(ApiError::bad_request(
            "ifIdleForMs is only supported with stop or hibernate",
        ));
    }
    if body.ids.is_empty() || body.ids.len() > MAX_BATCH_SIZE {
        return Err(ApiError::bad_request(format!(
            "ids must contain 1 to {MAX_BATCH_SIZE} sandbox ids"
        )));
    }
    let idle_ms = body.if_idle_for_ms;
    let ids = body.ids;
    let slots = Arc::new(tokio::sync::Semaphore::new(BATCH_PARALLEL));
    let mut tasks = tokio::task::JoinSet::new();
    for (index, id) in ids.iter().cloned().enumerate() {
        let service = service.clone();
        let slots = slots.clone();
        tasks.spawn(async move {
            let _permit = slots
                .acquire_owned()
                .await
                .expect("batch semaphore is never closed");
            let outcome: ApiResult<Option<Summary>> = match action {
                BatchAction::Start => service.start(&id).await.map(Some),
                BatchAction::Stop => match idle_ms {
                    Some(ms) => service.stop_if_idle(&id, ms).await.map(Some),
                    None => service.stop(&id).await.map(Some),
                },
                BatchAction::Hibernate => service.hibernate(&id, idle_ms).await.map(Some),
                BatchAction::Pause => service.pause(&id).await.map(Some),
                BatchAction::Resume => service.resume(&id).await.map(Some),
                BatchAction::Delete => service.delete(&id).await.map(|()| None),
                BatchAction::Create => unreachable!(),
            };
            (index, id, outcome)
        });
    }
    let mut outcomes = Vec::with_capacity(ids.len());
    let mut seen = vec![false; ids.len()];
    while let Some(joined) = tasks.join_next().await {
        if let Ok((index, id, outcome)) = joined {
            if let Some(slot) = seen.get_mut(index) {
                *slot = true;
            }
            outcomes.push((index, id, outcome));
        }
    }
    for (index, completed) in seen.into_iter().enumerate() {
        if !completed {
            outcomes.push((
                index,
                ids[index].clone(),
                Err(ApiError::Status(
                    500,
                    "batch action task panicked before completing".into(),
                )),
            ));
        }
    }
    outcomes.sort_by_key(|(index, _, _)| *index);
    let mut sandboxes = Vec::new();
    let mut succeeded = Vec::new();
    let mut failed = Vec::new();
    for (index, id, outcome) in outcomes {
        match outcome {
            Ok(Some(summary)) => {
                sandboxes.push(summary.clone());
                succeeded.push(BatchSuccess {
                    index: Some(index),
                    id,
                    deleted: None,
                    sandbox: Some(summary),
                });
            }
            Ok(None) => {
                succeeded.push(BatchSuccess {
                    index: Some(index),
                    id,
                    deleted: Some(true),
                    sandbox: None,
                });
            }
            Err(error) => failed.push(BatchFailure {
                index: Some(index),
                id: Some(id),
                status: error.status(),
                error: error.code().to_string(),
                message: error.to_string(),
                may_exist: false,
            }),
        }
    }
    Ok(BatchResponse {
        action,
        sandboxes,
        succeeded,
        failed,
    })
}
