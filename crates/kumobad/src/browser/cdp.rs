use super::{ApiError, ApiResult, AsyncRead, AsyncWrite, Request, Value, json};
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{Method, client::conn::http1};
use hyper_util::rt::TokioIo;
use tokio_tungstenite::{
    WebSocketStream, client_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

const LIMIT: usize = 1024 * 1024;
const HOST: &str = "127.0.0.1:9222";

fn invalid(_: impl std::fmt::Display) -> ApiError {
    ApiError::Status(
        502,
        "Invalid, oversized or incomplete Chromium CDP response".into(),
    )
}

pub(super) async fn http<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    method: Method,
    path: &str,
) -> ApiResult<bytes::Bytes> {
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(invalid)?;
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("Host", HOST)
        .header("Connection", "close")
        .body(Empty::<bytes::Bytes>::new())
        .map_err(invalid)?;
    let response = async move {
        let response = sender.send_request(request).await.map_err(invalid)?;
        if !response.status().is_success() {
            return Err(ApiError::Status(
                409,
                format!(
                    "Chromium refused the tab operation ({}). Refresh browser tabs",
                    response.status()
                ),
            ));
        }
        Ok(Limited::new(response.into_body(), LIMIT)
            .collect()
            .await
            .map_err(invalid)?
            .to_bytes())
    };
    let (_, result) = tokio::join!(connection, response);
    result
}

pub(super) struct Page<S> {
    socket: WebSocketStream<S>,
    id: u32,
    early_loads: Vec<(String, String)>,
}

fn loaded(event: &Value) -> Option<(&str, &str)> {
    let params = &event["params"];
    if event["method"] != "Page.lifecycleEvent" || params["name"] != "load" {
        return None;
    }
    Some((params["frameId"].as_str()?, params["loaderId"].as_str()?))
}

impl<S: AsyncRead + AsyncWrite + Unpin> Page<S> {
    pub(super) async fn connect(stream: S, id: &str) -> ApiResult<Self> {
        let config = WebSocketConfig::default()
            .max_frame_size(Some(LIMIT))
            .max_message_size(Some(LIMIT));
        let (socket, _) = client_async_with_config(
            format!("ws://{HOST}/devtools/page/{id}"),
            stream,
            Some(config),
        )
        .await
        .map_err(|_| ApiError::Status(409, "Cannot attach to tab. Refresh browser tabs".into()))?;
        Ok(Self {
            socket,
            id: 0,
            early_loads: Vec::new(),
        })
    }

    async fn read(&mut self) -> ApiResult<Value> {
        while let Some(message) = self.socket.next().await {
            match message.map_err(invalid)? {
                Message::Text(text) => return serde_json::from_str(&text).map_err(invalid),
                Message::Ping(_) => self.socket.flush().await.map_err(invalid)?,
                Message::Pong(_) => (),
                Message::Close(_) => {
                    let _ = self.socket.flush().await;
                    break;
                }
                _ => break,
            }
        }
        Err(invalid("closed"))
    }

    async fn call(&mut self, method: &str, params: Value) -> ApiResult<Value> {
        self.id += 1;
        let request = json!({"id":self.id,"method":method,"params":params});
        self.socket
            .send(Message::text(request.to_string()))
            .await
            .map_err(invalid)?;
        loop {
            let mut response = self.read().await?;
            if response["id"] != self.id {
                if method == "Page.navigate"
                    && let Some((frame, loader)) = loaded(&response)
                {
                    if self.early_loads.len() >= 64 || frame.len() + loader.len() > 512 {
                        return Err(invalid("too many lifecycle events"));
                    }
                    self.early_loads.push((frame.into(), loader.into()));
                }
                continue;
            }
            if let Some(error) = response.get("error") {
                let reason = error["message"]
                    .as_str()
                    .unwrap_or("command failed")
                    .chars()
                    .take(256)
                    .collect::<String>();
                return Err(ApiError::Status(
                    409,
                    format!("Chromium {method}: {reason}"),
                ));
            }
            if !response["result"].is_object() {
                return Err(invalid("missing result"));
            }
            return Ok(response["result"].take());
        }
    }

    pub(super) async fn navigate(&mut self, url: &str) -> ApiResult<Value> {
        self.call("Page.enable", json!({})).await?;
        self.call("Page.setLifecycleEventsEnabled", json!({"enabled":true}))
            .await?;
        let result = self.call("Page.navigate", json!({"url":url})).await?;
        if let Some(error) = result["errorText"].as_str() {
            return Err(ApiError::Status(409, format!("Navigation failed: {error}")));
        }
        if result["isDownload"] == true {
            return Err(ApiError::Status(409, "URL started a download".into()));
        }
        let frame = result["frameId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| invalid("missing frame"))?;
        // Same-document navigation has no new loader or load event.
        if let Some(loader) = result.get("loaderId") {
            let loader = loader
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| invalid("invalid loader"))?;
            if !self
                .early_loads
                .iter()
                .any(|(f, l)| f == frame && l == loader)
            {
                while loaded(&self.read().await?) != Some((frame, loader)) {}
            }
        }
        Ok(json!({"ok":true}))
    }

    pub(super) async fn evaluate(&mut self, args: Value) -> ApiResult<Value> {
        let expression = format!("({})({args})", include_str!("dom.js"));
        let params = json!({
            "expression":expression,
            "returnByValue":true,
            "userGesture":args.get("snapshot").is_none(),
            "timeout":3000
        });
        let mut reply = self.call("Runtime.evaluate", params).await?;
        if reply.get("exceptionDetails").is_some() {
            return Err(ApiError::Status(
                409,
                "Could not inspect the document. Refresh browser snapshot".into(),
            ));
        }
        let value = reply["result"]["value"].take();
        if let Some(message) = value["error"].as_str() {
            return Err(ApiError::Status(409, message.chars().take(256).collect()));
        }
        if !value.is_object() {
            return Err(invalid("missing value"));
        }
        Ok(value)
    }
}
