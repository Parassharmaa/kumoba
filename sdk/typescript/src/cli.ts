#!/usr/bin/env node
import { spawnSync } from "node:child_process";
import {
  createWriteStream,
  lstatSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  realpathSync,
  writeFileSync,
} from "node:fs";
import { lstat, unlink } from "node:fs/promises";
import type { IncomingMessage } from "node:http";
import { dirname, join } from "node:path";
import { pipeline } from "node:stream/promises";
import { fileURLToPath } from "node:url";
import {
  bytesField,
  type Catalog,
  type CommandSpec,
  type JsonSchema,
  kebab,
  missing,
  type Parsed,
  parseDefaulted,
  SANDBOX_VARIABLE,
  saidPath,
  takesDefaultSandbox,
  types,
  UsageError,
} from "./cli-args.js";
import { connection, home } from "./cli-config.js";
import {
  type Context,
  closest,
  errorsHelp,
  type Failure,
  hint,
  json as jsonError,
  plain,
  plainWord,
  VERSION,
} from "./cli-errors.js";
import { KumobaError } from "./errors.js";
import { checkedDownload, Http, readBody, shownUrl } from "./http.js";
import { encodeFrame, FrameParser, SHELL_PROTOCOL } from "./terminal.js";

export const LOCAL_HELP = `Local commands:
  help [command]       this page, or one command's arguments
  help errors          every error code, what it means and what to do next
  commands [--json]    every command the daemon serves; --json prints the full schemas
  skill [reference]    the agent skill for this CLI version, or one of its references
  version              this CLI's version and the daemon's

Arguments are positional values, key=value pairs or --kebab-case flags, coerced through
each command's schema. key=@file reads a value from a file, key=@- from stdin, and @@
escapes a literal @. Lists take a,b or repeated flags; maps take repeated key=value.
Everything after -- goes to the command's trailing list, such as the program to run.
--args '{...}' passes the arguments as one JSON object, -q prints only ids, --json prints
compact JSON, -o FILE writes binary output to a file, --open opens a returned url in the
browser (desktop live views and exposed ports). These four also work before the command.

Commands that work inside one sandbox, such as exec, read-file and click, take its id from
KUMOBA_SANDBOX when you leave it out, so \`kumoba click 300 200\` clicks in that sandbox; \`kumoba <command> --help\` says which.

Connection: KUMOBA_URL (default unix://$KUMOBA_HOME/kumobad.sock, or https://host:port for a
daemon on another machine), KUMOBA_TOKEN or KUMOBA_TOKEN_FILE (default $KUMOBA_HOME/token),
KUMOBA_HOME (default ~/.kumoba). Over https, KUMOBA_CA_FILE trusts a private CA instead of
the public ones, and KUMOBA_CERT_FILE with KUMOBA_KEY_FILE presents a client certificate.

Errors print \`kumoba: <message> [<code>]\` on stderr and a \`hint:\` line naming the next
command to run. With --json, an error is one JSON object on stderr instead: {"error":
{"code", "reason", "message", "hint", "status"}}. \`kumoba help errors\` lists every code.

Exit status: the guest command's own for exec and run, 1 when kumobad rejects a request,
2 for a usage error, a bad connection setting or an -o FILE that cannot be written, 3 when
kumobad cannot be reached, has no token yet, or is too old to describe its commands.`;

export type Io = {
  env: NodeJS.ProcessEnv;
  home?: () => string;
  stdout: (chunk: string | Uint8Array) => void;
  stderr: (chunk: string | Uint8Array) => void;
  stdin: () => Buffer;
  stdinIsTty: boolean;
  stdoutIsTty: boolean;
  open: (url: string) => void;
  terminal: TerminalIo;
};

export type TerminalIo = {
  input: NodeJS.ReadableStream;
  isTty: boolean;
  setRaw: (on: boolean) => void;
  size: () => { rows: number; cols: number } | undefined;
  onResize: (listener: () => void) => () => void;
  release: () => void;
};

