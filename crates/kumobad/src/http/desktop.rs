use super::{Body, json_response, preview::read_head};
use crate::service::{ApiError, ApiResult, Service};
use hyper::Response;
use kumoba::{Command, Termination};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

pub(crate) const DESKTOP_HELPER: &str = "/usr/local/bin/kumoba-desktop";
const DESKTOP_VNC_PORT: u16 = 6080;
pub(super) const DESKTOP_STREAM_PORT: u16 = 6090;

pub(super) const STREAM_VIEW: (u16, &str) = (DESKTOP_STREAM_PORT, "stream");
pub(super) const VNC_VIEW: (u16, &str) = (DESKTOP_VNC_PORT, "vnc");

const VIEW_TOKENS_ENV: &str = "KUMOBA_DESKTOP_VIEW_TOKENS";

pub(super) fn helper_tokens(
    tokens: &crate::preview::ViewTokens,
) -> (&'static str, &'static str, String) {
    (
        VIEW_TOKENS_ENV,
        "stdin",
        format!("{}\n{}\n", tokens.control, tokens.watch),
    )
}

pub(super) fn offers_watch(view: (u16, &str), processes: &Value) -> bool {
    view == STREAM_VIEW && processes.get("watch").and_then(Value::as_bool) == Some(true)
}

const ENGINE_PATHS: [&str; 5] = ["", "index.html", "viewer.js", "view.js", "stream"];

pub(super) fn watch_may_ask(
    claims: &crate::preview::PreviewClaims,
    method: &hyper::Method,
    rest: &str,
) -> bool {
    (claims.host_view || claims.view)
        && method == hyper::Method::GET
        && ENGINE_PATHS.contains(&rest)
}

pub(super) fn forwarded_target(
    key: &crate::preview::PreviewKey,
    claims: &crate::preview::PreviewClaims,
    guest_stream: bool,
    rest: &str,
    query: Option<&str>,
) -> String {
    let engine = match claims.access {
        crate::preview::Access::Watch => claims.host_view || claims.view,
        crate::preview::Access::Control => claims.host_view || claims.view || guest_stream,
    };
    if !engine {
        return match query {
            Some(query) => format!("/{rest}?{query}"),
            None => format!("/{rest}"),
        };
    }
    let tokens = key.view_tokens(&claims.sandbox_id);
    format!(
        "/{rest}?{}",
        with_view_token(query, tokens.for_access(claims.access))
    )
}

pub(super) fn with_view_token(query: Option<&str>, token: &str) -> String {
    query
        .unwrap_or("")
        .split('&')
        .filter(|pair| !pair.is_empty() && !pair.starts_with("token="))
        .chain(std::iter::once(format!("token={token}").as_str()))
        .collect::<Vec<_>>()
        .join("&")
}

pub(super) fn grants_watch(head: &str) -> bool {
    head.split("\r\n").skip(1).any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("x-kumoba-access") && value.trim() == "watch"
        })
    })
}

pub(super) async fn grants_watching(mut engine: tokio::net::UnixStream, watch: &str) -> bool {
    use tokio::io::AsyncWriteExt;
    let probe = format!(
        "GET /?token={watch} HTTP/1.1\r\nhost: 127.0.0.1:{DESKTOP_STREAM_PORT}\r\nconnection: close\r\n\r\n"
    );
    let answer = tokio::time::timeout(Duration::from_secs(5), async {
        engine.write_all(probe.as_bytes()).await?;
        read_head(&mut engine).await
    })
    .await;
    answer
        .is_ok_and(|head| head.is_ok_and(|(head, _)| grants_watch(&String::from_utf8_lossy(&head))))
}

pub(super) fn desktop_view(
    requested: crate::model::DesktopViewer,
    processes: &Value,
) -> (u16, &'static str) {
    let running = processes.get("view").and_then(Value::as_bool) == Some(true);
    if requested == crate::model::DesktopViewer::Stream && running {
        STREAM_VIEW
    } else {
        VNC_VIEW
    }
}

