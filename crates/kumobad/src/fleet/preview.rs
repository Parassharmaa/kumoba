use super::{Fleet, upstream};
use crate::{
    http::Body,
    service::{ApiError, ApiResult},
};
use hyper::{Request, Response, body::Incoming};
use serde_json::Value;
use std::sync::Arc;

const PREFIX: &str = "/v1/preview/";

fn not_found() -> ApiError {
    ApiError::Status(404, "preview not found".into())
}

pub fn host_path(host_id: &str, path: &str) -> Option<String> {
    path.strip_prefix(PREFIX)
        .map(|rest| format!("{PREFIX}{host_id}/{rest}"))
}

fn viewer_path(host_id: &str, link: &str) -> Option<String> {
    let (path, query) = match link.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (link, None),
    };
    let mut rewritten = host_path(host_id, path)?;
    if let Some(query) = query {
        let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
            .map(|(key, value)| {
                let value = match (key.as_ref(), value.strip_prefix(&PREFIX[1..])) {
                    ("path", Some(rest)) => format!("{}{host_id}/{rest}", &PREFIX[1..]),
                    _ => value.into_owned(),
                };
                (key.into_owned(), value)
            })
            .collect();
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in &pairs {
            serializer.append_pair(key, value);
        }
        rewritten.push('?');
        rewritten.push_str(&serializer.finish());
    }
    Some(rewritten)
}

pub fn relinked(host_id: &str, value: &Value, base: Option<&str>) -> Value {
    let mut value = value.clone();
    for (url, path) in [("url", "path"), ("watchUrl", "watchPath")] {
        let Some(rewritten) = value[path]
            .as_str()
            .and_then(|path| viewer_path(host_id, path))
        else {
            continue;
        };
        value[url] = base.map(|base| format!("{base}{rewritten}")).into();
        value[path] = rewritten.into();
    }
    if let Some(proxy_path) = value["proxyPath"].as_str()
        && let Some(rest) = proxy_path.strip_prefix("/v1/sandboxes/")
    {
        value["proxyPath"] = format!("/v1/sandboxes/{host_id}.{rest}").into();
    }
    value
}

impl Fleet {
    pub fn relink(&self, host_id: &str, value: &mut Value) {
        let base = self.public_link("");
        let mut updated = relinked(host_id, value, base.as_deref());
        if let Some(domain) = self.preview_wildcard_domain()
            && let Some(proxy_path) = updated["proxyPath"].as_str()
            && let Some(route) = crate::preview_policy::parse_port_proxy_route(proxy_path)
            && let Some((parsed_host, sandbox_id)) = super::route::split(route.sandbox_id)
            && parsed_host == host_id
            && let Some(port) = crate::preview_policy::parse_port_str(route.port_raw)
        {
            let label = format!("{port}-{sandbox_id}.{host_id}");
            let origin = crate::preview_policy::wildcard_origin(
                self.public_url().as_deref(),
                &domain,
                &label,
            );
            updated["wildcardUrl"] = format!("{origin}/").into();
            if let Some(token) = updated["token"].as_str() {
                updated["bootstrapUrl"] = format!(
                    "{origin}{}?token={token}",
                    crate::preview_policy::BOOTSTRAP_PATH
                )
                .into();
            }
        } else if let Some(obj) = updated.as_object_mut() {
            obj.remove("wildcardUrl");
            obj.remove("bootstrapUrl");
        }
        *value = updated;
    }
}