const CUT_OFF = 141;
const CATALOG_LIMIT = 16 * 1024 * 1024;
let closedPipeStatus = 0;

class Exit extends Error {
  constructor(
    readonly exit: number,
    readonly code: string,
    message: string,
    readonly reason?: string
  ) {
    super(message);
  }
}

const LOCAL_CODES = new Set(["unreachable", "config_invalid", "protocol"]);

function exitFor(error: KumobaError): number {
  if (error.code === "unreachable") return 3;
  if (error.code === "config_invalid") return error.reason === "no_token" ? 3 : 2;
  return 1;
}

function failureFor(error: unknown): Failure {
  if (error instanceof Exit) {
    return {
      exit: error.exit,
      code: error.code,
      message: error.message,
      ...(error.reason === undefined ? {} : { reason: error.reason }),
    };
  }
  if (error instanceof UsageError) {
    return {
      exit: 2,
      code: "usage",
      message: error.message,
      ...(error.suggestion === undefined ? {} : { suggestion: error.suggestion }),
    };
  }
  if (error instanceof KumobaError) {
    const local = LOCAL_CODES.has(error.code);
    return {
      exit: exitFor(error),
      code: error.code,
      message: error.message,
      ...(local || error.status === 0 ? {} : { status: error.status }),
      ...(error.reason === undefined ? {} : { reason: error.reason }),
      ...(error.retryAfterSeconds === undefined ? {} : { retryAfter: error.retryAfterSeconds }),
    };
  }
  return {
    exit: 1,
    code: "cli_error",
    message: error instanceof Error ? error.message : String(error),
  };
}

function wantsJson(tokens: readonly string[]): boolean {
  const split = tokens.indexOf("--");
  return (split < 0 ? tokens : tokens.slice(0, split)).includes("--json");
}

function hoist(tokens: readonly string[]): string[] {
  const globals: string[] = [];
  let index = 0;
  while (index < tokens.length) {
    const token = tokens[index] as string;
    if (token === "--json" || token === "-q" || token === "--quiet" || token === "--open") {
      globals.push(token);
      index += 1;
    } else if ((token === "-o" || token === "--output") && index + 1 < tokens.length) {
      globals.push(token, tokens[index + 1] as string);
      index += 2;
    } else if (token.startsWith("--output=")) {
      globals.push(token);
      index += 1;
    } else break;
  }
  if (globals.length === 0) return [...tokens];
  const command = tokens[index];
  if (command === undefined) return [];
  return [command, ...globals, ...tokens.slice(index + 1)];
}

function words(tokens: readonly string[]): string[] {
  const out: string[] = [];
  for (let index = 1; index < tokens.length; index += 1) {
    const token = tokens[index] as string;
    if (token === "--") break;
    if (token === "-o" || token === "--output") index += 1;
    else if (!token.startsWith("-")) out.push(token);
  }
  return out;
}

function unknownCommand(catalog: Catalog, name: string, next: string | undefined): UsageError {
  const names = [
    ...new Set([...catalog.commands.map((command) => command.name), "help", "skill", "version"]),
  ].sort();
  const guess =
    (next !== undefined && names.includes(next) ? next : undefined) ??
    closest(name, names) ??
    (next === undefined ? undefined : closest(next, names));
  return new UsageError(
    plainWord(name) ? `unknown command ${name}` : "unknown command",
    guess === undefined ? undefined : `did you mean \`kumoba ${guess}\`?`
  );
}

const SKILL_DIRECTORY = new URL("./skill/", import.meta.url);

export function skill(name: string | undefined): string {
  if (name === undefined) return readFileSync(new URL("SKILL.md", SKILL_DIRECTORY), "utf8");
  const names = readdirSync(new URL("references/", SKILL_DIRECTORY))
    .filter((file) => file.endsWith(".md"))
    .map((file) => file.slice(0, -".md".length))
    .sort();
  if (names.includes(name)) {
    return readFileSync(new URL(`references/${name}.md`, SKILL_DIRECTORY), "utf8");
  }
  const guess = closest(name, names);
  throw new UsageError(
    plainWord(name) ? `unknown skill reference ${name}` : "unknown skill reference",
    guess === undefined
      ? `the references are ${names.join(", ")}.`
      : `did you mean \`kumoba skill ${guess}\`?`
  );
}