async fn listening(agent: &kumoba::Agent, port: u16, limit: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if agent.connect(port).await.is_ok() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

pub(super) fn requested_size(
    width: Option<u16>,
    height: Option<u16>,
) -> ApiResult<Option<(u16, u16)>> {
    match (width, height) {
        (None, None) => Ok(None),
        (Some(width), Some(height)) if kumoba_protocol::desktop::valid_size(width, height) => {
            Ok(Some((width, height)))
        }
        (Some(_), Some(_)) => Err(ApiError::bad_request(kumoba_protocol::desktop::size_rule())),
        _ => Err(ApiError::bad_request(
            "give the desktop's width and height together",
        )),
    }
}

pub(super) struct DesktopLink<'a> {
    pub(super) view: (u16, &'a str),
    pub(super) host_view: bool,
    pub(super) watch: bool,
    pub(super) ttl_seconds: u32,
    pub(super) processes: &'a Value,
    pub(super) painted: Option<bool>,
    pub(super) size: Option<(u32, u32)>,
}

pub(super) fn link_expiry(ttl_seconds: u32) -> u64 {
    crate::service::now_ms() + u64::from(ttl_seconds.clamp(1, 3600)) * 1000
}

pub(super) fn desktop_link(service: &Service, id: &str, link: &DesktopLink<'_>) -> Response<Body> {
    let DesktopLink {
        view,
        host_view,
        watch,
        ttl_seconds,
        processes,
        painted,
        size,
    } = *link;
    let (port, name) = view;
    let exp_ms = link_expiry(ttl_seconds);
    let path = |access| {
        let token = service.preview_key.sign(&crate::preview::PreviewClaims {
            sandbox_id: id.to_string(),
            port,
            exp_ms,
            host_view,
            view: view == STREAM_VIEW,
            access,
        });
        format!("/v1/preview/{token}/")
    };
    let base = path(crate::preview::Access::Control);
    let viewer = if view == VNC_VIEW {
        format!(
            "{base}vnc.html?autoconnect=1&resize=remote&path={}",
            url::form_urlencoded::byte_serialize(base.trim_start_matches('/').as_bytes())
                .collect::<String>()
        )
    } else {
        base
    };
    let mut body = json!({
        "url": service.public_link(&viewer),
        "path": viewer,
        "expiresAtMs": exp_ms,
        "processes": processes,
        "viewer": name,
    });
    if let Some(painted) = painted {
        body["painted"] = json!(painted);
        if !painted {
            body["warning"] = json!(format!(
                "the desktop did not draw within {} s; take a screenshot to see whether it is still starting",
                crate::desktop::PAINT_LIMIT.as_secs()
            ));
        }
    }
    if let Some((width, height)) = size {
        body["width"] = json!(width);
        body["height"] = json!(height);
    }
    if watch && view == STREAM_VIEW {
        let watch = path(crate::preview::Access::Watch);
        body["watchUrl"] = json!(service.public_link(&watch));
        body["watchPath"] = json!(watch);
    }
    json_response(200, body)
}

async fn live_view_desktop(
    service: &Service,
    id: &str,
    live: &std::path::Path,
    requested: Option<(u16, u16)>,
    ttl_seconds: u32,
) -> ApiResult<Response<Body>> {
    if requested.is_some() {
        return Err(ApiError::bad_request(
            "this sandbox runs macOS, whose screen size is fixed by its image; leave out width and height",
        ));
    }
    let tokens = service.preview_key.view_tokens(id);
    let watch = match tokio::net::UnixStream::connect(live).await {
        Ok(engine) => grants_watching(engine, &tokens.watch).await,
        Err(_) => false,
    };
    Ok(desktop_link(
        service,
        id,
        &DesktopLink {
            view: STREAM_VIEW,
            host_view: true,
            watch,
            ttl_seconds,
            processes: &json!({"view": true}),
            painted: None,
            size: None,
        },
    ))
}

pub(super) async fn desktop(
    service: &Arc<Service>,
    id: String,
    body: crate::model::DesktopRequest,
) -> ApiResult<Response<Body>> {
    let requested = requested_size(body.width, body.height)?;
    if let Some((_operation, live)) = service.live_view(&id).await? {
        return live_view_desktop(service, &id, &live, requested, body.ttl_seconds).await;
    }
    let entry = service.entry(&id).await?;
    let mut observation = entry.desktop.lock().await;
    *observation = None;
    let mut command = Command::new(DESKTOP_HELPER)
        .arg("start")
        .timeout(Duration::from_secs(90))
        .output_limit(64 * 1024);
    if body.viewer == crate::model::DesktopViewer::Stream {
        let (name, value, input) = helper_tokens(&service.preview_key.view_tokens(&id));
        command = command.env(name, value).stdin(input);
    }
    if let Some((width, height)) = requested {
        command = command
            .env("KUMOBA_DESKTOP_WIDTH", width.to_string())
            .env("KUMOBA_DESKTOP_HEIGHT", height.to_string());
    }
    if let Some(user) = body.user {
        command = command.user(user);
    }
    let (_operation, agent, command) = service.running_agent(&id, Some(command), false).await?;
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let no_desktop = |detail: String| {
        ApiError::Status(
            422,
            format!("the desktop did not start; this image may not include one ({detail})"),
        )
    };
    let summary = agent
        .exec_streamed(command.expect("prepared command"), &mut stdout, &mut stderr)
        .await
        .map_err(|error| no_desktop(error.to_string()))?;
    if !matches!(summary.termination, Termination::Exited(0)) {
        let detail = String::from_utf8_lossy(if stderr.is_empty() { &stdout } else { &stderr })
            .trim()
            .to_string();
        return Err(no_desktop(detail));
    }
    let processes = String::from_utf8_lossy(&stdout)
        .lines()
        .last()
        .and_then(|line| serde_json::from_str::<Value>(line).ok())
        .unwrap_or(Value::Null);
    let mut view = desktop_view(body.viewer, &processes);
    if view == STREAM_VIEW && !listening(&agent, view.0, Duration::from_secs(10)).await {
        view = VNC_VIEW;
    }
    let (port, name) = view;
    if !listening(&agent, port, Duration::from_secs(30)).await {
        return Err(no_desktop(format!(
            "the {name} live view did not start listening"
        )));
    }
    let size = crate::desktop::size(service, &id).await;
    if let Some((wanted_width, wanted_height)) = requested {
        let Some((width, height)) = size else {
            return Err(no_desktop(format!(
                "its screen size could not be read to check that it is {wanted_width}x{wanted_height}"
            )));
        };
        if (width, height) != (u32::from(wanted_width), u32::from(wanted_height)) {
            return Err(ApiError::Reasoned {
                status: 409,
                reason: "desktop_size",
                message: format!(
                    "the desktop is running at {width}x{height}, not the {wanted_width}x{wanted_height} asked for; a running desktop keeps its size, so stop and start the sandbox, then start the desktop again"
                ),
            });
        }
    }
    let painted = crate::desktop::painted(service, &id).await;
    Ok(desktop_link(
        service,
        &id,
        &DesktopLink {
            view,
            host_view: false,
            watch: offers_watch(view, &processes),
            ttl_seconds: body.ttl_seconds,
            processes: &processes,
            painted: Some(painted),
            size,
        },
    ))
}
