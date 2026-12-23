use super::{Body, desktop, full, json_response};
use crate::{
    model::{DashboardRequest, Summary},
    preview::{Access, PreviewClaims, PreviewKey},
    service::{ApiError, ApiResult, Service, now_ms},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use hyper::{Method, Response};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

pub(super) fn mint(service: &Service, request: &DashboardRequest) -> Response<Body> {
    let exp = desktop::link_expiry(request.ttl_seconds);
    let path = |access| {
        format!(
            "/v1/dashboard/{}/",
            service.preview_key.sign_dashboard(access, exp)
        )
    };
    let watch = path(Access::Watch);
    let primary = if request.watch_only {
        watch.clone()
    } else {
        path(Access::Control)
    };
    json_response(
        200,
        json!({
            "url": service.public_link(&primary),
            "path": primary,
            "watchUrl": service.public_link(&watch),
            "watchPath": watch,
            "expiresAtMs": exp,
        }),
    )
}

fn tile(
    key: &PreviewKey,
    summary: &Summary,
    host_view: bool,
    access: Access,
    exp_ms: u64,
) -> Value {
    let meta = &summary.meta;
    let url = |access| {
        let token = key.sign(&PreviewClaims {
            sandbox_id: meta.id.clone(),
            port: desktop::DESKTOP_STREAM_PORT,
            exp_ms,
            host_view,
            view: true,
            access,
        });
        format!("/v1/preview/{token}/")
    };
    let mut tile = json!({
        "id": meta.id,
        "name": meta.labels.get("name"),
        "image": meta.image,
        "state": summary.state,
        "lastActivityAtMs": summary.last_activity_at_ms,
        "startedAtMs": meta.started_at_ms,
        "watchUrl": url(Access::Watch),
    });
    if access == Access::Control {
        tile["url"] = json!(url(Access::Control));
    }
    tile
}

async fn feed(service: &Arc<Service>, access: Access, exp: u64) -> ApiResult<Value> {
    let (summaries, _) = service.list(&[], None, usize::MAX).await?;
    let mut tiles = Vec::new();
    let mut probes = tokio::task::JoinSet::new();
    for summary in summaries
        .into_iter()
        .filter(|s| s.state == "started" && !s.paused)
    {
        let service = service.clone();
        probes.spawn(async move {
            let id = &summary.meta.id;
            let probe = async {
                let (socket, host) = service.probe_view(id, desktop::DESKTOP_STREAM_PORT).await?;
                let tokens = service.preview_key.view_tokens(id);
                desktop::grants_watching(socket, &tokens.watch)
                    .await
                    .then_some(host)
            };
            let host = tokio::time::timeout(Duration::from_secs(2), probe)
                .await
                .ok()??;
            Some(tile(&service.preview_key, &summary, host, access, exp))
        });
        if probes.len() >= 16
            && let Some(Ok(Some(tile))) = probes.join_next().await
        {
            tiles.push(tile);
        }
    }
    while let Some(result) = probes.join_next().await {
        if let Ok(Some(tile)) = result {
            tiles.push(tile);
        }
    }
    tiles.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(json!({"sandboxes": tiles, "watchOnly": access == Access::Watch, "expiresAtMs": exp}))
}

pub(super) async fn serve(
    service: &Arc<Service>,
    method: &Method,
    path: &str,
) -> ApiResult<Response<Body>> {
    let (token, rest) = path.split_once('/').unwrap_or(("", ""));
    let (access, exp) = service
        .preview_key
        .verify_dashboard(token, now_ms())
        .ok_or_else(|| ApiError::Status(403, "dashboard token is invalid or expired".into()))?;
    let mut response = Response::builder()
        .header("cache-control", "no-store")
        .header("referrer-policy", "no-referrer")
        .header("cross-origin-opener-policy", "same-origin")
        .header("x-content-type-options", "nosniff");
    let body = match (method, rest) {
        (&Method::GET, "") => {
            let mut bytes = [0; 16];
            crate::preview::getrandom(&mut bytes)
                .map_err(|error| ApiError::Status(500, error.to_string()))?;
            let nonce = STANDARD.encode(bytes);
            let policy = format!(
                "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; \
                 frame-src 'self'; connect-src 'self'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'"
            );
            response = response
                .header("content-type", "text/html; charset=utf-8")
                .header("content-security-policy", policy);
            full(include_str!("dashboard.html").replace("NONCE", &nonce))
        }
        (&Method::GET, "state") => {
            response = response.header("content-type", "application/json");
            full(feed(service, access, exp).await?.to_string())
        }
        _ => return Err(ApiError::Status(404, "route not found".into())),
    };
    Ok(response.body(body).expect("valid dashboard headers"))
}