pub async fn forward(
    fleet: &Arc<Fleet>,
    mut request: Request<Incoming>,
    browse: bool,
) -> ApiResult<Response<Body>> {
    let rest = request
        .uri()
        .path()
        .strip_prefix(PREFIX)
        .ok_or_else(not_found)?;
    let (host_id, token_and_path) = rest.split_once('/').ok_or_else(not_found)?;
    let host_id = host_id.to_string();
    let target = format!(
        "{PREFIX}{token_and_path}{}",
        request
            .uri()
            .query()
            .map(|query| format!("?{query}"))
            .unwrap_or_default()
    );
    let host = fleet.registry.host(&host_id).ok_or_else(not_found)?;
    let upstream = host.upstream.as_ref().map_err(|_| not_found())?;
    if host.status().identity_refused.is_some() {
        return Err(not_found());
    }
    let preview = upstream.preview.as_ref().ok_or_else(|| {
        ApiError::Status(
            502,
            format!("host {host_id} has no preview URL in this fleet"),
        )
    })?;
    *request.uri_mut() = target
        .parse()
        .map_err(|_| ApiError::bad_request("invalid preview path"))?;
    let headers = request.headers_mut();
    headers.remove(hyper::header::AUTHORIZATION);
    headers.remove(hyper::header::TRANSFER_ENCODING);
    headers.insert(
        hyper::header::HOST,
        hyper::header::HeaderValue::from_str(preview.authority())
            .map_err(|error| ApiError::Status(500, error.to_string()))?,
    );
    let client = hyper::upgrade::on(&mut request);
    let mut sender = preview
        .connect()
        .await
        .map_err(|why| upstream::unavailable(&host_id, &why))?;
    let mut response = sender
        .send_request(request)
        .await
        .map_err(|error| upstream::unavailable(&host_id, &error.to_string()))?;
    let (head, allowed) = crate::http::preview_head(response.status().as_u16(), browse);
    let mut headers = head
        .body(())
        .map_err(|error| ApiError::Status(502, error.to_string()))?
        .into_parts()
        .0
        .headers;
    for (name, value) in response.headers() {
        if name == hyper::header::LOCATION {
            if let Some(location) = allowed
                .contains(&"location")
                .then(|| value.to_str().ok())
                .flatten()
                .and_then(|location| host_path(&host_id, location))
                .and_then(|location| hyper::header::HeaderValue::from_str(&location).ok())
            {
                headers.insert(hyper::header::LOCATION, location);
            }
        } else if name == hyper::header::CONTENT_LENGTH || allowed.contains(&name.as_str()) {
            headers.insert(name.clone(), value.clone());
        }
    }
    *response.headers_mut() = headers;
    Ok(upstream::splice(response, client))
}

/// Forward a header-authenticated (`X-Kumoba-Preview-Token: <hostId>/<token>`) root preview
/// request on the fleet's browser preview listener to the target host's preview listener.
pub async fn forward_header_preview(
    fleet: &Arc<Fleet>,
    mut request: Request<Incoming>,
) -> Option<ApiResult<Response<Body>>> {
    let raw = request
        .headers()
        .get(crate::preview_policy::PREVIEW_TOKEN_HEADER)?
        .to_str()
        .ok()?
        .trim()
        .to_string();
    let Some((host_id, token)) = raw.split_once('/') else {
        return Some(Err(ApiError::Status(
            403,
            "fleet preview token header must have the form <hostId>/<token>".into(),
        )));
    };
    if host_id.is_empty() || token.is_empty() {
        return Some(Err(ApiError::Status(
            403,
            "fleet preview token header must have the form <hostId>/<token>".into(),
        )));
    }
    let host_id = host_id.to_string();
    let token = token.to_string();
    let Some(host) = fleet.registry.host(&host_id) else {
        return Some(Err(not_found()));
    };
    let Ok(upstream) = host.upstream.as_ref() else {
        return Some(Err(not_found()));
    };
    if host.status().identity_refused.is_some() {
        return Some(Err(not_found()));
    }
    let Some(preview) = upstream.preview.as_ref() else {
        return Some(Err(ApiError::Status(
            502,
            format!("host {host_id} has no preview URL in this fleet"),
        )));
    };
    let Ok(token_header) = hyper::header::HeaderValue::from_str(&token) else {
        return Some(Err(ApiError::Status(
            403,
            "preview token header is invalid".into(),
        )));
    };
    let Ok(host_header) = hyper::header::HeaderValue::from_str(preview.authority()) else {
        return Some(Err(ApiError::Status(500, "invalid host authority".into())));
    };
    let headers = request.headers_mut();
    super::route::strip_fleet_auth_and_bootstrap_cookies(headers, &fleet.tokens);
    super::route::preserve_forwarded_host_and_proto(headers, fleet.preview_is_https());
    headers.insert(
        hyper::header::HeaderName::from_static(crate::preview_policy::PREVIEW_TOKEN_HEADER),
        token_header,
    );
    headers.remove(hyper::header::TRANSFER_ENCODING);
    headers.insert(hyper::header::HOST, host_header);

    let client =
        crate::preview_policy::is_websocket_upgrade_request(request.method(), request.headers())
            .then(|| hyper::upgrade::on(&mut request));
    let mut sender = match preview.connect().await {
        Ok(sender) => sender,
        Err(why) => return Some(Err(upstream::unavailable(&host_id, &why))),
    };
    let response = match sender.send_request(request).await {
        Ok(response) => response,
        Err(error) => return Some(Err(upstream::unavailable(&host_id, &error.to_string()))),
    };
    if let Some(client) = client {
        return Some(Ok(upstream::splice(response, client)));
    }
    Some(Ok(upstream::respond(response)))
}

