use crate::{
    Ended, Screenshot, args,
    client::{self, Connection, Failure},
    errors::{self, Context},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use kumoba_protocol::image::ImageFormat;
use serde_json::{Map, Value, json, value::RawValue};
use std::{
    collections::HashMap,
    ffi::OsString,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

const MODERN: [&str; 1] = ["2026-07-28"];
const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const TTL_MS: u64 = 60_000;
const TEXT_LIMIT: usize = 96 << 10;
const IMAGE_LIMIT: usize = 3 << 20;
const READ_LIMIT: usize = 16 << 20;
const GRACE: Duration = Duration::from_secs(2);
const CONTENT_DESCRIPTION: &str = "File content, as UTF-8 text";
const MORE_ELEMENTS: &str = "more elements than were listed; raise limit or maxDepth";

pub const INSTRUCTIONS: &str = "Each tool is one command of the kumobad daemon this server talks to, with the name and arguments the kumoba CLI gives it. A sandbox is a microVM that keeps its disk until it is deleted: create one, pass its id to the tools that act inside it, and delete it when you are done. A failed call returns `kumoba: <message> [<code>]` and a hint naming the next step.";

pub const HELP: &str = "\
kumoba mcp: serve the daemon's commands to an MCP client as tools, over stdio

Usage
  kumoba mcp

Each command kumobad serves becomes a tool with the same name and arguments, except the
interactive shell and the commands that move whole archives. exec and run return the exit
code, stdout and stderr as JSON, and screenshot returns the screen as an image. The
server finds kumobad as the CLI does, through KUMOBA_URL, KUMOBA_TOKEN or KUMOBA_TOKEN_FILE
and KUMOBA_HOME, and tools that act inside one sandbox use KUMOBA_SANDBOX when the id is
left out. It reads JSON-RPC from stdin, writes only protocol messages to stdout, and stops
when stdin closes. Set it up in a client with `claude mcp add kumoba -- kumoba mcp` or see
https://kumoba.dev/guide/mcp.";

pub type Lookup = Arc<dyn Fn(&str) -> Option<OsString> + Send + Sync>;

pub struct Server {
    lookup: Lookup,
    user_home: fn() -> Option<PathBuf>,
    catalog: Mutex<Option<Arc<Value>>>,
}

struct Rpc {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl Rpc {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn invalid_request() -> Self {
        Self::new(-32600, "Invalid Request")
    }

    fn failed(failure: &Failure, context: &Context) -> Self {
        let hint = hint(failure, context);
        let data = serde_json::from_str::<Value>(&errors::json(failure, hint.as_deref()))
            .map(|value| value["error"].clone())
            .ok();
        Self {
            code: -32603,
            message: errors::plain(failure, hint.as_deref())
                .trim_end()
                .to_string(),
            data,
        }
    }
}

fn hint(failure: &Failure, context: &Context) -> Option<String> {
    let hint = errors::hint(failure, context)?;
    Some(match &context.command {
        Some(command) => hint.replace(
            &format!("`kumoba {command} --help` shows the arguments"),
            &format!("the {command} tool's input schema lists its arguments"),
        ),
        None => hint,
    })
}

fn error_reply(id: Value, rpc: Rpc) -> Value {
    let mut error = json!({"code": rpc.code, "message": rpc.message});
    if let Some(data) = rpc.data {
        error["data"] = data;
    }
    json!({"jsonrpc": "2.0", "id": id, "error": error})
}

fn parse_error() -> String {
    line(
        &error_reply(Value::Null, Rpc::new(-32700, "Parse error")),
        None,
    )
}

fn supported() -> Vec<&'static str> {
    MODERN.iter().chain(LEGACY.iter()).copied().collect()
}

fn server_info() -> Value {
    json!({
        "name": "kumoba",
        "title": "kumoba",
        "version": errors::VERSION,
        "description": "Fast sandboxes for AI agents: run code, files and a desktop in microVMs",
        "websiteUrl": "https://kumoba.dev",
    })
}

fn capabilities() -> Value {
    json!({"tools": {"listChanged": false}})
}

fn era(params: &Value) -> Result<bool, Rpc> {
    let Some(meta) = params.get("_meta").and_then(Value::as_object) else {
        return Ok(false);
    };
    let Some(version) = meta.get(PROTOCOL_VERSION) else {
        return Ok(false);
    };
    if !version
        .as_str()
        .is_some_and(|version| MODERN.contains(&version))
    {
        let requested = version
            .as_str()
            .map_or_else(|| version.to_string(), str::to_string);
        return Err(Rpc {
            data: Some(json!({"supported": supported(), "requested": requested})),
            ..Rpc::new(-32022, "Unsupported protocol version")
        });
    }
    if !meta.get(CLIENT_CAPABILITIES).is_some_and(Value::is_object) {
        return Err(Rpc::new(
            -32602,
            format!("_meta needs {CLIENT_CAPABILITIES}"),
        ));
    }
    Ok(true)
}

pub fn offered(spec: &Value) -> bool {
    spec["output"] != "terminal" && spec["mcp"] != false
}

fn description(spec: &Value, sandbox: Option<&str>) -> String {
    let returns = match (spec["output"].as_str(), spec["render"].as_str()) {
        (Some("bytes"), Some("image")) => {
            " Returns the screen as a PNG image, or a JPEG when asked or when the PNG is over 3 MiB, with its width and height."
        }
        (_, Some("elements")) => {
            " Returns one line per element: its role, its name and the point to click."
        }
        (Some("events"), _) => " Returns the exit code, stdout and stderr as JSON.",
        (Some("bytes"), _) => {
            " Returns the content as text, or as JSON with base64 data when it is not text."
        }
        _ => "",
    };
    let defaulted = match sandbox {
        Some(id) if args::plain(id) => format!(" Leave out id to act on sandbox {id}."),
        Some(_) => " Leave out id to act on the sandbox KUMOBA_SANDBOX names.".to_string(),
        None => String::new(),
    };
    format!(
        "{}.{returns}{defaulted}",
        spec["summary"].as_str().unwrap_or("")
    )
}

fn tool(spec: &Value, sandbox: Option<&str>) -> Value {
    let command = args::Command::new(spec);
    let sandbox = sandbox.filter(|_| command.takes_default_sandbox());
    let mut schema = spec["inputSchema"].clone();
    if let Some(field) = command.bytes_field {
        schema["properties"][field]["description"] = CONTENT_DESCRIPTION.into();
    }
    if sandbox.is_some()
        && let Some(required) = schema["required"].as_array_mut()
    {
        required.retain(|name| name != "id");
    }
    json!({
        "name": spec["name"],
        "description": description(spec, sandbox),
        "inputSchema": schema,
        "annotations": {"readOnlyHint": spec["method"] == "GET"},
    })
}

pub fn tools(catalog: &Value, sandbox: Option<&str>) -> Vec<Value> {
    catalog["commands"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|spec| offered(spec))
        .map(|spec| tool(spec, sandbox))
        .collect()
}

fn text(text: impl Into<String>) -> Value {
    json!({"type": "text", "text": text.into()})
}

pub fn json_text(value: &Value) -> String {
    value
        .to_string()
        .chars()
        .map(|each| {
            if ('\u{7f}'..='\u{9f}').contains(&each) {
                format!("\\u{:04x}", u32::from(each))
            } else {
                each.to_string()
            }
        })
        .collect()
}

fn complete_prefix(bytes: &[u8]) -> &[u8] {
    match std::str::from_utf8(bytes) {
        Err(error) if error.error_len().is_none() => &bytes[..error.valid_up_to()],
        _ => bytes,
    }
}

fn complete_suffix(bytes: &[u8]) -> &[u8] {
    let skip = bytes
        .iter()
        .take(3)
        .take_while(|byte| **byte & 0xc0 == 0x80)
        .count();
    &bytes[skip..]
}

fn printable(text: &str) -> bool {
    !text
        .chars()
        .any(|each| each.is_control() && !matches!(each, '\n' | '\r' | '\t'))
}

struct Capture {
    half: usize,
    head: Vec<u8>,
    tail: Vec<u8>,
    cut: usize,
}

impl Capture {
    fn new(limit: usize) -> Self {
        Self {
            half: limit / 2,
            head: Vec::new(),
            tail: Vec::new(),
            cut: 0,
        }
    }

    fn push(&mut self, data: &[u8]) {
        let room = self.half.saturating_sub(self.head.len()).min(data.len());
        self.head.extend_from_slice(&data[..room]);
        self.tail.extend_from_slice(&data[room..]);
        if self.tail.len() > 2 * self.half {
            self.trim();
        }
    }

    fn trim(&mut self) {
        let extra = self.tail.len().saturating_sub(self.half);
        self.tail.drain(..extra);
        self.cut += extra;
    }

    fn total(&self) -> usize {
        self.head.len() + self.tail.len() + self.cut
    }

    fn pieces(&mut self) -> (&[u8], &[u8], usize) {
        self.trim();
        if self.cut == 0 {
            return (&self.head, &self.tail, 0);
        }
        let head = complete_prefix(&self.head);
        let tail = complete_suffix(&self.tail);
        let cut = self.cut + (self.head.len() - head.len()) + (self.tail.len() - tail.len());
        (head, tail, cut)
    }

    fn readable(&mut self) -> bool {
        let (head, tail, cut) = self.pieces();
        if cut == 0 {
            let whole = [head, tail].concat();
            return std::str::from_utf8(&whole).is_ok_and(printable);
        }
        [head, tail]
            .iter()
            .all(|piece| std::str::from_utf8(piece).is_ok_and(printable))
    }

    fn text(&mut self, note: impl Fn(usize) -> String) -> String {
        let (head, tail, cut) = self.pieces();
        if cut == 0 {
            return String::from_utf8_lossy(&[head, tail].concat()).into_owned();
        }
        format!(
            "{}{}{}",
            String::from_utf8_lossy(head),
            note(cut),
            String::from_utf8_lossy(tail)
        )
    }
}

impl std::io::Write for Capture {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.push(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn output_note(cut: usize) -> String {
    format!(
        "\n... {cut} bytes cut; write the output to a file in the sandbox and read the part you need ...\n"
    )
}

fn file_note(cut: usize) -> String {
    format!(
        "\n... {cut} bytes cut; read-file returns the first and last {} KiB, so read the rest with exec, such as with sed, head or tail ...\n",
        TEXT_LIMIT >> 11
    )
}

fn reply_note(cut: usize) -> String {
    format!(
        "\n... {cut} bytes cut; ask for less with the tool's arguments, such as limit or a filter ...\n"
    )
}

async fn events(response: hyper::Response<hyper::body::Incoming>) -> Result<Vec<Value>, Failure> {
    let mut stdout = Capture::new(TEXT_LIMIT / 2);
    let mut stderr = Capture::new(TEXT_LIMIT / 2);
    let ended = crate::events(response, |is_stdout, data| {
        if is_stdout {
            stdout.push(data);
        } else {
            stderr.push(data);
        }
        true
    })
    .await?;
    let mut reply = Map::new();
    match ended {
        Ended::Exited(code) => {
            reply.insert("exitCode".into(), code.into());
        }
        Ended::TimedOut | Ended::CutOff => {
            reply.insert("timedOut".into(), true.into());
        }
    }
    reply.insert("stdout".into(), stdout.text(output_note).into());
    reply.insert("stderr".into(), stderr.text(output_note).into());
    Ok(vec![text(json_text(&Value::Object(reply)))])
}

fn file_content(mut capture: Capture) -> Vec<Value> {
    if capture.readable() {
        return vec![text(capture.text(file_note))];
    }
    let total = capture.total();
    let mut content = vec![text(json_text(
        &json!({"base64": STANDARD.encode(&capture.head), "bytes": total}),
    ))];
    if total > capture.head.len() {
        content.push(text(format!(
            "base64 holds the first {} of {total} bytes; read the rest with exec, such as with dd and base64",
            capture.head.len()
        )));
    }
    content
}

async fn file(response: hyper::Response<hyper::body::Incoming>) -> Result<Vec<Value>, Failure> {
    let mut capture = Capture::new(TEXT_LIMIT);
    match client::copy_body(response, &mut capture).await {
        Ok(()) | Err(client::CopyError::Write(_)) => Ok(file_content(capture)),
        Err(client::CopyError::Read(failure)) => Err(failure),
    }
}

const JPEG_QUALITIES: [u8; 3] = [80, 55, 30];

fn jpeg_path(path: &str, quality: u8) -> String {
    let (route, query) = path.split_once('?').unwrap_or((path, ""));
    let mut pairs: Vec<String> = query
        .split('&')
        .filter(|pair| !pair.is_empty() && !pair.starts_with("settle="))
        .map(str::to_string)
        .collect();
    pairs.push(format!("format=jpeg&quality={quality}"));
    format!("{route}?{}", pairs.join("&"))
}

async fn screenshot_content<F, Fut>(
    first: Screenshot,
    may_retry: bool,
    mut again: F,
) -> Result<Vec<Value>, Failure>
where
    F: FnMut(u8) -> Fut,
    Fut: Future<Output = Result<Screenshot, Failure>>,
{
    let mut shot = first;
    let mut note = None;
    if may_retry && shot.format == ImageFormat::Png && shot.bytes.len() > IMAGE_LIMIT {
        let png_bytes = shot.bytes.len();
        for quality in JPEG_QUALITIES {
            shot = again(quality).await?;
            note = Some(format!(
                "the PNG was {png_bytes} bytes, more than the {} MiB a tool result carries, so this is a JPEG at quality {quality}",
                IMAGE_LIMIT >> 20
            ));
            if shot.bytes.len() <= IMAGE_LIMIT {
                break;
            }
        }
    }
    image_content(&shot, note.as_deref())
}

fn image_content(shot: &Screenshot, note: Option<&str>) -> Result<Vec<Value>, Failure> {
    if shot.bytes.len() > IMAGE_LIMIT {
        return Err(Failure::new(
            1,
            "cli_error",
            format!(
                "the screenshot is {} bytes, more than the {} MiB a tool result carries; ask for format jpeg with a lower quality, or save it from a shell with `kumoba screenshot -o FILE`",
                shot.bytes.len(),
                IMAGE_LIMIT >> 20
            ),
        ));
    }
    let mut details = json!({
        "width": shot.width,
        "height": shot.height,
        "bytes": shot.bytes.len(),
        "format": shot.format.name(),
    });
    if let Some(note) = note {
        details["note"] = json!(note);
    }
    Ok(vec![
        json!({"type": "image", "data": STANDARD.encode(&shot.bytes), "mimeType": shot.format.mime()}),
        text(details.to_string()),
    ])
}

fn elements(value: &Value) -> Vec<Value> {
    let elements = value["elements"].as_array().map_or(&[][..], Vec::as_slice);
    let mut lines: Vec<String> = elements.iter().map(crate::element_line).collect();
    if elements.is_empty() {
        lines.push(crate::NO_ELEMENTS.into());
    }
    if value["truncated"] == true {
        lines.push(MORE_ELEMENTS.into());
    }
    vec![text(lines.join("\n"))]
}

fn json_content(value: &Value) -> Vec<Value> {
    let mut capture = Capture::new(TEXT_LIMIT);
    capture.push(json_text(value).as_bytes());
    let mut content = vec![text(capture.text(reply_note))];
    if let Some(note) = crate::owed_note(value) {
        content.push(text(note.replace("--cursor", "cursor")));
    }
    content
}

fn missing(
    command: &args::Command<'_>,
    parsed: &args::Parsed,
    sandbox: Option<&str>,
) -> Result<(), Failure> {
    let missing = command.missing(parsed);
    if missing.is_empty() {
        return Ok(());
    }
    let suggestion = (sandbox.is_none()
        && command.takes_default_sandbox()
        && missing.iter().any(|name| name == "id"))
    .then(|| "pass id, or set KUMOBA_SANDBOX in the server's environment;".to_string());
    Err(Failure::usage(format!("missing {}", missing.join(", "))).suggest(suggestion))
}

#[derive(serde::Deserialize)]
struct Envelope<'a> {
    #[serde(borrow, default)]
    id: Option<&'a RawValue>,
}

#[derive(serde::Serialize)]
struct Line<'a> {
    jsonrpc: &'a str,
    id: &'a RawValue,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

fn line(reply: &Value, raw_id: Option<&RawValue>) -> String {
    let mut rest = reply.as_object().cloned().unwrap_or_default();
    rest.remove("jsonrpc");
    let id = rest.remove("id").unwrap_or(Value::Null);
    let shown = serde_json::value::to_raw_value(&id).expect("json id");
    let id = match raw_id {
        Some(raw) if !id.is_null() => raw,
        _ => &shown,
    };
    serde_json::to_string(&Line {
        jsonrpc: "2.0",
        id,
        rest,
    })
    .expect("json reply")
}

impl Server {
    pub fn new(lookup: Lookup, user_home: fn() -> Option<PathBuf>) -> Self {
        Self {
            lookup,
            user_home,
            catalog: Mutex::new(None),
        }
    }

    fn sandbox(&self) -> Option<String> {
        (self.lookup)(crate::SANDBOX_VARIABLE)
            .and_then(|value| value.into_string().ok())
            .filter(|id| !id.is_empty())
    }

    fn connect(&self, context: &mut Context) -> Result<Connection, Failure> {
        let connection = Connection::from_lookup(|name| (self.lookup)(name), self.user_home)?;
        context.token_source = Some(connection.token_source.clone());
        Ok(connection)
    }

    async fn refresh(&self, connection: &Connection) -> Result<Arc<Value>, Failure> {
        let catalog = Arc::new(crate::catalog(connection).await?);
        *self.catalog.lock().expect("catalog lock") = Some(catalog.clone());
        Ok(catalog)
    }

    async fn catalog_with(
        &self,
        connection: &Connection,
        name: &str,
    ) -> Result<Arc<Value>, Failure> {
        let cached = self.catalog.lock().expect("catalog lock").clone();
        match cached {
            Some(catalog) if crate::find(&catalog, name).is_some() => Ok(catalog),
            _ => self.refresh(connection).await,
        }
    }

    pub async fn answer(&self, text: &str) -> Option<String> {
        let Ok(raw) = serde_json::from_str::<&RawValue>(text) else {
            return Some(parse_error());
        };
        if !raw.get().starts_with('[') {
            return self.answer_one(raw).await;
        }
        let items: Vec<&RawValue> = serde_json::from_str(raw.get()).expect("a JSON array");
        if items.is_empty() {
            return Some(line(
                &error_reply(Value::Null, Rpc::invalid_request()),
                None,
            ));
        }
        let mut replies = Vec::new();
        for item in items {
            replies.extend(self.answer_one(item).await);
        }
        (!replies.is_empty()).then(|| format!("[{}]", replies.join(",")))
    }

    async fn answer_one(&self, raw: &RawValue) -> Option<String> {
        let message: Value = serde_json::from_str(raw.get()).expect("valid JSON");
        let raw_id = serde_json::from_str::<Envelope<'_>>(raw.get())
            .ok()
            .and_then(|envelope| envelope.id);
        let reply = self.respond(message).await?;
        Some(line(&reply, raw_id))
    }

    async fn respond(&self, message: Value) -> Option<Value> {
        let Value::Object(request) = message else {
            return Some(error_reply(Value::Null, Rpc::invalid_request()));
        };
        let method = request.get("method").and_then(Value::as_str);
        let id = request.get("id")?;
        if method.is_none() && (request.contains_key("result") || request.contains_key("error")) {
            return None;
        }
        let id = match id {
            Value::String(_) | Value::Number(_) => id.clone(),
            _ => return Some(error_reply(Value::Null, Rpc::invalid_request())),
        };
        let (Some(method), Some("2.0")) = (method, request.get("jsonrpc").and_then(Value::as_str))
        else {
            return Some(error_reply(id, Rpc::invalid_request()));
        };
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        if !params.is_object() {
            return Some(error_reply(
                id,
                Rpc::new(-32602, "params must be an object"),
            ));
        }
        let modern = match era(&params) {
            Ok(modern) => modern || method == "server/discover",
            Err(rpc) => return Some(error_reply(id, rpc)),
        };
        let result = match method {
            "initialize" => Ok(initialize(&params)),
            "ping" => Ok(json!({})),
            "server/discover" => Ok(json!({
                "supportedVersions": supported(),
                "capabilities": capabilities(),
                "instructions": INSTRUCTIONS,
                "ttlMs": TTL_MS,
                "cacheScope": "public",
            })),
            "tools/list" => self.list(&params, modern).await,
            "tools/call" => self.call(&params).await,
            _ => Err(Rpc::new(-32601, "Method not found")),
        };
        Some(match result {
            Ok(mut result) => {
                if modern {
                    result["resultType"] = "complete".into();
                    result["_meta"] = json!({SERVER_INFO: server_info()});
                }
                json!({"jsonrpc": "2.0", "id": id, "result": result})
            }
            Err(rpc) => error_reply(id, rpc),
        })
    }

    async fn list(&self, params: &Value, modern: bool) -> Result<Value, Rpc> {
        if params.get("cursor").is_some_and(|cursor| !cursor.is_null()) {
            return Err(Rpc::new(-32602, "Invalid cursor"));
        }
        let mut context = Context::default();
        let catalog = match self.connect(&mut context) {
            Ok(connection) => self.refresh(&connection).await,
            Err(failure) => Err(failure),
        }
        .map_err(|failure| Rpc::failed(&failure, &context))?;
        let mut result = json!({"tools": tools(&catalog, self.sandbox().as_deref())});
        if modern {
            result["ttlMs"] = TTL_MS.into();
            result["cacheScope"] = "private".into();
        }
        Ok(result)
    }

    async fn call(&self, params: &Value) -> Result<Value, Rpc> {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Err(Rpc::new(-32602, "tools/call needs the tool's name"));
        };
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(arguments)) => arguments.clone(),
            Some(_) => return Err(Rpc::new(-32602, "arguments must be an object")),
        };
        let mut context = Context::default();
        match self.run(name, arguments, &mut context).await {
            Ok(Some(content)) => Ok(json!({"content": content})),
            Ok(None) if args::plain(name) => Err(Rpc::new(-32602, format!("Unknown tool: {name}"))),
            Ok(None) => Err(Rpc::new(-32602, "Unknown tool")),
            Err(failure) => {
                let hint = hint(&failure, &context);
                Ok(json!({
                    "content": [text(errors::plain(&failure, hint.as_deref()).trim_end())],
                    "isError": true,
                }))
            }
        }
    }

    async fn run(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        context: &mut Context,
    ) -> Result<Option<Vec<Value>>, Failure> {
        let connection = self.connect(context)?;
        let catalog = self.catalog_with(&connection, name).await?;
        let Some(spec) = crate::find(&catalog, name).filter(|spec| offered(spec)) else {
            return Ok(None);
        };
        context.command = Some(name.to_string());
        let sandbox = self.sandbox();
        let command = args::Command::new(spec);
        let mut parsed = command
            .parse_object(arguments, sandbox.as_deref())
            .map_err(|mistake| Failure::usage(mistake.message).suggest(mistake.suggestion))?;
        context.id = parsed
            .values
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string);
        context.id_from_env = parsed.defaulted_id;
        missing(&command, &parsed, sandbox.as_deref())?;
        let prepared = crate::prepare(spec, &mut parsed);
        let method = spec["method"].as_str().unwrap_or("GET");
        let response = connection
            .send(method, &prepared.path, prepared.payload)
            .await?;
        let content = match (spec["output"].as_str(), spec["render"].as_str()) {
            (Some("events"), _) => events(response).await?,
            (Some("bytes"), Some("image")) => {
                let may_retry =
                    spec["in"]["format"] == "query" && !parsed.values.contains_key("format");
                let path = prepared.path.clone();
                let connection = &connection;
                screenshot_content(crate::read_image(response).await?, may_retry, |quality| {
                    let retry = jpeg_path(&path, quality);
                    async move { crate::read_image(connection.send("GET", &retry, None).await?).await }
                })
                .await?
            }
            (Some("bytes"), _) => file(response).await?,
            (_, render) => {
                let value = crate::read_json(response, method, READ_LIMIT).await?;
                if render == Some("elements") {
                    elements(&value)
                } else {
                    json_content(&value)
                }
            }
        };
        Ok(Some(content))
    }
}

