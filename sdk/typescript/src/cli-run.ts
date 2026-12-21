import type { IncomingMessage } from "node:http";
import type { Catalog } from "./cli-args.js";
import {
  type CommandSpec,
  kebab,
  missing,
  type Parsed,
  SANDBOX_VARIABLE,
  takesDefaultSandbox,
  UsageError,
} from "./cli-args.js";
import { type Failure, VERSION } from "./cli-errors.js";
import { KumobaError } from "./errors.js";
import { type Http, readBody } from "./http.js";

const CATALOG_LIMIT = 16 * 1024 * 1024;
export const IMAGE_LIMIT = 64 * 1024 * 1024;
const PNG_SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
export const NO_ELEMENTS = "no visible named elements on the screen";
export const MORE_ELEMENTS = "more elements than were listed; raise --limit or --max-depth";

export class Exit extends Error {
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

export function failureFor(error: unknown): Failure {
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

export async function readAll(
  response: IncomingMessage,
  limit: number,
  reason?: string
): Promise<Buffer> {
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

export async function fetchCatalog(
  http: Http,
  url: string,
  signal?: AbortSignal
): Promise<Catalog> {
  let response: IncomingMessage;
  try {
    response = await http.open({ method: "GET", path: "/v1/commands", signal });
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

function withoutSandbox(spec: CommandSpec, sandbox: string | undefined): string | undefined {
  if (!takesDefaultSandbox(spec) || sandbox) return undefined;
  const line = ["kumoba", spec.name, ...spec.positional.map((name) => `<${kebab(name)}>`)];
  if (spec.rest) line.push(`-- <${kebab(spec.rest)}...>`);
  return `pass the sandbox id first, as in \`${line.join(" ")}\`, or set ${SANDBOX_VARIABLE} to it;`;
}

export function checkMissing(spec: CommandSpec, parsed: Parsed, sandbox: string | undefined): void {
  const absent = missing(spec, parsed);
  if (absent.length === 0) return;
  const positional = absent.some((name) => spec.positional.includes(name));
  throw new UsageError(
    `missing ${absent.map(kebab).join(", ")}`,
    positional ? withoutSandbox(spec, sandbox) : undefined
  );
}

export function prepare(
  spec: CommandSpec,
  parsed: Parsed
): { path: string; body: Record<string, unknown> } {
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
  return { path, body };
}

export async function readJson(
  response: IncomingMessage,
  method: string,
  limit = Number.MAX_SAFE_INTEGER
): Promise<unknown> {
  const reason = method === "GET" ? undefined : "outcome_unknown";
  const bytes = await readAll(response, limit, reason);
  if (bytes.length === 0) return null;
  try {
    return JSON.parse(bytes.toString("utf8"));
  } catch {
    throw new Exit(1, "protocol", "kumobad answered with a reply that is not JSON", reason);
  }
}

export type ImageFormat = "png" | "jpeg";

export interface Screenshot {
  stateId?: string;
  bytes: Buffer;
  format: ImageFormat;
  width: number;
  height: number;
}

export const imageExtension = (format: ImageFormat): string => (format === "png" ? "png" : "jpg");

const JPEG_FRAMES = new Set([
  0xc0, 0xc1, 0xc2, 0xc3, 0xc5, 0xc6, 0xc7, 0xc9, 0xca, 0xcb, 0xcd, 0xce, 0xcf,
]);

function jpegSize(bytes: Buffer): Omit<Screenshot, "bytes"> | undefined {
  let at = 2;
  while (at + 4 <= bytes.length) {
    if (bytes[at] !== 0xff) return undefined;
    const marker = bytes[at + 1] ?? 0;
    if (marker === 0xff) {
      at += 1;
      continue;
    }
    if (marker === 0xd8 || marker === 0x01 || (marker >= 0xd0 && marker <= 0xd7)) {
      at += 2;
      continue;
    }
    const length = bytes.readUInt16BE(at + 2);
    if (length < 2) return undefined;
    if (JPEG_FRAMES.has(marker)) {
      if (at + 9 > bytes.length) return undefined;
      return {
        format: "jpeg",
        height: bytes.readUInt16BE(at + 5),
        width: bytes.readUInt16BE(at + 7),
      };
    }
    at += 2 + length;
  }
  return undefined;
}

export function imageSize(bytes: Buffer): Omit<Screenshot, "bytes"> | undefined {
  if (bytes.subarray(0, 8).equals(PNG_SIGNATURE)) {
    if (bytes.length < 24 || bytes.toString("latin1", 12, 16) !== "IHDR") return undefined;
    return { format: "png", width: bytes.readUInt32BE(16), height: bytes.readUInt32BE(20) };
  }
  if (bytes[0] !== 0xff || bytes[1] !== 0xd8) return undefined;
  return jpegSize(bytes);
}

export async function readImage(response: IncomingMessage): Promise<Screenshot> {
  const bytes = await readAll(response, IMAGE_LIMIT);
  const size = imageSize(bytes);
  if (!size) {
    throw new Exit(1, "protocol", "kumobad answered with a screenshot that is not a PNG or a JPEG");
  }
  const stateId = response.headers["x-kumoba-state-id"];
  return { bytes, ...size, ...(typeof stateId === "string" ? { stateId } : {}) };
}

export type Ended = { exitCode: number } | { timedOut: true } | { cutOff: true };

export async function readEvents(
  response: IncomingMessage,
  sink: (stdout: boolean, data: Buffer) => boolean
): Promise<Ended> {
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
        if (event.type === "stdout" || event.type === "stderr") {
          if (!sink(event.type === "stdout", Buffer.from(String(event.data), "base64"))) {
            return { cutOff: true };
          }
        } else if (event.type === "exit") {
          if (event.timedOut === true) return { timedOut: true };
          return { exitCode: typeof event.exitCode === "number" ? event.exitCode : 1 };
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

export const printable = (text: string): string => text.replace(/\p{Cc}/gu, " ");

export type Element = {
  role?: string;
  name?: string;
  center?: { x?: number; y?: number };
  depth?: number;
};

export function elementLine(element: Element): string {
  const depth = Math.min(element.depth ?? 0, 6);
  return `${"  ".repeat(depth)}${printable(element.role ?? "unknown").trim()} ${JSON.stringify(printable(element.name ?? ""))} at ${String(element.center?.x ?? 0)},${String(element.center?.y ?? 0)}`;
}
