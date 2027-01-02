#!/usr/bin/env node
import { spawnSync } from "node:child_process";
import {
  lstatSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  realpathSync,
  writeFileSync,
} from "node:fs";
import type { IncomingMessage } from "node:http";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import {
  bytesField,
  type Catalog,
  type CommandSpec,
  type JsonSchema,
  kebab,
  type Parsed,
  parseDefaulted,
  SANDBOX_VARIABLE,
  saidPath,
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
import {
  checkMissing,
  type Element,
  Exit,
  elementLine,
  failureFor,
  fetchCatalog,
  type ImageFormat,
  imageExtension,
  MORE_ELEMENTS,
  NO_ELEMENTS,
  owedNote,
  prepare,
  readEvents,
  readImage,
  readJson,
} from "./cli-run.js";
import { saveDownload } from "./download.js";
import { KumobaError } from "./errors.js";
import { checkedDownload, Http, shownUrl } from "./http.js";
import { MCP_HELP, mcpMain } from "./mcp.js";
import { encodeFrame, FrameParser, SHELL_PROTOCOL } from "./terminal.js";

export const LOCAL_HELP = readFileSync(
  new URL("./cli-spec/local-help.txt", import.meta.url),
  "utf8"
).trimEnd();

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
let closedPipeStatus = 0;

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
  const group = tokens[index] === "help" ? index + 1 : index;
  const prefix = tokens[group];
  const sub = tokens[group + 1];
  if ((prefix === "browser" || prefix === "checkpoint") && sub && !sub.startsWith("-"))
    return hoist([...tokens.slice(0, group), `${prefix}-${sub}`, ...tokens.slice(group + 2)]);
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
    ...new Set([
      ...catalog.commands.map((command) => command.name),
      "help",
      "mcp",
      "skill",
      "version",
    ]),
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
      ? "the path and size of the image it saves, into -o FILE or a new file in $KUMOBA_HOME/screenshots; --json includes stateId, -o - writes the image to stdout"
      : spec.render === "elements"
        ? "one line per element: its role, its name and the point to click; --json includes stateId"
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
  const ended = await readEvents(response, (stdout, data) => {
    if (stdout) io.stdout(data);
    else io.stderr(data);
    return true;
  });
  if ("timedOut" in ended) {
    io.stderr("kumoba: command timed out\n");
    return 124;
  }
  return "exitCode" in ended ? ended.exitCode : CUT_OFF;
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
    if (done) return;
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
  const controller = new AbortController();
  const interrupt = () => controller.abort(130);
  const terminate = () => controller.abort(143);
  process.once("SIGINT", interrupt);
  process.once("SIGTERM", terminate);
  try {
    await saveDownload(download, output, controller.signal);
  } catch (error) {
    if (controller.signal.aborted) return controller.signal.reason as number;
    if (error instanceof KumobaError) throw error;
    const why = (error as Error).message.split(", ")[0] ?? "";
    throw new Exit(2, "cli_error", `cannot write ${saidPath(output)}: ${why}`);
  } finally {
    process.off("SIGINT", interrupt);
    process.off("SIGTERM", terminate);
  }
  return 0;
}

export function screenshotPath(
  root: string,
  id: string | undefined,
  nowMs: number,
  format: ImageFormat = "png"
): string {
  const safe = (id ?? "sandbox").replace(/[^A-Za-z0-9._-]/g, "_");
  return join(root, "screenshots", `${safe}-${String(nowMs)}.${imageExtension(format)}`);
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

async function saveImage(
  io: Io,
  response: IncomingMessage,
  parsed: Parsed,
  id: string | undefined
): Promise<number> {
  const { bytes: png, format, width, height, stateId } = await readImage(response);
  const path = parsed.output ?? screenshotPath(home(io.env, io.home), id, Date.now(), format);
  try {
    writeImage(path, png, parsed.output === undefined);
  } catch (error) {
    const why = (error as Error).message.split(", ")[0] ?? "";
    throw new Exit(2, "cli_error", `cannot write ${saidPath(path)}: ${why}`);
  }
  if (parsed.json) {
    io.stdout(`${JSON.stringify({ path, format, width, height, bytes: png.length, stateId })}\n`);
  } else if (parsed.quiet) io.stdout(`${path}\n`);
  else io.stdout(`${path} ${String(width)}x${String(height)}\n`);
  return 0;
}

function printElements(io: Io, value: unknown): void {
  const record = (value ?? {}) as { elements?: unknown; truncated?: unknown };
  const elements = Array.isArray(record.elements) ? (record.elements as Element[]) : [];
  for (const element of elements) io.stdout(`${elementLine(element)}\n`);
  if (elements.length === 0) io.stderr(`kumoba: ${NO_ELEMENTS}\n`);
  if (record.truncated === true) io.stderr(`kumoba: ${MORE_ELEMENTS}\n`);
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
  checkMissing(spec, parsed, sandbox);
  const { path, body } = prepare(spec, parsed);
  if (spec.output === "terminal") return runTerminal(io, http, path, body);
  let extraHeaders: Record<string, string> | undefined;
  if (spec.name === "checkpoint-import") {
    const token =
      io.env.KUMOBA_TRANSFER_TOKEN?.trim() ||
      (() => {
        const file = io.env.KUMOBA_TRANSFER_TOKEN_FILE || io.env.KUMOBAD_TRANSFER_TOKEN_FILE;
        if (!file) return "";
        try {
          return readFileSync(file, "utf8").trim();
        } catch (error) {
          throw new Exit(
            2,
            "cli_error",
            `cannot read transfer token file ${saidPath(file)}: ${(error as Error).message}`
          );
        }
      })();
    if (token) extraHeaders = { "kumoba-transfer-token": token };
  }
  const response = await http.open({
    method: spec.method,
    path,
    ...(extraHeaders === undefined ? {} : { headers: extraHeaders }),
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
  const value = await readJson(response, spec.method);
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
          `kumobad ${(await fetchCatalog(new Http(url, token, tls, true, false), shownUrl(url))).version}\n`
        );
      } catch {}
      return 0;
    }
    if (first === "browser" || (first === "help" && topic === "browser")) {
      io.stdout(readFileSync(new URL("./cli-spec/browser-help.txt", import.meta.url), "utf8"));
      return 0;
    }
    if (first === "checkpoint" || (first === "help" && topic === "checkpoint")) {
      io.stdout(readFileSync(new URL("./cli-spec/checkpoint-help.txt", import.meta.url), "utf8"));
      return 0;
    }
    if (first === "help" && topic === "errors") {
      io.stdout(errorsHelp());
      return 0;
    }
    if (first === "help" && topic === "mcp") {
      io.stdout(`${MCP_HELP}\n`);
      return 0;
    }
    if (first === "mcp") return await mcpMain(tokens.slice(1), io);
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
      http = new Http(resolved.url, resolved.token, resolved.tls, true, false);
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