async fn verify_token_on_host(
    fleet: &Arc<Fleet>,
    token: &str,
    target: &crate::preview_policy::FleetWildcardTarget,
) -> ApiResult<u64> {
    let host = fleet.registry.host(&target.host_id).ok_or_else(not_found)?;
    if host.status().identity_refused.is_some() {
        return Err(not_found());
    }
    let upstream = host.upstream(fleet.unhealthy_after)?;
    let payload = serde_json::json!({
        "token": token,
        "sandboxId": target.sandbox_id,
        "port": target.port,
    });
    let (status, body) = host
        .guard(
            fleet.unhealthy_after,
            upstream.json(
                hyper::Method::POST,
                "/v1/preview-verify",
                Some(&payload),
                std::time::Duration::from_secs(10),
            ),
        )
        .await?;
    if status != 200 {
        let message = body["message"]
            .as_str()
            .unwrap_or("preview token is invalid or expired")
            .to_string();
        return Err(ApiError::Status(status, message));
    }
    let exp_ms = body["expMs"].as_u64().ok_or_else(|| {
        ApiError::Status(502, "host preview verify response missing expMs".into())
    })?;
    Ok(exp_ms.saturating_sub(crate::service::now_ms()) / 1000)
}

fn sanitize_wildcard_response_cookies(response: &mut Response<Body>) {
    if !response.headers().contains_key(hyper::header::SET_COOKIE) {
        return;
    }
    let sanitized: Vec<hyper::header::HeaderValue> = response
        .headers()
        .get_all(hyper::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(crate::preview_policy::sanitize_guest_set_cookie)
        .filter_map(|s| hyper::header::HeaderValue::from_str(&s).ok())
        .collect();
    response.headers_mut().remove(hyper::header::SET_COOKIE);
    for val in sanitized {
        response
            .headers_mut()
            .append(hyper::header::SET_COOKIE, val);
    }
}

/// Forward a wildcard subdomain request (`<port>-<sandboxId>.<hostId>.<wildcard_domain>`)
/// on the fleet's browser preview listener to the target host's port proxy endpoint.
#[allow(clippy::too_many_lines)]
pub async fn forward_wildcard(
    fleet: &Arc<Fleet>,
    mut request: Request<Incoming>,
) -> Option<ApiResult<Response<Body>>> {
    let domain = fleet.preview_wildcard_domain()?;
    let host_header = request
        .headers()
        .get(hyper::header::HOST)
        .and_then(|value| value.to_str().ok())?
        .to_string();
    let target = crate::preview_policy::parse_fleet_wildcard_host(&host_header, &domain)?;

    // Bootstrap endpoint (`/_kumoba/auth`) or query handoff (`?_kumoba_token=<tok>`).
    if request.uri().path() == crate::preview_policy::BOOTSTRAP_PATH
        && matches!(*request.method(), hyper::Method::GET | hyper::Method::POST)
    {
        return Some(handle_fleet_wildcard_bootstrap(&request, fleet, &target).await);
    }
    if request.method() == hyper::Method::GET
        && let Some(query) = request.uri().query()
        && let Some(token) = url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == crate::preview_policy::BOOTSTRAP_QUERY_TOKEN)
            .map(|(_, value)| value.into_owned())
    {
        return Some(
            handle_fleet_wildcard_query_handoff(
                request.uri().path(),
                query,
                &token,
                fleet,
                &target,
            )
            .await,
        );
    }

    // Authenticate via `X-Kumoba-Preview-Token` header or bootstrap cookie.
    // The downstream host cryptographically verifies the HMAC signature against its own preview key.
    let token = if let Some(val) = request
        .headers()
        .get(crate::preview_policy::PREVIEW_TOKEN_HEADER)
    {
        match val.to_str().ok().map(str::trim).filter(|s| !s.is_empty()) {
            Some(tok) => tok.to_string(),
            None => {
                return Some(Err(ApiError::Status(
                    403,
                    "preview token header is invalid".into(),
                )));
            }
        }
    } else {
        let candidates = crate::preview_policy::extract_bootstrap_cookies(request.headers());
        if candidates.is_empty() {
            return Some(Err(ApiError::Status(
                403,
                "preview token header or bootstrap cookie is required".into(),
            )));
        }
        let needs_origin_check = crate::preview_policy::is_websocket_upgrade_request(
            request.method(),
            request.headers(),
        ) || !request.method().is_safe();
        if needs_origin_check {
            let origin_ok = request
                .headers()
                .get(hyper::header::ORIGIN)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|origin| {
                    crate::preview_policy::origin_matches_host(
                        origin,
                        &host_header,
                        fleet.preview_is_https(),
                    )
                });
            if !origin_ok {
                return Some(Err(ApiError::Status(
                    403,
                    "cross-origin cookie request on preview origin is forbidden".into(),
                )));
            }
        }
        if candidates.len() == 1 {
            candidates.into_iter().next().unwrap()
        } else {
            let mut matched = None;
            let mut last_err = ApiError::Status(403, "preview token is invalid or expired".into());
            for cand in candidates {
                match verify_token_on_host(fleet, &cand, &target).await {
                    Ok(_) => {
                        matched = Some(cand);
                        break;
                    }
                    Err(err) => last_err = err,
                }
            }
            match matched {
                Some(tok) => tok,
                None => return Some(Err(last_err)),
            }
        }
    };

    super::route::strip_fleet_auth_and_bootstrap_cookies(request.headers_mut(), &fleet.tokens);
    super::route::preserve_forwarded_host_and_proto(
        request.headers_mut(),
        fleet.preview_is_https(),
    );

    let Ok(token_header) = hyper::header::HeaderValue::from_str(&token) else {
        return Some(Err(ApiError::Status(
            403,
            "preview token header is invalid".into(),
        )));
    };
    request.headers_mut().insert(
        hyper::header::HeaderName::from_static(crate::preview_policy::PREVIEW_TOKEN_HEADER),
        token_header,
    );

    let guest_path = request.uri().path().strip_prefix('/').unwrap_or("");
    let proxy_path = if guest_path.is_empty() {
        format!(
            "/v1/sandboxes/{}/ports/{}/proxy",
            target.sandbox_id, target.port
        )
    } else {
        format!(
            "/v1/sandboxes/{}/ports/{}/proxy/{guest_path}",
            target.sandbox_id, target.port
        )
    };
    let uri = match request.uri().query() {
        Some(q) => format!("{proxy_path}?{q}"),
        None => proxy_path,
    };
    let parsed_uri: hyper::Uri = match uri.parse() {
        Ok(u) => u,
        Err(_) => return Some(Err(ApiError::bad_request("invalid preview path"))),
    };
    *request.uri_mut() = parsed_uri;

    let mut result =
        super::route::forward_host_port_proxy(fleet, &target.host_id, request, false).await;
    if let Ok(ref mut response) = result {
        sanitize_wildcard_response_cookies(response);
    }
    Some(result)
}

