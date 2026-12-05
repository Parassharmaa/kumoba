import type { IncomingMessage } from "node:http";
import { createInterface } from "node:readline";
import type { Io } from "./cli.js";
import {
  bytesField,
  type Catalog,
  type CommandSpec,
  type JsonSchema,
  parseObject,
  SANDBOX_VARIABLE,
  takesDefaultSandbox,
  UsageError,
} from "./cli-args.js";
import { connection } from "./cli-config.js";
import { type Context, hint, json as jsonError, plain, plainWord, VERSION } from "./cli-errors.js";
import {
  checkMissing,
  type Element,
  elementLine,
  failureFor,
  fetchCatalog,
  MORE_ELEMENTS,
  NO_ELEMENTS,
  owedNote,
  prepare,
  readAll,
  readEvents,
  readJson,
  readPng,
} from "./cli-run.js";
import { Http, shownUrl } from "./http.js";

const MODERN = ["2026-07-28"];
const LEGACY = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const SUPPORTED = [...MODERN, ...LEGACY];
const PROTOCOL_VERSION = "io.modelcontextprotocol/protocolVersion";
const CLIENT_CAPABILITIES = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO = "io.modelcontextprotocol/serverInfo";
const TTL_MS = 60_000;
const OUTPUT_LIMIT = 1024 * 1024;
const BYTES_LIMIT = 16 * 1024 * 1024;
const CONTENT_DESCRIPTION = "File content, as UTF-8 text";

export const INSTRUCTIONS =
  "Each tool is one command of the kumobad daemon this server talks to, with the name and arguments the kumoba CLI gives it. A sandbox is a microVM that keeps its disk until it is deleted: create one, pass its id to the tools that act inside it, and delete it when you are done. A failed call returns `kumoba: <message> [<code>]` and a hint naming the next step.";

export const MCP_HELP = `kumoba mcp: serve the daemon's commands to an MCP client as tools, over stdio

Usage
  kumoba mcp

Each command kumobad serves becomes a tool with the same name and arguments, except the
interactive shell and the commands that move whole archives. exec and run return the exit
code, stdout and stderr as JSON, and screenshot returns the screen as a PNG image. The
server finds kumobad as the CLI does, through KUMOBA_URL, KUMOBA_TOKEN or KUMOBA_TOKEN_FILE
and KUMOBA_HOME, and tools that act inside one sandbox use KUMOBA_SANDBOX when the id is
left out. It reads JSON-RPC from stdin, writes only protocol messages to stdout, and stops
when stdin closes. Set it up in a client with \`claude mcp add kumoba -- kumoba mcp\` or see
https://kumoba.dev/guide/mcp.`;

type JsonObject = Record<string, unknown>;
type Content = JsonObject;

class Rpc extends Error {
  constructor(
    readonly code: number,
    message: string,
    readonly data?: unknown
  ) {
    super(message);
  }
}

const invalidRequest = () => new Rpc(-32600, "Invalid Request");

const isObject = (value: unknown): value is JsonObject =>
  typeof value === "object" && value !== null && !Array.isArray(value);

function errorReply(id: unknown, rpc: Rpc): JsonObject {
  return {
    jsonrpc: "2.0",
    id,
    error: {
      code: rpc.code,
      message: rpc.message,
      ...(rpc.data === undefined ? {} : { data: rpc.data }),
    },
  };
}

const parseError = () => errorReply(null, new Rpc(-32700, "Parse error"));

function failedRpc(error: unknown, context: Context): Rpc {
  const failure = failureFor(error);
  const next = hint(failure, context);
  const data = (JSON.parse(jsonError(failure, next)) as { error: unknown }).error;
  return new Rpc(-32603, plain(failure, next).trimEnd(), data);
}

const serverInfo = () => ({
  name: "kumoba",
  title: "kumoba",
  version: VERSION,
  description: "Fast sandboxes for AI agents: run code, files and a desktop in microVMs",
  websiteUrl: "https://kumoba.dev",
});

const capabilities = () => ({ tools: { listChanged: false } });

function era(params: JsonObject): boolean {
  const meta = params._meta;
  if (!isObject(meta) || !(PROTOCOL_VERSION in meta)) return false;
  const version = meta[PROTOCOL_VERSION];
  if (typeof version !== "string" || !MODERN.includes(version)) {
    throw new Rpc(-32022, "Unsupported protocol version", {
      supported: SUPPORTED,
      requested: version,
    });
  }
  if (!isObject(meta[CLIENT_CAPABILITIES])) {
    throw new Rpc(-32602, `_meta needs ${CLIENT_CAPABILITIES}`);
  }
  return true;
}

export const offered = (spec: CommandSpec): boolean =>
  spec.output !== "terminal" && spec.mcp !== false;