async function readAll(response: IncomingMessage, limit: number, reason?: string): Promise<Buffer> {
  try {
    return await readBody(response, limit);
  } catch (error) {
    const message =
      error instanceof KumobaError && error.code === "response_too_large"
        ? `kumobad sent a reply over ${String(limit / 2 ** 20)} MiB`
        : `reading the kumobad response failed: ${(error as Error).message}`;
    throw new Exit(1, "protocol", message, reason);
  }
}

async function fetchCatalog(http: Http, url: string): Promise<Catalog> {
  let response: IncomingMessage;
  try {
    response = await http.open({ method: "GET", path: "/v1/commands" });
  } catch (error) {
    if (error instanceof KumobaError && error.status === 404) {
      throw new Exit(
        3,
        "upgrade_required",
        `kumobad at ${url} does not describe its commands; upgrade it to ${VERSION} or later`,
        "daemon_too_old"
      );
    }
    if (error instanceof KumobaError && error.code === "protocol") {
      throw new Exit(
        3,
        "unreachable",
        `Cannot reach kumobad at ${url}: it closed the connection before it answered`
      );
    }
    throw error;
  }
  const body = await readAll(response, CATALOG_LIMIT);
  try {
    return JSON.parse(body.toString("utf8")) as Catalog;
  } catch (error) {
    throw new Exit(
      1,
      "protocol",
      `kumobad sent an unreadable catalog: ${(error as Error).message}`
    );
  }
}

function overview(io: Io, catalog: Catalog | undefined, url: string, problem?: Failure): void {
  const lines = [
    `kumoba ${VERSION}: command line for a kumobad sandbox daemon`,
    "",
    "Usage: kumoba <command> [arguments]   kumoba <command> --help",
    "",
  ];
  if (catalog) {
    lines.push(`Commands served by kumobad ${catalog.version} at ${url}:`);
    for (const command of catalog.commands) {
      if (command.name !== "commands")
        lines.push(`  ${command.name.padEnd(16)} ${command.summary}`);
    }
  } else {
    const next = problem === undefined ? undefined : hint(problem, {});
    lines.push(
      `The command list comes from the daemon, which is not reachable now:\n  ${problem?.message ?? ""}${next === undefined ? "" : `\n  hint: ${next}`}\n`
    );
  }
  lines.push("", LOCAL_HELP);
  io.stdout(`${lines.join("\n")}\n`);
}

function typeLabel(schema: JsonSchema): string {
  if (schema.enum) return schema.enum.map(String).join("|");
  const kind = types(schema).find((value) => value !== "null") ?? "string";
  if (kind === "array") return `${typeLabel(schema.items ?? {})}[]`;
  if (kind === "object" && !schema.properties) return "key=value";
  return kind;
}

function rows(
  schema: JsonSchema,
  prefix: string,
  required: string[],
  rest: string | null,
  out: [string, string, string][]
): void {
  for (const [name, property] of Object.entries(schema.properties ?? {}).sort(([a], [b]) =>
    a.localeCompare(b)
  )) {
    const dotted = `${prefix}${kebab(name)}`;
    if (property.properties) {
      rows(property, `${dotted}.`, [], null, out);
      continue;
    }
    let note = property.description ?? "";
    const fallback = property.default;
    const empty =
      fallback === undefined ||
      fallback === null ||
      (Array.isArray(fallback) && fallback.length === 0) ||
      (typeof fallback === "object" &&
        !Array.isArray(fallback) &&
        Object.keys(fallback).length === 0);
    if (!empty) note = `${note} (default ${JSON.stringify(fallback)})`;
    if (rest === name) note = `${note}; or everything after --`;
    out.push([
      `--${dotted} <${typeLabel(property)}>`,
      required.includes(name) ? "required" : "optional",
      note,
    ]);
  }
}