async fn handle_fleet_wildcard_bootstrap(
    request: &Request<Incoming>,
    fleet: &Arc<Fleet>,
    target: &crate::preview_policy::FleetWildcardTarget,
) -> ApiResult<Response<Body>> {
    let params = crate::http::query(request);
    let token = match request
        .headers()
        .get(crate::preview_policy::PREVIEW_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(tok) => tok.to_string(),
        None => crate::http::optional_param(&params, "token")
            .ok_or_else(|| ApiError::Status(403, "preview token is required".into()))?,
    };
    let max_age = verify_token_on_host(fleet, &token, target).await?;
    let cookie =
        crate::preview_policy::format_bootstrap_cookie(&token, max_age, fleet.preview_is_https())
            .ok_or_else(|| ApiError::Status(403, "preview token format is invalid".into()))?;
    let next = crate::http::optional_param(&params, "next");
    if request.method() == hyper::Method::POST && next.is_none() {
        return Response::builder()
            .status(200)
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .header(hyper::header::SET_COOKIE, cookie)
            .header(hyper::header::CACHE_CONTROL, "no-store")
            .header("referrer-policy", "no-referrer")
            .header("x-content-type-options", "nosniff")
            .body(crate::http::full(bytes::Bytes::from_static(
                b"{\"ok\":true}",
            )))
            .map_err(|error| ApiError::Status(500, error.to_string()));
    }
    let location = crate::preview_policy::safe_relative_redirect(next.as_deref());
    let status = if request.method() == hyper::Method::POST {
        303
    } else {
        302
    };
    Response::builder()
        .status(status)
        .header(hyper::header::LOCATION, location)
        .header(hyper::header::SET_COOKIE, cookie)
        .header(hyper::header::CACHE_CONTROL, "no-store")
        .header("referrer-policy", "no-referrer")
        .header("x-content-type-options", "nosniff")
        .body(crate::http::full(bytes::Bytes::new()))
        .map_err(|error| ApiError::Status(500, error.to_string()))
}