function description(spec: CommandSpec, sandbox: string | undefined): string {
  const returns =
    spec.output === "bytes" && spec.render === "image"
      ? " Returns the screen as a PNG image, with its width and height."
      : spec.render === "elements"
        ? " Returns one line per element: its role, its name and the point to click."
        : spec.output === "events"
          ? " Returns the exit code, stdout and stderr as JSON."
          : spec.output === "bytes"
            ? " Returns the content as text, or as JSON with base64 data when it is not text."
            : "";
  const defaulted =
    sandbox === undefined
      ? ""
      : plainWord(sandbox)
        ? ` Leave out id to act on sandbox ${sandbox}.`
        : ` Leave out id to act on the sandbox ${SANDBOX_VARIABLE} names.`;
  return `${spec.summary}.${returns}${defaulted}`;
}

function tool(spec: CommandSpec, sandbox: string | undefined): JsonObject {
  const defaulted = takesDefaultSandbox(spec) ? sandbox : undefined;
  const schema = structuredClone(spec.inputSchema) as JsonSchema;
  const bytes = bytesField(spec);
  if (bytes !== undefined) {
    schema.properties = schema.properties ?? {};
    schema.properties[bytes] = { ...schema.properties[bytes], description: CONTENT_DESCRIPTION };
  }
  if (defaulted !== undefined && schema.required) {
    schema.required = schema.required.filter((name) => name !== "id");
  }
  return {
    name: spec.name,
    description: description(spec, defaulted),
    inputSchema: schema,
    annotations: { readOnlyHint: spec.method === "GET" },
  };
}

export function tools(
  catalog: Pick<Catalog, "commands">,
  sandbox: string | undefined
): JsonObject[] {
  return catalog.commands.filter(offered).map((spec) => tool(spec, sandbox));
}

const text = (value: string): Content => ({ type: "text", text: value });

export const jsonText = (value: unknown): string =>
  (JSON.stringify(value) ?? "null").replace(
    /[\u007f-\u009f]/g,
    (each) => `\\u${each.charCodeAt(0).toString(16).padStart(4, "0")}`
  );

export class Capture {
  static readonly HALF = OUTPUT_LIMIT / 2;
  private head = Buffer.alloc(0);
  private tail: Buffer[] = [];
  private tailLength = 0;
  private cut = 0;

  push(data: Buffer): void {
    const room = Math.min(Math.max(Capture.HALF - this.head.length, 0), data.length);
    if (room > 0) this.head = Buffer.concat([this.head, data.subarray(0, room)]);
    if (data.length > room) {
      this.tail.push(data.subarray(room));
      this.tailLength += data.length - room;
    }
    if (this.tailLength > 2 * Capture.HALF) this.trim();
  }

  private trim(): void {
    const extra = Math.max(this.tailLength - Capture.HALF, 0);
    if (extra === 0) return;
    const kept = Buffer.concat(this.tail).subarray(extra);
    this.tail = [kept];
    this.tailLength = kept.length;
    this.cut += extra;
  }

  text(): string {
    this.trim();
    const tail = Buffer.concat(this.tail);
    if (this.cut === 0) return Buffer.concat([this.head, tail]).toString("utf8");
    return `${this.head.toString("utf8")}\n... ${String(this.cut)} bytes cut ...\n${tail.toString("utf8")}`;
  }
}

async function events(response: IncomingMessage): Promise<Content[]> {
  const stdout = new Capture();
  const stderr = new Capture();
  const ended = await readEvents(response, (isStdout, data) => {
    (isStdout ? stdout : stderr).push(data);
    return true;
  });
  const reply = {
    ...("exitCode" in ended ? { exitCode: ended.exitCode } : {}),
    stderr: stderr.text(),
    stdout: stdout.text(),
    ...("exitCode" in ended ? {} : { timedOut: true }),
  };
  return [text(jsonText(reply))];
}

const UNPRINTABLE = /(?![\n\r\t])\p{Cc}/u;

async function bytes(response: IncomingMessage): Promise<Content[]> {
  const data = await readAll(response, BYTES_LIMIT);
  let readable: string | undefined;
  try {
    readable = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(data);
  } catch {}
  if (readable !== undefined && !UNPRINTABLE.test(readable)) return [text(readable)];
  return [text(jsonText({ base64: data.toString("base64"), bytes: data.length }))];
}

async function image(response: IncomingMessage): Promise<Content[]> {
  const { png, width, height } = await readPng(response);
  return [
    { type: "image", data: png.toString("base64"), mimeType: "image/png" },
    text(JSON.stringify({ bytes: png.length, height, width })),
  ];
}