function commandHelp(io: Io, spec: CommandSpec): void {
  let usage = `kumoba ${spec.name}`;
  for (const name of spec.positional) usage += ` <${name}>`;
  usage += " [--flag value | key=value ...]";
  if (spec.rest) usage += ` -- <${kebab(spec.rest)}...>`;
  const lines = [`kumoba ${spec.name}: ${spec.summary}`, "", "Usage", `  ${usage}`, ""];
  const table: [string, string, string][] = [];
  rows(spec.inputSchema, "", spec.inputSchema.required ?? [], spec.rest, table);
  if (table.length > 0) {
    const width = Math.max(...table.map(([flag]) => flag.length));
    lines.push("Arguments");
    for (const [flag, status, note] of table) {
      lines.push(`  ${flag.padEnd(width)}  ${status.padEnd(8)}  ${note}`);
    }
  }
  const output =
    spec.output === "bytes" && spec.render === "image"
      ? "the path and size of the PNG it saves, into -o FILE or a new file in $KUMOBA_HOME/screenshots; --json prints them as JSON, -o - writes the PNG to stdout"
      : spec.render === "elements"
        ? "one line per element: its role, its name and the point to click; --json prints JSON"
        : spec.output === "terminal"
          ? "an interactive terminal; it exits with the shell's status"
          : spec.output === "events"
            ? "the command's stdout and stderr, and its exit status"
            : spec.output === "bytes"
              ? "the raw bytes, on stdout or into -o FILE"
              : "JSON";
  lines.push("", `Prints ${output}. ${spec.method} ${spec.path}`);
  if (spec.defaultSandbox === true) {
    lines.push(`Leave out <id> to act on the sandbox ${SANDBOX_VARIABLE} names.`);
  }
  io.stdout(`${lines.join("\n")}\n`);
}

function truncatedNote(value: unknown): string | undefined {
  if (!value || typeof value !== "object") return undefined;
  const { truncated, nextCursor } = value as { truncated?: unknown; nextCursor?: unknown };
  if (truncated !== true) return undefined;
  return typeof nextCursor === "string"
    ? `more matched than were listed; pass --cursor ${nextCursor} for the next page`
    : "more matched than were listed; raise --limit to see them";
}

export function owedNote(value: unknown): string | undefined {
  if (!value || typeof value !== "object") return undefined;
  const { unavailableHosts, nextCursor } = value as {
    unavailableHosts?: unknown;
    nextCursor?: unknown;
  };
  if (!Array.isArray(unavailableHosts) || unavailableHosts.length === 0) return undefined;
  const hosts = unavailableHosts.filter((host) => typeof host === "string").join(", ");
  return typeof nextCursor === "string"
    ? `${hosts} did not answer; pass --cursor ${nextCursor} later to read what they still owe`
    : `${hosts} did not answer, so this is incomplete`;
}

function ids(value: unknown): string[] {
  if (!value || typeof value !== "object") return [];
  const record = value as Record<string, unknown>;
  if (typeof record.id === "string") return [record.id];
  return Object.values(record)
    .filter(Array.isArray)
    .flat()
    .map((item) => (item && typeof item === "object" ? (item as { id?: unknown }).id : undefined))
    .filter((id): id is string => typeof id === "string");
}