fn initialize(params: &Value) -> Value {
    let version = params["protocolVersion"]
        .as_str()
        .and_then(|requested| LEGACY.iter().find(|known| **known == requested))
        .unwrap_or(&LEGACY[0]);
    json!({
        "protocolVersion": version,
        "capabilities": capabilities(),
        "serverInfo": server_info(),
        "instructions": INSTRUCTIONS,
    })
}

fn request_key(message: &Value) -> Option<String> {
    message
        .get("id")
        .filter(|_| message.get("method").is_some())
        .map(Value::to_string)
}

fn cancelled(message: &Value) -> Option<String> {
    (message["method"] == "notifications/cancelled" && message.get("id").is_none())
        .then(|| message["params"].get("requestId").map(Value::to_string))
        .flatten()
}

type Running = HashMap<String, (u64, tokio::task::AbortHandle)>;

fn write(writer: &Mutex<impl std::io::Write>, reply: &str) {
    let mut writer = writer.lock().expect("writer lock");
    if writer
        .write_all(reply.as_bytes())
        .and_then(|()| writer.write_all(b"\n"))
        .and_then(|()| writer.flush())
        .is_err()
    {
        std::process::exit(0);
    }
}

pub async fn serve(
    server: Arc<Server>,
    mut reader: impl tokio::io::AsyncBufRead + Unpin,
    writer: impl std::io::Write + Send + 'static,
) {
    use tokio::io::AsyncBufReadExt;
    let writer = Arc::new(Mutex::new(writer));
    let running = Arc::new(Mutex::new(Running::new()));
    let mut tasks = tokio::task::JoinSet::new();
    let mut buffer = Vec::new();
    for serial in 0u64.. {
        buffer.clear();
        if !matches!(reader.read_until(b'\n', &mut buffer).await, Ok(read) if read > 0) {
            break;
        }
        let text = String::from_utf8_lossy(&buffer);
        let text = text.trim_end_matches(['\n', '\r']);
        if text.trim().is_empty() {
            continue;
        }
        let parsed = serde_json::from_str::<Value>(text).ok();
        if let Some(id) = parsed.as_ref().and_then(cancelled) {
            if let Some((_, task)) = running.lock().expect("running lock").remove(&id) {
                task.abort();
            }
            continue;
        }
        let key = parsed.as_ref().and_then(request_key);
        let (server, writer, running_of_task, key_of_task, text) = (
            server.clone(),
            writer.clone(),
            running.clone(),
            key.clone(),
            text.to_string(),
        );
        let task = tasks.spawn(async move {
            let reply = server.answer(&text).await;
            if let Some(key) = key_of_task {
                let mut running = running_of_task.lock().expect("running lock");
                if running.get(&key).is_some_and(|(owner, _)| *owner == serial) {
                    running.remove(&key);
                }
            }
            if let Some(reply) = reply {
                write(&writer, &reply);
            }
        });
        if let Some(key) = key {
            running
                .lock()
                .expect("running lock")
                .insert(key, (serial, task));
        }
        while tasks.try_join_next().is_some() {}
    }
    let _ = tokio::time::timeout(GRACE, async { while tasks.join_next().await.is_some() {} }).await;
    tasks.abort_all();
}