function elements(value: unknown): Content[] {
  const record = (value ?? {}) as { elements?: unknown; truncated?: unknown };
  const listed = Array.isArray(record.elements) ? (record.elements as Element[]) : [];
  const lines = listed.map(elementLine);
  if (listed.length === 0) lines.push(NO_ELEMENTS);
  if (record.truncated === true) lines.push(MORE_ELEMENTS);
  return [text(lines.join("\n"))];
}

function jsonReply(value: unknown): Content[] {
  const content = [text(jsonText(value))];
  const owed = owedNote(value);
  if (owed) content.push(text(owed));
  return content;
}

function initialize(params: JsonObject): JsonObject {
  const requested = params.protocolVersion;
  const version =
    typeof requested === "string" && LEGACY.includes(requested) ? requested : LEGACY[0];
  return {
    protocolVersion: version,
    capabilities: capabilities(),
    serverInfo: serverInfo(),
    instructions: INSTRUCTIONS,
  };
}

export class McpServer {
  private catalog: Catalog | undefined;

  constructor(
    private readonly env: NodeJS.ProcessEnv,
    private readonly userHome?: () => string
  ) {}

  private sandbox(): string | undefined {
    return this.env[SANDBOX_VARIABLE] || undefined;
  }

  private connect(context: Context): { http: Http; url: string } {
    const resolved = connection(this.env, this.userHome);
    context.tokenSource = resolved.tokenSource;
    return {
      http: new Http(resolved.url, resolved.token, resolved.tls, true),
      url: shownUrl(resolved.url),
    };
  }

  private async refresh(http: Http, url: string, signal?: AbortSignal): Promise<Catalog> {
    this.catalog = await fetchCatalog(http, url, signal);
    return this.catalog;
  }

  async answer(line: string, signal?: AbortSignal): Promise<unknown> {
    let message: unknown;
    try {
      message = JSON.parse(line);
    } catch {
      return parseError();
    }
    return this.reply(message, signal);
  }

  async reply(message: unknown, signal?: AbortSignal): Promise<unknown> {
    if (!Array.isArray(message)) return this.respond(message, signal);
    if (message.length === 0) return errorReply(null, invalidRequest());
    const replies: unknown[] = [];
    for (const item of message) {
      const reply = await this.respond(item, signal);
      if (reply !== undefined) replies.push(reply);
    }
    return replies.length > 0 ? replies : undefined;
  }

  private async respond(message: unknown, signal?: AbortSignal): Promise<unknown> {
    if (!isObject(message)) return errorReply(null, invalidRequest());
    const method = typeof message.method === "string" ? message.method : undefined;
    if (!("id" in message)) return undefined;
    if (method === undefined && ("result" in message || "error" in message)) return undefined;
    const id = message.id;
    if (typeof id !== "string" && typeof id !== "number") {
      return errorReply(null, invalidRequest());
    }
    if (method === undefined || message.jsonrpc !== "2.0") return errorReply(id, invalidRequest());
    const params = message.params === undefined ? {} : message.params;
    if (!isObject(params)) return errorReply(id, new Rpc(-32602, "params must be an object"));
    try {
      const modern = era(params) || method === "server/discover";
      const result = await this.result(method, params, modern, signal);
      if (modern) {
        result.resultType = "complete";
        result._meta = { [SERVER_INFO]: serverInfo() };
      }
      return { jsonrpc: "2.0", id, result };
    } catch (error) {
      if (error instanceof Rpc) return errorReply(id, error);
      return errorReply(id, new Rpc(-32603, (error as Error).message));
    }
  }

  private async result(
    method: string,
    params: JsonObject,
    modern: boolean,
    signal: AbortSignal | undefined
  ): Promise<JsonObject> {
    switch (method) {
      case "initialize":
        return initialize(params);
      case "ping":
        return {};
      case "server/discover":
        return {
          supportedVersions: SUPPORTED,
          capabilities: capabilities(),
          instructions: INSTRUCTIONS,
          ttlMs: TTL_MS,
          cacheScope: "public",
        };
      case "tools/list":
        return this.list(params, modern);
      case "tools/call":
        return this.call(params, signal);
      default:
        throw new Rpc(-32601, "Method not found");
    }
  }

  private async list(params: JsonObject, modern: boolean): Promise<JsonObject> {
    if (params.cursor !== undefined && params.cursor !== null) {
      throw new Rpc(-32602, "Invalid cursor");
    }
    const context: Context = {};
    let catalog: Catalog;
    try {
      const { http, url } = this.connect(context);
      catalog = await this.refresh(http, url);
    } catch (error) {
      throw failedRpc(error, context);
    }
    return {
      tools: tools(catalog, this.sandbox()),
      ...(modern ? { ttlMs: TTL_MS, cacheScope: "private" } : {}),
    };
  }

