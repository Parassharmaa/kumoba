mod cdp;
#[cfg(test)]
mod tests;

use crate::{
    catalog::Operation,
    http::{Body, json_response, optional_param, query, read_json},
    service::{ApiError, ApiResult, Service},
};
use hyper::{Method, Request, Response, body::Incoming};
use kumoba_protocol::desktop::CDP_PORT;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::timeout,
};

const START: &str = "Start kumoba desktop <id> --user kumoba then kumoba exec <id> --user kumoba -- kumoba-browse about:blank";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Open {
    url: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Navigate {
    url: String,
    tab_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Click {
    tab_id: Option<String>,
    /// One-based index from the latest snapshot. Omit when using selector.
    index: Option<u32>,
    /// CSS selector instead of index.
    selector: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Type {
    tab_id: Option<String>,
    /// One-based index from the latest snapshot. Omit when using selector.
    index: Option<u32>,
    /// CSS selector instead of index.
    selector: Option<String>,
    text: String,
    /// Replace existing text instead of appending.
    #[serde(default)]
    clear: bool,
    /// Submit the enclosing form.
    #[serde(default)]
    submit: bool,
}

#[derive(Deserialize, Serialize)]
struct Tab {
    #[serde(rename = "type", skip_serializing)]
    kind: String,
    id: String,
    title: String,
    url: String,
    #[serde(skip_deserializing)]
    active: bool,
}

fn tab_id(id: &str) -> ApiResult<&str> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(ApiError::bad_request("Invalid Chromium tab id"));
    }
    Ok(id)
}

fn address(raw: &str) -> ApiResult<String> {
    if raw.len() <= 8192
        && !raw.chars().any(char::is_control)
        && let Ok(url) = url::Url::parse(raw)
        && (matches!(url.scheme(), "http" | "https") || raw == "about:blank")
    {
        return Ok(url.into());
    }
    Err(ApiError::bad_request(
        "Use an HTTP or HTTPS URL or about:blank (up to 8192 bytes)",
    ))
}

enum Action {
    Tabs,
    Open(String),
    Activate(String),
    Close(String),
    Navigate(Navigate),
    Snapshot(Option<String>),
    Click(Click),
    Type(Type),
}

fn target(index: Option<u32>, selector: Option<String>) -> ApiResult<Value> {
    match (index, selector) {
        (Some(index @ 1..=150), None) => Ok(json!({"index":index})),
        (None, Some(selector)) if !selector.trim().is_empty() && selector.len() <= 4096 => {
            Ok(json!({"selector":selector}))
        }
        _ => Err(ApiError::bad_request(
            "Give exactly one snapshot index (1–150) or CSS selector (up to 4096 bytes)",
        )),
    }
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> ApiResult<T> {
    serde_json::from_slice(bytes)
        .map_err(|_| ApiError::Status(502, "Malformed Chromium target list".into()))
}

async fn bounded<S: AsyncRead + AsyncWrite + Unpin, F: Future<Output = ApiResult<S>>>(
    action: Action,
    dial: impl Fn() -> F,
) -> ApiResult<Value> {
    timeout(Duration::from_secs(20), run(action, dial))
        .await
        .map_err(|_| {
            ApiError::Status(504, "Chromium operation timed out after 20 seconds".into())
        })?
}

async fn run<S: AsyncRead + AsyncWrite + Unpin, F: Future<Output = ApiResult<S>>>(
    action: Action,
    dial: impl Fn() -> F,
) -> ApiResult<Value> {
    let (id, args) = match action {
        Action::Open(raw) => {
            let url = address(&raw)?;
            let encoded: String = url::form_urlencoded::byte_serialize(url.as_bytes()).collect();
            let mut tab: Tab = decode(
                &cdp::http(dial().await?, Method::PUT, &format!("/json/new?{encoded}")).await?,
            )?;
            tab_id(&tab.id)?;
            tab.active = true;
            return Ok(json!(tab));
        }
        Action::Activate(ref id) | Action::Close(ref id) => {
            let verb = if matches!(action, Action::Activate(_)) {
                "activate"
            } else {
                "close"
            };
            let path = format!("/json/{verb}/{}", tab_id(id)?);
            cdp::http(dial().await?, Method::GET, &path).await?;
            return Ok(json!({"ok":true}));
        }
        Action::Tabs => (None, Value::Null),
        Action::Navigate(n) => (n.tab_id, json!({"url":address(&n.url)?})),
        Action::Snapshot(id) => (id, json!({"snapshot":true})),
        Action::Click(c) => (c.tab_id, target(c.index, c.selector)?),
        Action::Type(t) => {
            if t.text.len() > 65536 {
                return Err(ApiError::bad_request("Text exceeds 65536 bytes"));
            }
            let mut args = target(t.index, t.selector)?;
            args["text"] = t.text.into();
            args["clear"] = t.clear.into();
            args["submit"] = t.submit.into();
            (t.tab_id, args)
        }
    };
    let id = if let Some(id) = id {
        tab_id(&id)?;
        id
    } else {
        let mut tabs: Vec<Tab> =
            decode(&cdp::http(dial().await?, Method::GET, "/json/list").await?)?;
        tabs.retain(|tab| tab.kind == "page");
        let first = tabs
            .first_mut()
            .ok_or_else(|| ApiError::Status(409, format!("No Chromium page. {START}")))?;
        first.active = true;
        if args.is_null() {
            return Ok(json!({"tabs":tabs}));
        }
        tab_id(&first.id)?.to_owned()
    };
    let mut page = cdp::Page::connect(dial().await?, &id).await?;
    let mut result = if let Some(url) = args["url"].as_str() {
        page.navigate(url).await?
    } else {
        page.evaluate(args).await?
    };
    result["tabId"] = id.into();
    Ok(result)
}

pub async fn handle(
    service: &Arc<Service>,
    id: &str,
    op: Operation,
    tab: Option<String>,
    request: Request<Incoming>,
) -> ApiResult<Response<Body>> {
    let action = match op {
        Operation::BrowserTabs => Action::Tabs,
        Operation::BrowserOpen => Action::Open(read_json::<Open>(request.into_body()).await?.url),
        Operation::BrowserClose => Action::Close(tab.unwrap_or_default()),
        Operation::BrowserActivate => Action::Activate(tab.unwrap_or_default()),
        Operation::BrowserNavigate => Action::Navigate(read_json(request.into_body()).await?),
        Operation::BrowserSnapshot => Action::Snapshot(optional_param(&query(&request), "tabId")),
        Operation::BrowserClick => Action::Click(read_json(request.into_body()).await?),
        Operation::BrowserType => Action::Type(read_json(request.into_body()).await?),
        _ => unreachable!(),
    };
    let (_guard, agent, _) = service.running_agent(id, None, false).await?;
    let value = bounded(action, || async {
        timeout(Duration::from_secs(4), agent.connect(CDP_PORT))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| ApiError::Coded {
                status: 503,
                code: "browser_unavailable",
                message: format!("Chromium CDP unavailable. {START}"),
            })
    })
    .await?;
    Ok(json_response(200, value))
}