async fn handle_fleet_wildcard_query_handoff(
    path: &str,
    query: &str,
    token: &str,
    fleet: &Arc<Fleet>,
    target: &crate::preview_policy::FleetWildcardTarget,
) -> ApiResult<Response<Body>> {
    let max_age = verify_token_on_host(fleet, token, target).await?;
    let cookie =
        crate::preview_policy::format_bootstrap_cookie(token, max_age, fleet.preview_is_https())
            .ok_or_else(|| ApiError::Status(403, "preview token format is invalid".into()))?;
    let kept: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .filter(|(k, _)| k != crate::preview_policy::BOOTSTRAP_QUERY_TOKEN)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let raw_location = if kept.is_empty() {
        path.to_string()
    } else {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in &kept {
            ser.append_pair(k, v);
        }
        format!("{path}?{}", ser.finish())
    };
    let location = crate::preview_policy::safe_relative_redirect(Some(&raw_location));
    Response::builder()
        .status(302)
        .header(hyper::header::LOCATION, location)
        .header(hyper::header::SET_COOKIE, cookie)
        .header(hyper::header::CACHE_CONTROL, "no-store")
        .header("referrer-policy", "no-referrer")
        .header("x-content-type-options", "nosniff")
        .body(crate::http::full(bytes::Bytes::new()))
        .map_err(|error| ApiError::Status(500, error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::host_path;

    #[test]
    fn preview_paths_gain_the_host_after_the_prefix() {
        assert_eq!(
            host_path("h1", "/v1/preview/tok/app/?q=1").as_deref(),
            Some("/v1/preview/h1/tok/app/?q=1")
        );
        assert_eq!(host_path("h1", "/elsewhere"), None);
        assert_eq!(host_path("h1", "https://evil.example/v1/preview/x"), None);
    }
}