  private async call(params: JsonObject, signal: AbortSignal | undefined): Promise<JsonObject> {
    const name = params.name;
    if (typeof name !== "string") throw new Rpc(-32602, "tools/call needs the tool's name");
    const given = params.arguments;
    if (given !== undefined && given !== null && !isObject(given)) {
      throw new Rpc(-32602, "arguments must be an object");
    }
    const context: Context = {};
    let content: Content[] | undefined;
    try {
      content = await this.run(name, isObject(given) ? given : {}, context, signal);
    } catch (error) {
      const failure = failureFor(error);
      return { content: [text(plain(failure, hint(failure, context)).trimEnd())], isError: true };
    }
    if (content === undefined) {
      throw new Rpc(-32602, plainWord(name) ? `Unknown tool: ${name}` : "Unknown tool");
    }
    return { content };
  }

  private async run(
    name: string,
    values: JsonObject,
    context: Context,
    signal: AbortSignal | undefined
  ): Promise<Content[] | undefined> {
    const { http, url } = this.connect(context);
    const cached = this.catalog;
    const catalog = cached?.commands.some((command) => command.name === name)
      ? cached
      : await this.refresh(http, url, signal);
    const spec = catalog.commands.find((command) => command.name === name);
    if (!spec || !offered(spec)) return undefined;
    context.command = name;
    const sandbox = this.sandbox();
    const parsed = parseObject(spec, values, sandbox);
    if (typeof parsed.values.id === "string") context.id = parsed.values.id;
    context.idFromEnv = parsed.defaultedId === true;
    checkMissing(spec, parsed, sandbox);
    const { path, body } = prepare(spec, parsed);
    const response = await http.open({
      method: spec.method,
      path,
      signal,
      ...(spec.input === "json" ? { json: body } : {}),
      ...(spec.input === "bytes" ? { body: [parsed.bytes ?? Buffer.alloc(0)] } : {}),
    });
    if (spec.output === "events") return events(response);
    if (spec.output === "bytes" && spec.render === "image") return image(response);
    if (spec.output === "bytes") return bytes(response);
    const value = await readJson(response, spec.method);
    return spec.render === "elements" ? elements(value) : jsonReply(value);
  }
}

function cancelled(message: unknown): string | undefined {
  if (!isObject(message) || message.method !== "notifications/cancelled" || "id" in message) {
    return undefined;
  }
  const params = message.params;
  return isObject(params) && params.requestId !== undefined
    ? JSON.stringify(params.requestId)
    : undefined;
}

function requestKey(message: unknown): string | undefined {
  return isObject(message) && "id" in message && "method" in message
    ? JSON.stringify(message.id)
    : undefined;
}

export async function serve(
  server: McpServer,
  input: NodeJS.ReadableStream,
  write: (line: string) => void
): Promise<void> {
  const running = new Map<string, AbortController>();
  const pending = new Set<Promise<void>>();
  for await (const line of createInterface({ input, crlfDelay: Number.POSITIVE_INFINITY })) {
    if (line.trim() === "") continue;
    let message: unknown;
    try {
      message = JSON.parse(line);
    } catch {
      write(`${JSON.stringify(parseError())}\n`);
      continue;
    }
    const cancelledId = cancelled(message);
    if (cancelledId !== undefined) {
      running.get(cancelledId)?.abort(new Error("the client cancelled the request"));
      continue;
    }
    const key = requestKey(message);
    const controller = new AbortController();
    if (key !== undefined) running.set(key, controller);
    const task = server.reply(message, controller.signal).then((reply) => {
      if (key !== undefined && running.get(key) === controller) running.delete(key);
      if (!controller.signal.aborted && reply !== undefined) write(`${JSON.stringify(reply)}\n`);
    });
    pending.add(task);
    void task.finally(() => pending.delete(task));
  }
  await Promise.all(pending);
}

export type McpIo = Pick<Io, "env" | "home" | "stdout" | "stderr"> & {
  terminal: Pick<Io["terminal"], "input">;
};

export async function mcpMain(tokens: readonly string[], io: McpIo): Promise<number> {
  if (tokens.some((token) => token === "--help" || token === "-h")) {
    io.stdout(`${MCP_HELP}\n`);
    return 0;
  }
  if (tokens.length > 0) {
    const error = new UsageError("mcp takes no arguments", "run `kumoba mcp` alone;");
    const failure = failureFor(error);
    io.stderr(plain(failure, hint(failure, { command: "mcp" })));
    return failure.exit;
  }
  await serve(new McpServer(io.env, io.home), io.terminal.input, (line) => io.stdout(line));
  return 0;
}