pub async fn main(tokens: &[String]) -> i32 {
    if tokens
        .iter()
        .any(|token| token == "--help" || token == "-h")
    {
        crate::emit(HELP);
        return 0;
    }
    if !tokens.is_empty() {
        let failure = Failure::usage("mcp takes no arguments")
            .suggest(Some("run `kumoba mcp` alone;".to_string()));
        let context = Context {
            command: Some("mcp".into()),
            ..Context::default()
        };
        eprint!("{}", crate::report(&failure, &context, false));
        return failure.exit_code();
    }
    let server = Arc::new(Server::new(
        Arc::new(|name| std::env::var_os(name)),
        std::env::home_dir,
    ));
    serve(
        server,
        tokio::io::BufReader::new(tokio::io::stdin()),
        std::io::stdout(),
    )
    .await;
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::{BodyExt, Full};
    use hyper::body::Bytes;

    fn fixture(name: &str) -> Value {
        let path = fixtures().join(name);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        serde_json::from_str(&text).unwrap()
    }

    fn fixtures() -> PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/typescript/test/fixtures")
    }

    type Sent = Arc<Mutex<Vec<Value>>>;

    async fn fake_daemon(case: Value) -> (u16, Sent) {
        let mut catalog = fixture("commands.json");
        catalog["version"] = "fake".into();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let sent = Sent::default();
        let seen = sent.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (case, catalog, seen) = (case.clone(), catalog.clone(), seen.clone());
                let service = hyper::service::service_fn(
                    move |request: hyper::Request<hyper::body::Incoming>| {
                        let (case, catalog, seen) = (case.clone(), catalog.clone(), seen.clone());
                        async move {
                            let method = request.method().to_string();
                            let path = request
                                .uri()
                                .path_and_query()
                                .map(ToString::to_string)
                                .unwrap_or_default();
                            let json = request
                                .headers()
                                .get("content-type")
                                .is_some_and(|value| value == "application/json");
                            let body = request
                                .into_body()
                                .collect()
                                .await
                                .map(http_body_util::Collected::to_bytes)
                                .unwrap_or_default();
                            if path == "/v1/commands" {
                                return Ok::<_, std::io::Error>(hyper::Response::new(Full::new(
                                    Bytes::from(catalog.to_string()),
                                )));
                            }
                            let mut record = json!({"method": method, "path": path});
                            if !body.is_empty() {
                                record["body"] = if json {
                                    serde_json::from_slice(&body).unwrap()
                                } else {
                                    String::from_utf8_lossy(&body).into()
                                };
                            }
                            seen.lock().unwrap().push(record);
                            let response = &case["response"];
                            let mut reply = hyper::Response::builder().status(
                                u16::try_from(response["status"].as_u64().unwrap_or(500)).unwrap(),
                            );
                            for (name, value) in
                                response["headers"].as_object().into_iter().flatten()
                            {
                                reply = reply.header(name, value.as_str().unwrap());
                            }
                            let body = match (&response["bodyBase64"], &response["body"]) {
                                (Value::String(encoded), _) => STANDARD.decode(encoded).unwrap(),
                                (_, Value::String(text)) => text.clone().into_bytes(),
                                (_, Value::Null) => Vec::new(),
                                (_, other) => other.to_string().into_bytes(),
                            };
                            reply
                                .body(Full::new(Bytes::from(body)))
                                .map_err(std::io::Error::other)
                        }
                    },
                );
                tokio::spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        (port, sent)
    }

    fn server(env: HashMap<String, OsString>) -> Server {
        Server::new(Arc::new(move |name| env.get(name).cloned()), || {
            Some(PathBuf::from("/nonexistent-home"))
        })
    }

    fn filled(value: &Value, tools: &Value) -> Value {
        match value {
            Value::String(text) if text == "<tools>" => tools["tools"].clone(),
            Value::String(text) if text == "<tools-with-sandbox>" => {
                tools["toolsWithSandbox"].clone()
            }
            Value::String(text) => Value::String(text.replace("<version>", errors::VERSION)),
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, value)| (key.clone(), filled(value, tools)))
                    .collect(),
            ),
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| filled(item, tools)).collect())
            }
            other => other.clone(),
        }
    }

    fn parsed_texts(reply: &mut Value) {
        if let Value::Array(items) = reply {
            items.iter_mut().for_each(parsed_texts);
            return;
        }
        let content = reply
            .pointer_mut("/result/content")
            .and_then(Value::as_array_mut);
        for item in content.into_iter().flatten() {
            let parsed = item["text"]
                .as_str()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .filter(|value| value.is_object() || value.is_array());
            if let Some(parsed) = parsed {
                item["text"] = parsed;
            }
        }
    }

    #[tokio::test]
    async fn replies_match_the_shared_fixture() {
        let tools = fixture("mcp-tools.json");
        for case in fixture("mcp.json")["cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let (url, sent) = if case["unreachable"] == true {
                (
                    "unix:///nonexistent/kumobad.sock".to_string(),
                    Sent::default(),
                )
            } else {
                let (port, sent) = fake_daemon(case.clone()).await;
                (format!("http://127.0.0.1:{port}"), sent)
            };
            let mut env: HashMap<String, OsString> = HashMap::from([
                ("KUMOBA_URL".to_string(), url.into()),
                ("KUMOBA_TOKEN".to_string(), "t".into()),
            ]);
            for (key, value) in case["env"].as_object().into_iter().flatten() {
                env.insert(key.clone(), value.as_str().unwrap().into());
            }
            let line = match &case["line"] {
                Value::String(line) => line.clone(),
                _ => case["request"].to_string(),
            };
            let mut reply = server(env)
                .answer(&line)
                .await
                .map_or(Value::Null, |reply| serde_json::from_str(&reply).unwrap());
            for (pointer, prefix) in case["prefixes"].as_object().into_iter().flatten() {
                let slot = reply
                    .pointer_mut(pointer)
                    .unwrap_or_else(|| panic!("{name}: no {pointer} in reply"));
                let prefix = prefix.as_str().unwrap();
                assert!(
                    slot.as_str().is_some_and(|text| text.starts_with(prefix)),
                    "{name}: {slot}"
                );
                *slot = Value::Null;
            }
            let mut expected = filled(&case["reply"], &tools);
            parsed_texts(&mut reply);
            parsed_texts(&mut expected);
            assert_eq!(reply, expected, "{name}");
            if let Some(want) = case.get("sent") {
                assert_eq!(sent.lock().unwrap().last(), Some(want), "{name}");
            }
        }
    }

    #[test]
    fn the_shared_tool_list_is_current() {
        let catalog = fixture("commands.json");
        let current = json!({
            "tools": tools(&catalog, None),
            "toolsWithSandbox": tools(&catalog, Some("sbx-1")),
        });
        let path = fixtures().join("mcp-tools.json");
        if std::env::var_os("UPDATE_FIXTURES").is_some() {
            let mut text = serde_json::to_string_pretty(&current).unwrap();
            text.push('\n');
            std::fs::write(&path, text).unwrap();
        }
        assert_eq!(
            fixture("mcp-tools.json"),
            current,
            "mcp-tools.json is stale; rerun with UPDATE_FIXTURES=1"
        );
        let names: Vec<&str> = current["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        for left_out in ["shell", "export", "import", "commands"] {
            assert!(!names.contains(&left_out), "{left_out}");
        }
        assert!(names.contains(&"exec") && names.contains(&"screenshot"));
    }

    #[test]
    fn json_text_escapes_every_control_character() {
        let value = json!({"name": "a\u{1b}[2J\u{7f}\u{9b}b\u{a0}"});
        let text = json_text(&value);
        assert!(!text.chars().any(char::is_control), "{text:?}");
        assert_eq!(text, "{\"name\":\"a\\u001b[2J\\u007f\\u009bb\u{a0}\"}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), value);
    }

    #[test]
    fn long_output_keeps_its_head_and_tail() {
        let half = TEXT_LIMIT / 4;
        let mut capture = Capture::new(TEXT_LIMIT / 2);
        for _ in 0..3 {
            capture.push(&vec![b'a'; half]);
        }
        capture.push(b"end");
        let text = capture.text(output_note);
        let note = output_note(half + 3);
        assert!(text.contains(&note));
        assert!(text.ends_with("aend"));
        assert_eq!(text.len(), 2 * half + note.len());
        let mut split = Capture::new(8);
        split.push("abc\u{e9}".as_bytes());
        split.push(b"0123456789");
        split.push("\u{e9}z".as_bytes());
        assert_eq!(split.text(|cut| format!("[{cut}]")), "abc[11]9\u{e9}z");
        let mut short = Capture::new(8);
        short.push(&"h\u{e9}".as_bytes()[..2]);
        short.push(&"h\u{e9}".as_bytes()[2..]);
        assert_eq!(short.text(output_note), "h\u{e9}");
    }

    #[test]
    fn a_file_is_text_when_it_reads_as_text_and_base64_otherwise() {
        let file = |data: &[u8]| {
            let mut capture = Capture::new(TEXT_LIMIT);
            capture.push(data);
            file_content(capture)
        };
        assert_eq!(file(b"one\n\ttwo\r\n"), [text("one\n\ttwo\r\n")]);
        assert_eq!(
            file(b"\x1b[0m"),
            [text(r#"{"base64":"G1swbQ==","bytes":4}"#)]
        );
        let long: Vec<u8> = b"0123456789".repeat(20_000);
        let content = file(&long);
        let shown = content[0]["text"].as_str().unwrap();
        assert!(shown.starts_with("0123456789"));
        assert!(shown.contains(&file_note(200_000 - TEXT_LIMIT)));
        assert_eq!(
            shown.len(),
            TEXT_LIMIT + file_note(200_000 - TEXT_LIMIT).len()
        );
        let binary = file(&vec![0u8; 200_000]);
        assert_eq!(binary.len(), 2);
        assert_eq!(
            binary[1]["text"],
            "base64 holds the first 49152 of 200000 bytes; read the rest with exec, such as with dd and base64"
        );
    }

    #[test]
    fn a_long_reply_keeps_its_head_and_tail_and_says_how_to_ask_for_less() {
        let value = json!({"entries": vec!["x".repeat(10); 20_000]});
        let shown = json_content(&value)[0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        let total = json_text(&value).len();
        assert!(shown.starts_with(r#"{"entries":["xxxxxxxxxx""#));
        assert!(shown.ends_with(r#""xxxxxxxxxx"]}"#));
        assert!(shown.contains(&reply_note(total - TEXT_LIMIT)));
        assert_eq!(json_content(&json!({"id": "a"})), [text(r#"{"id":"a"}"#)]);
    }

    #[test]
    fn a_screenshot_over_the_reply_limit_is_refused() {
        let shot = |size: usize, format| Screenshot {
            bytes: vec![0u8; size].into(),
            format,
            width: 2560,
            height: 1600,
        };
        let content = image_content(&shot(10, ImageFormat::Jpeg), Some("why")).unwrap();
        assert_eq!(content[0]["mimeType"], "image/jpeg");
        let details: Value = serde_json::from_str(content[1]["text"].as_str().unwrap()).unwrap();
        assert_eq!(details["format"], "jpeg");
        assert_eq!(details["note"], "why");
        let png = image_content(&shot(10, ImageFormat::Png), None).unwrap();
        assert_eq!(png[0]["mimeType"], "image/png");
        assert!(!png[1]["text"].as_str().unwrap().contains("note"));
        let failure = image_content(&shot(IMAGE_LIMIT + 1, ImageFormat::Png), None).unwrap_err();
        assert!(
            failure
                .message
                .starts_with("the screenshot is 3145729 bytes")
        );
        assert_eq!(jpeg_path("/v1/x", 80), "/v1/x?format=jpeg&quality=80");
        assert_eq!(
            jpeg_path("/v1/x?settle=true&user=kumoba", 55),
            "/v1/x?user=kumoba&format=jpeg&quality=55"
        );
    }

    #[tokio::test]
    async fn a_png_over_the_reply_limit_falls_back_to_a_smaller_jpeg() {
        let shot = |size: usize, format| Screenshot {
            bytes: vec![0u8; size].into(),
            format,
            width: 2560,
            height: 1600,
        };
        let mut asked = Vec::new();
        let mut sizes = vec![IMAGE_LIMIT + 5, IMAGE_LIMIT - 5].into_iter();
        let content =
            screenshot_content(shot(IMAGE_LIMIT + 1, ImageFormat::Png), true, |quality| {
                asked.push(quality);
                let next = shot(sizes.next().unwrap_or(0), ImageFormat::Jpeg);
                async move { Ok(next) }
            })
            .await
            .unwrap();
        assert_eq!(asked, [80, 55]);
        assert_eq!(content[0]["mimeType"], "image/jpeg");
        let details: Value = serde_json::from_str(content[1]["text"].as_str().unwrap()).unwrap();
        assert_eq!(details["bytes"], IMAGE_LIMIT - 5);
        assert!(
            details["note"]
                .as_str()
                .unwrap()
                .contains("JPEG at quality 55")
        );
        for (size, may_retry) in [(10, true), (IMAGE_LIMIT + 1, false)] {
            let result = screenshot_content(shot(size, ImageFormat::Png), may_retry, |_| async {
                panic!("no retry expected")
            })
            .await;
            assert_eq!(result.is_ok(), size == 10);
        }
        let failure =
            screenshot_content(shot(IMAGE_LIMIT + 1, ImageFormat::Png), true, |_| async {
                Ok(shot(IMAGE_LIMIT + 1, ImageFormat::Jpeg))
            })
            .await
            .unwrap_err();
        assert!(failure.message.contains("more than the 3 MiB"));
    }

    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_stdin_loop_matches_the_shared_fixture() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_url = format!("http://{}", silent.local_addr().unwrap());
        for case in fixture("mcp-stdin.json")["cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let url = if case["daemon"] == "silent" {
                silent_url.clone()
            } else {
                "unix:///nonexistent/kumobad.sock".to_string()
            };
            let env = HashMap::from([
                ("KUMOBA_URL".to_string(), OsString::from(url)),
                ("KUMOBA_TOKEN".to_string(), "t".into()),
            ]);
            let input = match &case["inputBase64"] {
                Value::String(encoded) => STANDARD.decode(encoded).unwrap(),
                _ => case["input"].as_str().unwrap().as_bytes().to_vec(),
            };
            let output = Arc::new(Mutex::new(Vec::new()));
            let started = std::time::Instant::now();
            serve(
                Arc::new(server(env)),
                input.as_slice(),
                Sink(output.clone()),
            )
            .await;
            assert!(started.elapsed() < GRACE + Duration::from_secs(2), "{name}");
            let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
            let mut lines: Vec<&str> = output.lines().collect();
            lines.sort_unstable();
            let mut expected: Vec<&str> = case["output"]
                .as_array()
                .unwrap()
                .iter()
                .map(|line| line.as_str().unwrap())
                .collect();
            expected.sort_unstable();
            assert_eq!(lines, expected, "{name}");
        }
        drop(silent);
    }
}