async function streamEvents(io: Io, response: IncomingMessage): Promise<number> {
  closedPipeStatus = CUT_OFF;
  let buffer = "";
  try {
    for await (const chunk of response) {
      buffer += (chunk as Buffer).toString("utf8");
      let end = buffer.indexOf("\n");
      while (end >= 0) {
        const line = buffer.slice(0, end);
        buffer = buffer.slice(end + 1);
        end = buffer.indexOf("\n");
        let event: Record<string, unknown>;
        try {
          event = JSON.parse(line) as Record<string, unknown>;
        } catch {
          continue;
        }
        if (event.type === "stdout") io.stdout(Buffer.from(String(event.data), "base64"));
        else if (event.type === "stderr") io.stderr(Buffer.from(String(event.data), "base64"));
        else if (event.type === "exit") {
          if (event.timedOut === true) {
            io.stderr("kumoba: command timed out\n");
            return 124;
          }
          return typeof event.exitCode === "number" ? event.exitCode : 1;
        } else if (event.type === "error") {
          throw new Exit(
            1,
            typeof event.error === "string" ? event.error : "command_failed",
            String(event.message),
            typeof event.reason === "string" ? event.reason : undefined
          );
        }
      }
    }
  } catch (error) {
    if (error instanceof Exit) throw error;
    throw new Exit(
      1,
      "protocol",
      `output stream broke: ${(error as Error).message}`,
      "outcome_unknown"
    );
  }
  throw new Exit(1, "protocol", "output stream ended before the command exited", "outcome_unknown");
}

async function runTerminal(
  io: Io,
  http: Http,
  path: string,
  body: Record<string, unknown>
): Promise<number> {
  const size = io.terminal.size();
  if (size) {
    body.rows ??= size.rows;
    body.cols ??= size.cols;
  }
  const { socket, head } = await http.upgrade(path, body, SHELL_PROTOCOL);
  closedPipeStatus = CUT_OFF;
  const terminal = io.terminal;
  const parser = new FrameParser();
  return new Promise<number>((resolve, reject) => {
    let done = false;
    const onInput = (chunk: Buffer | string) => {
      socket.write(encodeFrame({ type: "data", data: Buffer.from(chunk) }));
    };
    const onEnd = () => {
      socket.write(encodeFrame({ type: "eof" }));
    };
    const stopResize = terminal.onResize(() => {
      const next = terminal.size();
      if (next) socket.write(encodeFrame({ type: "resize", rows: next.rows, cols: next.cols }));
    });
    const finish = (code: number | undefined) => {
      if (done) return;
      done = true;
      terminal.input.off("data", onInput);
      terminal.input.off("end", onEnd);
      stopResize();
      if (terminal.isTty) terminal.setRaw(false);
      terminal.release();
      socket.destroy();
      if (code !== undefined) resolve(code);
      else {
        reject(
          new Exit(
            1,
            "protocol",
            "the shell connection ended before the shell exited",
            "outcome_unknown"
          )
        );
      }
    };
    const handle = (chunk: Buffer) => {
      try {
        for (const frame of parser.push(chunk)) {
          if (frame.type === "data") io.stdout(frame.data);
          else if (frame.type === "exit") finish(frame.code);
        }
      } catch {
        finish(undefined);
      }
    };
    socket.on("data", handle);
    socket.on("close", () => finish(undefined));
    socket.on("error", () => finish(undefined));
    if (head.length > 0) handle(head);
    if (terminal.isTty) terminal.setRaw(true);
    terminal.input.on("data", onInput);
    terminal.input.on("end", onEnd);
  });
}

async function saveBytes(
  io: Io,
  response: IncomingMessage,
  output: string | undefined
): Promise<number> {
  const download = checkedDownload(response);
  if (output === undefined) {
    for await (const chunk of download) io.stdout(chunk as Uint8Array);
    return 0;
  }
  try {
    await pipeline(download, createWriteStream(output));
  } catch (error) {
    const partial = await lstat(output).catch(() => undefined);
    if (partial?.isFile()) await unlink(output).catch(() => undefined);
    if (error instanceof KumobaError) throw error;
    const why = (error as Error).message.split(", ")[0] ?? "";
    throw new Exit(2, "cli_error", `cannot write ${saidPath(output)}: ${why}`);
  }
  return 0;
}

const IMAGE_LIMIT = 64 * 1024 * 1024;
const PNG_SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

