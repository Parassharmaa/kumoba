use crate::{
    Ended, Screenshot, args,
    client::{self, Connection, Failure},
    errors::{self, Context},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::PathBuf,
    sync::{Arc, Mutex},
};

const MODERN: [&str; 1] = ["2026-07-28"];
const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const TTL_MS: u64 = 60_000;
const OUTPUT_LIMIT: usize = 1 << 20;
const BYTES_LIMIT: usize = 16 << 20;
const CONTENT_DESCRIPTION: &str = "File content, as UTF-8 text";

pub const INSTRUCTIONS: &str = "Each tool is one command of the kumobad daemon this server talks to, with the name and arguments the kumoba CLI gives it. A sandbox is a microVM that keeps its disk until it is deleted: create one, pass its id to the tools that act inside it, and delete it when you are done. A failed call returns `kumoba: <message> [<code>]` and a hint naming the next step.";

pub const HELP: &str = "\
kumoba mcp: serve the daemon's commands to an MCP client as tools, over stdio

Usage
  kumoba mcp

Each command kumobad serves becomes a tool with the same name and arguments, except the
interactive shell and the commands that move whole archives. exec and run return the exit
code, stdout and stderr as JSON, and screenshot returns the screen as a PNG image. The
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
        let hint = errors::hint(failure, context);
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

fn error_reply(id: Value, rpc: Rpc) -> Value {
    let mut error = json!({"code": rpc.code, "message": rpc.message});
    if let Some(data) = rpc.data {
        error["data"] = data;
    }
    json!({"jsonrpc": "2.0", "id": id, "error": error})
}