export function pngSize(png: Buffer): { width: number; height: number } | undefined {
  if (
    png.length < 24 ||
    !png.subarray(0, 8).equals(PNG_SIGNATURE) ||
    png.toString("latin1", 12, 16) !== "IHDR"
  ) {
    return undefined;
  }
  return { width: png.readUInt32BE(16), height: png.readUInt32BE(20) };
}

export function screenshotPath(root: string, id: string | undefined, nowMs: number): string {
  const safe = (id ?? "sandbox").replace(/[^A-Za-z0-9._-]/g, "_");
  return join(root, "screenshots", `${safe}-${String(nowMs)}.png`);
}

function privateDir(dir: string): void {
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  const stats = lstatSync(dir);
  if (!stats.isDirectory() || stats.uid !== process.geteuid?.() || (stats.mode & 0o077) !== 0) {
    throw new Error(`${saidPath(dir)} must be a directory that only you can open (mode 0700)`);
  }
}

export function writeImage(path: string, png: Buffer, fresh: boolean): void {
  if (!fresh) {
    writeFileSync(path, png);
    return;
  }
  privateDir(dirname(path));
  writeFileSync(path, png, { flag: "wx", mode: 0o600 });
}

const printable = (text: string): string => text.replace(/\p{Cc}/gu, " ");

async function saveImage(
  io: Io,
  response: IncomingMessage,
  parsed: Parsed,
  id: string | undefined
): Promise<number> {
  const png = await readAll(response, IMAGE_LIMIT);
  const size = pngSize(png);
  if (!size) throw new Exit(1, "protocol", "kumobad answered with a screenshot that is not a PNG");
  const path = parsed.output ?? screenshotPath(home(io.env, io.home), id, Date.now());
  try {
    writeImage(path, png, parsed.output === undefined);
  } catch (error) {
    const why = (error as Error).message.split(", ")[0] ?? "";
    throw new Exit(2, "cli_error", `cannot write ${saidPath(path)}: ${why}`);
  }
  if (parsed.json) {
    io.stdout(
      `${JSON.stringify({ path, width: size.width, height: size.height, bytes: png.length })}\n`
    );
  } else if (parsed.quiet) io.stdout(`${path}\n`);
  else io.stdout(`${path} ${String(size.width)}x${String(size.height)}\n`);
  return 0;
}

type Element = {
  role?: string;
  name?: string;
  center?: { x?: number; y?: number };
  depth?: number;
};

export function elementLine(element: Element): string {
  const depth = Math.min(element.depth ?? 0, 6);
  return `${"  ".repeat(depth)}${printable(element.role ?? "unknown").trim()} ${JSON.stringify(printable(element.name ?? ""))} at ${String(element.center?.x ?? 0)},${String(element.center?.y ?? 0)}`;
}

function printElements(io: Io, value: unknown): void {
  const record = (value ?? {}) as { elements?: unknown; truncated?: unknown };
  const elements = Array.isArray(record.elements) ? (record.elements as Element[]) : [];
  for (const element of elements) io.stdout(`${elementLine(element)}\n`);
  if (elements.length === 0) io.stderr("kumoba: no visible named elements on the screen\n");
  if (record.truncated === true) {
    io.stderr("kumoba: more elements than were listed; raise --limit or --max-depth\n");
  }
}

function withoutSandbox(spec: CommandSpec, sandbox: string | undefined): string | undefined {
  if (!takesDefaultSandbox(spec) || sandbox) return undefined;
  const line = ["kumoba", spec.name, ...spec.positional.map((name) => `<${kebab(name)}>`)];
  if (spec.rest) line.push(`-- <${kebab(spec.rest)}...>`);
  return `pass the sandbox id first, as in \`${line.join(" ")}\`, or set ${SANDBOX_VARIABLE} to it;`;
}

async function invoke(
  io: Io,
  http: Http,
  spec: CommandSpec,
  tokens: string[],
  context: Context
): Promise<number> {
  const sandbox = io.env[SANDBOX_VARIABLE];
  const parsed: Parsed = parseDefaulted(spec, tokens, io.stdin, sandbox);
  if (typeof parsed.values.id === "string") context.id = parsed.values.id;
  context.idFromEnv = parsed.defaultedId === true;
  if (parsed.help) {
    commandHelp(io, spec);
    return 0;
  }
  if (bytesField(spec) && parsed.bytes === undefined && !io.stdinIsTty) parsed.bytes = io.stdin();
  const absent = missing(spec, parsed);
  if (absent.length > 0) {
    const positional = absent.some((name) => spec.positional.includes(name));
    throw new UsageError(
      `missing ${absent.map(kebab).join(", ")}`,
      positional ? withoutSandbox(spec, sandbox) : undefined
    );
  }
  let path = spec.path;
  const query = new URLSearchParams();
  const body: Record<string, unknown> = {};
  for (const [name, value] of Object.entries(parsed.values)) {
    const place = spec.in[name];
    if (place === "path") {
      path = path.replace(`{${name}}`, encodeURIComponent(String(value)));
    } else if (place === "query") {
      for (const item of Array.isArray(value) ? value : [value]) {
        if (item !== null && item !== undefined) query.append(name, String(item));
      }
    } else body[name] = value;
  }
  const search = query.toString();
  if (search) path = `${path}?${search}`;
  if (spec.output === "terminal") return runTerminal(io, http, path, body);
  const response = await http.open({
    method: spec.method,
    path,
    ...(spec.input === "json" ? { json: body } : {}),
    ...(spec.input === "bytes" ? { body: [parsed.bytes ?? Buffer.alloc(0)] } : {}),
  });
  if (spec.output === "events") return streamEvents(io, response);
  if (spec.output === "bytes" && spec.render === "image" && parsed.output !== "-") {
    return saveImage(io, response, parsed, context.id);
  }
  if (spec.output === "bytes") {
    return saveBytes(io, response, parsed.output === "-" ? undefined : parsed.output);
  }
  const bytes = await readAll(
    response,
    Number.MAX_SAFE_INTEGER,
    spec.method === "GET" ? undefined : "outcome_unknown"
  );
  let value: unknown = null;
  if (bytes.length > 0) {
    try {
      value = JSON.parse(bytes.toString("utf8"));
    } catch {
      throw new Exit(
        1,
        "protocol",
        "kumobad answered with a reply that is not JSON",
        spec.method === "GET" ? undefined : "outcome_unknown"
      );
    }
  }
  const owed = owedNote(value);
  if (owed) io.stderr(`kumoba: ${owed}\n`);
  if (spec.render === "elements" && !parsed.json && !parsed.quiet) printElements(io, value);
  else if (parsed.quiet) {
    for (const id of ids(value)) io.stdout(`${id}\n`);
    const note = truncatedNote(value);
    if (note) io.stderr(`kumoba: ${note}\n`);
  } else if (parsed.json || !io.stdoutIsTty) io.stdout(`${JSON.stringify(value)}\n`);
  else io.stdout(`${JSON.stringify(value, null, 2)}\n`);
  if (parsed.open) {
    const url = value && typeof value === "object" ? (value as { url?: unknown }).url : undefined;
    if (typeof url !== "string") {
      throw new Exit(1, "no_preview_url", "kumobad returned no browser URL");
    }
    io.open(url);
  }
  return 0;
}