fn parse_error() -> Value {
    error_reply(Value::Null, Rpc::new(-32700, "Parse error"))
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
        return Err(Rpc {
            data: Some(json!({"supported": supported(), "requested": version})),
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
            " Returns the screen as a PNG image, with its width and height."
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

#[derive(Default)]
struct Capture {
    head: Vec<u8>,
    tail: Vec<u8>,
    cut: usize,
}

impl Capture {
    const HALF: usize = OUTPUT_LIMIT / 2;

    fn push(&mut self, data: &[u8]) {
        let room = Self::HALF.saturating_sub(self.head.len()).min(data.len());
        self.head.extend_from_slice(&data[..room]);
        self.tail.extend_from_slice(&data[room..]);
        if self.tail.len() > 2 * Self::HALF {
            self.trim();
        }
    }

    fn trim(&mut self) {
        let extra = self.tail.len().saturating_sub(Self::HALF);
        self.tail.drain(..extra);
        self.cut += extra;
    }

    fn text(mut self) -> String {
        self.trim();
        if self.cut == 0 {
            self.head.extend_from_slice(&self.tail);
            return String::from_utf8_lossy(&self.head).into_owned();
        }
        format!(
            "{}\n... {} bytes cut ...\n{}",
            String::from_utf8_lossy(&self.head),
            self.cut,
            String::from_utf8_lossy(&self.tail)
        )
    }
}

async fn events(response: hyper::Response<hyper::body::Incoming>) -> Result<Vec<Value>, Failure> {
    let mut stdout = Capture::default();
    let mut stderr = Capture::default();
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
    reply.insert("stdout".into(), stdout.text().into());
    reply.insert("stderr".into(), stderr.text().into());
    Ok(vec![text(json_text(&Value::Object(reply)))])
}

async fn bytes(response: hyper::Response<hyper::body::Incoming>) -> Result<Vec<Value>, Failure> {
    let data = client::read_all(response, BYTES_LIMIT).await?;
    let readable = std::str::from_utf8(&data).ok().filter(|text| {
        !text
            .chars()
            .any(|each| each.is_control() && !matches!(each, '\n' | '\r' | '\t'))
    });
    Ok(vec![match readable {
        Some(readable) => text(readable),
        None => text(json_text(
            &json!({"base64": STANDARD.encode(&data), "bytes": data.len()}),
        )),
    }])
}

async fn image(response: hyper::Response<hyper::body::Incoming>) -> Result<Vec<Value>, Failure> {
    let Screenshot { png, width, height } = crate::read_png(response).await?;
    Ok(vec![
        json!({"type": "image", "data": STANDARD.encode(&png), "mimeType": "image/png"}),
        text(json!({"width": width, "height": height, "bytes": png.len()}).to_string()),
    ])
}

fn elements(value: &Value) -> Vec<Value> {
    let elements = value["elements"].as_array().map_or(&[][..], Vec::as_slice);
    let mut lines: Vec<String> = elements.iter().map(crate::element_line).collect();
    if elements.is_empty() {
        lines.push(crate::NO_ELEMENTS.into());
    }
    if value["truncated"] == true {
        lines.push(crate::MORE_ELEMENTS.into());
    }
    vec![text(lines.join("\n"))]
}

fn json_reply(value: &Value) -> Vec<Value> {
    let mut content = vec![text(json_text(value))];
    if let Some(note) = crate::owed_note(value) {
        content.push(text(note));
    }
    content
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

    #[cfg(test)]
    pub async fn answer(&self, line: &str) -> Option<Value> {
        match serde_json::from_str(line) {
            Ok(message) => self.reply(message).await,
            Err(_) => Some(parse_error()),
        }
    }

    pub async fn reply(&self, message: Value) -> Option<Value> {
        match message {
            Value::Array(items) if items.is_empty() => {
                Some(error_reply(Value::Null, Rpc::invalid_request()))
            }
            Value::Array(items) => {
                let mut replies = Vec::new();
                for item in items {
                    replies.extend(self.respond(item).await);
                }
                (!replies.is_empty()).then_some(Value::Array(replies))
            }
            other => self.respond(other).await,
        }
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
                let hint = errors::hint(&failure, &context);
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
        crate::check_missing(&command, &parsed, sandbox.as_deref())?;
        let prepared = crate::prepare(spec, &mut parsed);
        let method = spec["method"].as_str().unwrap_or("GET");
        let response = connection
            .send(method, &prepared.path, prepared.payload)
            .await?;
        let content = match (spec["output"].as_str(), spec["render"].as_str()) {
            (Some("events"), _) => events(response).await?,
            (Some("bytes"), Some("image")) => image(response).await?,
            (Some("bytes"), _) => bytes(response).await?,
            (_, render) => {
                let value = crate::read_json(response, method).await?;
                if render == Some("elements") {
                    elements(&value)
                } else {
                    json_reply(&value)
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

fn cancelled(message: &Value) -> Option<String> {
    (message["method"] == "notifications/cancelled" && message.get("id").is_none())
        .then(|| message["params"].get("requestId").map(Value::to_string))
        .flatten()
}

#[derive(Default)]
struct Flight {
    running: HashMap<String, tokio::task::AbortHandle>,
    cancelled: HashSet<String>,
}

fn write(writer: &Mutex<impl std::io::Write>, reply: &Value) {
    let mut line = reply.to_string();
    line.push('\n');
    let mut writer = writer.lock().expect("writer lock");
    if writer
        .write_all(line.as_bytes())
        .and_then(|()| writer.flush())
        .is_err()
    {
        std::process::exit(0);
    }
}

pub async fn serve(
    server: Arc<Server>,
    reader: impl tokio::io::AsyncBufRead + Unpin,
    writer: impl std::io::Write + Send + 'static,
) {
    use tokio::io::AsyncBufReadExt;
    let writer = Arc::new(Mutex::new(writer));
    let flight = Arc::new(Mutex::new(Flight::default()));
    let mut tasks = tokio::task::JoinSet::new();
    let mut lines = reader.lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            write(&writer, &parse_error());
            continue;
        };
        if let Some(id) = cancelled(&message) {
            let mut flight = flight.lock().expect("flight lock");
            if let Some(task) = flight.running.remove(&id) {
                task.abort();
                flight.cancelled.insert(id);
            }
            continue;
        }
        let key = message
            .get("id")
            .filter(|_| message.get("method").is_some())
            .map(Value::to_string);
        let (server, writer, flight_of_task, key_of_task) =
            (server.clone(), writer.clone(), flight.clone(), key.clone());
        let task = tasks.spawn(async move {
            let reply = server.reply(message).await;
            if let Some(key) = key_of_task {
                let mut flight = flight_of_task.lock().expect("flight lock");
                flight.running.remove(&key);
                if flight.cancelled.remove(&key) {
                    return;
                }
            }
            if let Some(reply) = reply {
                write(&writer, &reply);
            }
        });
        if let Some(key) = key {
            flight
                .lock()
                .expect("flight lock")
                .running
                .insert(key, task);
        }
        while tasks.try_join_next().is_some() {}
    }
    while tasks.join_next().await.is_some() {}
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
            let mut reply = server(env).answer(&line).await.unwrap_or(Value::Null);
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
        let mut capture = Capture::default();
        for _ in 0..3 {
            capture.push(&vec![b'a'; Capture::HALF]);
        }
        capture.push(b"end");
        let text = capture.text();
        let note = format!("\n... {} bytes cut ...\n", Capture::HALF + 3);
        assert!(
            text.contains(&note),
            "{}",
            &text[Capture::HALF - 5..Capture::HALF + 40]
        );
        assert!(text.ends_with("aend"));
        assert_eq!(text.len(), 2 * Capture::HALF + note.len());
        let mut short = Capture::default();
        short.push("h\u{e9}".as_bytes().split_at(2).0);
        short.push("h\u{e9}".as_bytes().split_at(2).1);
        assert_eq!(short.text(), "h\u{e9}");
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
    async fn serve_answers_every_line_but_a_cancelled_call() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let env = HashMap::from([
            (
                "KUMOBA_URL".to_string(),
                OsString::from(format!("http://{}", silent.local_addr().unwrap())),
            ),
            ("KUMOBA_TOKEN".to_string(), "t".into()),
        ]);
        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            "",
            "garbage",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get","arguments":{"id":"x"}}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":"3","method":"ping"}"#,
        ]
        .join("\n");
        let output = Arc::new(Mutex::new(Vec::new()));
        serve(
            Arc::new(server(env)),
            input.as_bytes(),
            Sink(output.clone()),
        )
        .await;
        let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let mut replies: Vec<Value> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        replies.sort_by_key(|reply| reply["id"].to_string());
        assert_eq!(
            replies,
            [
                json!({"jsonrpc": "2.0", "id": "3", "result": {}}),
                json!({"jsonrpc": "2.0", "id": 1, "result": {}}),
                json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}}),
            ]
        );
        drop(silent);
    }
}