export async function main(argv: readonly string[], io: Io): Promise<number> {
  const json = wantsJson(argv);
  const tokens = hoist(argv);
  const first = tokens[0];
  const named = words(tokens);
  const topic = named[0];
  const context: Context = {};
  try {
    if (first === "version" || first === "--version" || first === "-V") {
      io.stdout(`kumoba ${VERSION}\n`);
      try {
        const { url, token, tls } = connection(io.env, io.home);
        io.stdout(
          `kumobad ${(await fetchCatalog(new Http(url, token, tls, true), shownUrl(url))).version}\n`
        );
      } catch {}
      return 0;
    }
    if (first === "help" && topic === "errors") {
      io.stdout(errorsHelp());
      return 0;
    }
    if (first === "skill") {
      io.stdout(skill(topic));
      return 0;
    }
    const wantsHelp =
      first === undefined || first === "help" || first === "--help" || first === "-h";
    let url = "";
    let catalog: Catalog;
    let http: Http;
    try {
      const resolved = connection(io.env, io.home);
      url = shownUrl(resolved.url);
      context.tokenSource = resolved.tokenSource;
      http = new Http(resolved.url, resolved.token, resolved.tls, true);
      catalog = await fetchCatalog(http, url);
    } catch (error) {
      if (wantsHelp && tokens.length <= 1) {
        overview(io, undefined, url, failureFor(error));
        return 0;
      }
      throw error;
    }
    if (
      first === undefined ||
      first === "--help" ||
      first === "-h" ||
      (first === "help" && topic === undefined)
    ) {
      overview(io, catalog, url);
      return 0;
    }
    if (first === "help") {
      const name = topic as string;
      const spec = catalog.commands.find((command) => command.name === name);
      if (!spec) throw unknownCommand(catalog, name, named[1]);
      commandHelp(io, spec);
      return 0;
    }
    if (first === "commands") {
      if (tokens.includes("--json")) io.stdout(`${JSON.stringify(catalog, null, 2)}\n`);
      else
        for (const command of catalog.commands) {
          io.stdout(`${command.name.padEnd(16)} ${command.summary}\n`);
        }
      return 0;
    }
    const spec = catalog.commands.find((command) => command.name === first);
    if (!spec) throw unknownCommand(catalog, first, topic);
    context.command = first;
    return await invoke(io, http, spec, tokens.slice(1), context);
  } catch (error) {
    const failure = failureFor(error);
    const next = hint(failure, context);
    io.stderr(json ? jsonError(failure, next) : plain(failure, next));
    return failure.exit;
  }
}

function isEntryPoint(): boolean {
  const script = process.argv[1];
  if (!script) return false;
  try {
    return realpathSync(script) === realpathSync(fileURLToPath(import.meta.url));
  } catch {
    return false;
  }
}

if (isEntryPoint()) {
  process.stdout.on("error", (error: NodeJS.ErrnoException) => {
    if (error.code === "EPIPE") process.exit(closedPipeStatus);
    throw error;
  });
  const io: Io = {
    env: process.env,
    stdout: (chunk) => process.stdout.write(chunk),
    stderr: (chunk) => process.stderr.write(chunk),
    stdin: () => readFileSync(0),
    stdinIsTty: Boolean(process.stdin.isTTY),
    stdoutIsTty: Boolean(process.stdout.isTTY),
    open: (url) => {
      const opener = process.platform === "darwin" ? "open" : "xdg-open";
      const { error } = spawnSync(opener, [url], { stdio: "ignore" });
      if (error) throw new Exit(1, "open_failed", `cannot run ${opener}: ${error.message}`);
    },
    terminal: {
      input: process.stdin,
      isTty: Boolean(process.stdin.isTTY),
      setRaw: (on) => {
        if (process.stdin.isTTY) process.stdin.setRawMode(on);
      },
      size: () =>
        process.stdout.isTTY
          ? { rows: process.stdout.rows, cols: process.stdout.columns }
          : undefined,
      onResize: (listener) => {
        process.stdout.on("resize", listener);
        return () => process.stdout.off("resize", listener);
      },
      release: () => {
        process.stdin.pause();
        process.stdin.unref();
      },
    },
  };
  main(process.argv.slice(2), io).then(
    (code) => {
      process.exitCode = code;
      process.stdout.write("", () => process.exit(code));
    },
    (error: unknown) => {
      process.stderr.write(`kumoba: ${String(error)}\n`);
      process.exitCode = 1;
    }
  );
}
