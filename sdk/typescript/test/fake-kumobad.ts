import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import { createServer as createTlsServer } from "node:https";
import { tmpdir } from "node:os";
import path from "node:path";
import type { Duplex } from "node:stream";
import type { TLSSocket } from "node:tls";
import { encodeFrame, FrameParser } from "../src/terminal.js";

const catalogFixture = JSON.parse(
  readFileSync(new URL("./fixtures/commands.json", import.meta.url), "utf8")
) as { commands: unknown[] };

export type FakeSandbox = {
  id: string;
  image: string;
  labels: Record<string, string>;
  cpu: number;
  memoryMib: number;
  autoStopMinutes: number;
  autoHibernateMinutes?: number;
  hibernated?: boolean;
  autoDeleteMinutes: number | null;
  network: { mode: string; hosts: string[] };
  egressRoutes?: {
    name?: string;
    hosts: string[];
    action: "direct" | "proxy";
    proxy?: string;
    auth?: { type: string; username: string; passwordRequired?: boolean };
  }[];
  egressRouteCredentials?: "loaded" | "missing";
  createdAtMs: number;
  lastActivityAtMs: number;
  activeOperations?: number;
  openPreviews?: number;
  state: "started" | "stopped" | "destroyed";
  checkpointId?: string;
  files: Map<string, Buffer>;
  secrets: { name: string; envVars: string[]; hosts: string[] }[];
};

export type FakeCheckpoint = {
  id: string;
  name?: string;
  sourceSandboxId?: string;
  image?: string;
  cpu: number;
  memoryMib: number;
  diskBytes: number;
  memoryBytes: number;
  diskSha256: string;
  memorySha256: string;
  hasMemory: boolean;
  architecture: string;
  guestProtocol: number;
  createdAtMs: number;
  labels: Record<string, string>;
  activeRefs: number;
  activeMmaps: number;
  hosts?: string[];
};

export type FakeExecCall = {
  sandboxId: string;
  argv: string[];
  cwd?: string;
  env?: Record<string, string>;
  timeoutMs: number;
  user?: string;
};

export type FakeExecReply =
  | { stdout?: string; stderr?: string; exitCode?: number; timedOut?: boolean; signal?: number }
  | { error: string; code?: string; reason?: string }
  | { stdout?: string; cut: "before" | "hang" | "drop" | "end" };

function errorEvent(reply: { error: string; code?: string; reason?: string }) {
  return {
    type: "error",
    message: reply.error,
    ...(reply.code === undefined ? {} : { error: reply.code }),
    ...(reply.reason === undefined ? {} : { reason: reply.reason }),
  };
}

export type FakeAccessEntry = {
  sandboxId: string;
  labels: Record<string, string>;
  host: string;
  port: number;
  decision: string;
  bytesIn: number;
  bytesOut: number;
  startedAtMs: number;
  completedAtMs: number;
  dropped?: number;
  route?: string;
  reason?: string;
};

export type FakeEvent = {
  type: string;
  sandboxId: string;
  labels: Record<string, string>;
  atMs: number;
  reason?: string;
  dropped?: number;
  secrets?: string[];
  previousMode?: string;
  mode?: string;
  revoked?: boolean;
};

export type FakePortProxyCall = {
  sandboxId: string;
  port: number;
  method: string;
  path: string;
  headers: Record<string, string | string[] | undefined>;
  body: Buffer;
};

export type FakePortProxyReply = {
  status?: number;
  headers?: Record<string, string | string[]>;
  body?: string | Buffer;
};

export type FakeKumobad = {
  url: string;
  httpUrl: string;
  httpsUrl: string;
  mtlsUrl: string;
  tlsRefusals: string[];
  previewUrl: string | null | undefined;
  previewWildcardDomain: string | undefined;
  portProxyCalls: FakePortProxyCall[];
  onPortProxy: (call: FakePortProxyCall) => FakePortProxyReply;
  token: string;
  sandboxes: Map<string, FakeSandbox>;
  checkpoints: Map<string, FakeCheckpoint>;
  checkpointImports: { body: Buffer; host: string | null }[];
  resetCalls: { id: string; checkpoint?: string }[];
  fleetRead?: (url: URL) => unknown;
  accessEntries: FakeAccessEntry[];
  accessPageSize: number;
  events: FakeEvent[];
  eventQueries: string[];
  execs: FakeExecCall[];
  listFilters: string[][];
  listLimits: (string | null)[];
  listIdle: [string | null, string | null][];
  stopIdle: (string | null)[];
  listCap: number;
  downloadCut: { bytes: number; finish: "end" | "abort" | "hang" } | undefined;
  downloadsClosed: number;
  imagesCut: boolean;
  shellHead: Buffer;
  shellDrop: boolean;
  watchLinks: boolean;
  desktop: "linux" | "linux-vnc-only" | "macos";
  desktopPainted: boolean | undefined;
  desktopGarbled: boolean;
  desktopSize: { width: number; height: number } | undefined;
  desktopWithoutSize: boolean;
  desktopRoutes: boolean;
  desktopRequests: unknown[];
  browserActions: { method: string; path: string; body: unknown }[];
  desktopActions: { id: string; action: string; query: string; body: unknown }[];
  restored?: (method: string, path: string) => boolean;
  stall: (method: string, path: string) => boolean;
  stalled: string[];
  stalledClosed: number;
  maxRunning: number;
  maxRunningSource: unknown;
  capacityExtra: Record<string, unknown>;
  createRefusal: { status: number; body: unknown } | undefined;
  createDrop: boolean;
  createGarbled: boolean;
  uploadCut: boolean;
  pruneQueries: string[];
  pruneReply: unknown;
  pruneStatus: number;
  olderDaemon: boolean;
  draining: { strict: boolean } | undefined;
  createBodies: Record<string, unknown>[];
  imports: { body: Buffer; host: string | null }[];
  onExec: (call: FakeExecCall) => FakeExecReply;
  close(): Promise<void>;
};

async function body(request: IncomingMessage): Promise<Buffer> {
  const chunks: Buffer[] = [];
  for await (const chunk of request) {
    if (chunk instanceof Uint8Array) chunks.push(Buffer.from(chunk));
  }
  return Buffer.concat(chunks);
}

export function fakePng(width: number, height: number): Buffer {
  const header = Buffer.alloc(24);
  Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]).copy(header);
  header.writeUInt32BE(13, 8);
  header.write("IHDR", 12, "latin1");
  header.writeUInt32BE(width, 16);
  header.writeUInt32BE(height, 20);
  return Buffer.concat([header, Buffer.from("rest of the image")]);
}

function send(response: ServerResponse, status: number, value: unknown): void {
  response.writeHead(status, { "content-type": "application/json" });
  response.end(JSON.stringify(value));
}

function cutStream(
  response: ServerResponse,
  reply: Extract<FakeExecReply, { cut: string }>,
  lead: unknown[]
): void {
  if (reply.cut === "before") return;
  response.writeHead(200, { "content-type": "application/x-ndjson" });
  const lines = [
    ...lead,
    ...(reply.stdout
      ? [{ type: "stdout", data: Buffer.from(reply.stdout).toString("base64") }]
      : []),
  ];
  response.write(lines.map((line) => `${JSON.stringify(line)}\n`).join(""), () => {
    if (reply.cut === "drop") response.destroy();
    else if (reply.cut === "end") response.end();
  });
}

function link(fake: FakeKumobad, path: string) {
  if (fake.previewUrl === undefined) return { path };
  return { url: fake.previewUrl === null ? null : `${fake.previewUrl}${path}`, path };
}

function refuseDraining(response: ServerResponse): void {
  send(response, 409, {
    error: "draining",
    message: "kumobad is draining and creates no sandboxes",
  });
}

function running(fake: FakeKumobad): number {
  return [...fake.sandboxes.values()].filter((each) => each.state === "started").length;
}

function capacityExhausted(response: ServerResponse): void {
  response.writeHead(429, { "content-type": "application/json", "retry-after": "5" });
  response.end(
    JSON.stringify({ error: "capacity", message: "running sandbox capacity exhausted" })
  );
}

function summary(sandbox: FakeSandbox) {
  const { files: _files, secrets: _secrets, ...rest } = sandbox;
  return rest;
}

export async function startFakeKumobad(): Promise<FakeKumobad> {
  const directory = mkdtempSync(path.join(tmpdir(), "fake-kumobad-"));
  const socketPath = path.join(directory, "kumobad.sock");
  let counter = 0;
  const fake: FakeKumobad = {
    url: `unix://${socketPath}`,
    httpUrl: "",
    httpsUrl: "",
    mtlsUrl: "",
    tlsRefusals: [],
    previewUrl: "http://127.0.0.1:7789",
    previewWildcardDomain: undefined,
    portProxyCalls: [],
    onPortProxy: (call) => ({
      status: 200,
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        method: call.method,
        path: call.path,
        port: call.port,
        headers: call.headers,
        body: call.body.toString("utf8"),
      }),
    }),
    token: "fake-token-0123456789abcdef0123456789",
    sandboxes: new Map(),
    checkpoints: new Map(),
    checkpointImports: [],
    resetCalls: [],
    accessEntries: [],
    accessPageSize: 1000,
    events: [],
    eventQueries: [],
    execs: [],
    listFilters: [],
    listLimits: [],
    listIdle: [],
    stopIdle: [],
    browserActions: [],
    desktopActions: [],
    listCap: Number.POSITIVE_INFINITY,
    downloadCut: undefined,
    downloadsClosed: 0,
    imagesCut: false,
    shellHead: Buffer.alloc(0),
    shellDrop: false,
    watchLinks: false,
    desktop: "linux",
    desktopPainted: true,
    desktopGarbled: false,
    desktopSize: undefined,
    desktopWithoutSize: false,
    desktopRoutes: true,
    desktopRequests: [],
    stall: () => false,
    stalled: [],
    stalledClosed: 0,
    maxRunning: Number.POSITIVE_INFINITY,
    maxRunningSource: undefined,
    capacityExtra: {},
    createRefusal: undefined,
    createDrop: false,
    createGarbled: false,
    uploadCut: false,
    pruneQueries: [],
    pruneReply: { dryRun: false, sandboxes: [], freedBytes: 0 },
    pruneStatus: 200,
    olderDaemon: false,
    draining: undefined,
    createBodies: [],
    imports: [],
    onExec: () => ({ stdout: "", exitCode: 0 }),
    close: async () => {
      const closed = Promise.all(
        [server, ...tcps].map((each) => new Promise<void>((resolve) => each.close(() => resolve())))
      );
      server.closeAllConnections();
      for (const each of tcps) each.closeAllConnections();
      await closed;
      rmSync(directory, { recursive: true, force: true });
    },
  };

  const server: Server = createServer((request, response) => {
    (async () => {
      const url = new URL(request.url ?? "/", "http://fake");
      const parts = url.pathname.split("/").filter(Boolean);
      const method = request.method ?? "GET";
      const isPortProxy =
        parts[0] === "v1" &&
        parts[1] === "sandboxes" &&
        parts[2] !== undefined &&
        parts[3] === "ports" &&
        parts[4] !== undefined &&
        parts[5] === "proxy";
      if (isPortProxy) {
        const sandboxId = parts[2] as string;
        const port = Number(parts[4]);
        const previewToken = request.headers["x-kumoba-preview-token"];
        const forwardedHeaders: Record<string, string | string[] | undefined> = {
          ...request.headers,
        };
        delete forwardedHeaders["x-kumoba-preview-token"];
        delete forwardedHeaders["x-kumoba-forwarded-authorization"];
        if (typeof previewToken === "string") {
          if (previewToken !== `token-${String(port)}`) {
            send(response, 403, { error: "forbidden", message: "invalid preview token" });
            return;
          }
        } else {
          if (request.headers.authorization !== `Bearer ${fake.token}`) {
            send(response, 401, { error: "unauthorized" });
            return;
          }
          delete forwardedHeaders.authorization;
          const fwdAuth = request.headers["x-kumoba-forwarded-authorization"];
          if (typeof fwdAuth === "string") {
            forwardedHeaders.authorization = fwdAuth;
          }
        }
        if (!fake.sandboxes.has(sandboxId)) {
          send(response, 404, { error: "sandbox_not_found" });
          return;
        }
        const tail = parts.slice(6).join("/");
        const guestPath = `/${tail}${url.search}`;
        const reqBody = await body(request);
        const call: FakePortProxyCall = {
          sandboxId,
          port,
          method,
          path: guestPath,
          headers: forwardedHeaders,
          body: reqBody,
        };
        fake.portProxyCalls.push(call);
        const reply = fake.onPortProxy(call);
        response.writeHead(reply.status ?? 200, {
          ...(reply.headers ?? {}),
          "cache-control": "no-store",
          "x-content-type-options": "nosniff",
        });
        response.end(reply.body ?? "");
        return;
      }
      if (request.headers.authorization !== `Bearer ${fake.token}`) {
        send(response, 401, { error: "unauthorized" });
        return;
      }
      if (fake.restored?.(method, url.pathname)) {
        send(response, 503, { error: "unavailable", reason: "sandbox_restored" });
        return;
      }
      if (fake.stall(method, url.pathname)) {
        fake.stalled.push(`${method} ${url.pathname}`);
        response.on("close", () => {
          fake.stalledClosed += 1;
        });
        return;
      }
      if (method === "GET" && fake.fleetRead) {
        send(response, 200, fake.fleetRead(url));
        return;
      }
      const sandbox = parts[2] ? fake.sandboxes.get(parts[2]) : undefined;
      if (method === "GET" && url.pathname === "/v1/access-log") {
        const sinceMs = Number(url.searchParams.get("sinceMs"));
        const untilMs = Number(url.searchParams.get("untilMs"));
        const limit = Math.min(Number(url.searchParams.get("limit")), fake.accessPageSize);
        const cursor = url.searchParams.get("cursor");
        const start = cursor === null ? 0 : Number(cursor) + 1;
        const matched = fake.accessEntries
          .map((entry, index) => ({ entry, index }))
          .slice(start)
          .filter(({ entry }) => entry.completedAtMs >= sinceMs && entry.completedAtMs < untilMs);
        const page = matched.slice(0, limit);
        const truncated = matched.length > limit;
        send(response, 200, {
          entries: page.map(({ entry }) => entry),
          truncated,
          nextCursor: truncated ? String(page.at(-1)?.index) : null,
        });
        return;
      }
      if (method === "GET" && url.pathname === "/v1/events") {
        fake.eventQueries.push(url.search);
        const cursor = url.searchParams.get("cursor");
        const limit = Number(url.searchParams.get("limit") ?? 1000);
        const start = cursor === null ? 0 : Number(cursor) + 1;
        const page = fake.events.slice(start, start + limit);
        const last = start + page.length - 1;
        send(response, 200, {
          events: page,
          truncated: start + limit < fake.events.length,
          nextCursor: last >= 0 ? String(last) : cursor,
          ...(cursor === "gone" ? { gap: true } : {}),
        });
        return;
      }
      if (method === "GET" && url.pathname === "/v1/commands") {
        send(response, 200, { version: "fake", ...catalogFixture });
        return;
      }
      if (method === "POST" && url.pathname === "/v1/run") {
        if (fake.draining) {
          refuseDraining(response);
          return;
        }
        const call = JSON.parse((await body(request)).toString()) as Omit<
          FakeExecCall,
          "sandboxId"
        >;
        const exec = { sandboxId: "run", ...call };
        fake.execs.push(exec);
        const reply = fake.onExec(exec);
        if ("cut" in reply) {
          cutStream(response, reply, [{ type: "sandbox", id: "run" }]);
          return;
        }
        response.writeHead(200, { "content-type": "application/x-ndjson" });
        const lines = [
          { type: "sandbox", id: "run" },
          ...("error" in reply
            ? [errorEvent(reply)]
            : [
                ...(reply.stdout
                  ? [{ type: "stdout", data: Buffer.from(reply.stdout).toString("base64") }]
                  : []),
                { type: "exit", exitCode: reply.exitCode ?? 0, timedOut: false },
              ]),
        ];
        response.end(lines.map((line) => `${JSON.stringify(line)}\n`).join(""));
        return;
      }
      if (method === "GET" && url.pathname === "/v1/images") {
        if (fake.imagesCut) {
          response.writeHead(200, { "content-type": "application/json", "content-length": "64" });
          response.write('{"images":["def', () => response.destroy());
          return;
        }
        send(response, 200, { images: ["default", "test"] });
        return;
      }
      if (method === "GET" && url.pathname === "/v1/info" && !fake.olderDaemon) {
        send(response, 200, {
          hostId: "3f9a0c2e7b1d4e65",
          hostname: "kumoba-1",
          version: "0.9.0",
          guestProtocolVersion: 3,
          diskMode: "layer",
          images: [
            { name: "default", digest: `sha256:${"a".repeat(64)}`, baseReady: true },
            { name: "test", digest: null },
          ],
          checkpoints: [...fake.checkpoints.values()].map((ckpt) => ({
            id: ckpt.id,
            ...(ckpt.name === undefined ? {} : { name: ckpt.name }),
            ...(ckpt.image === undefined ? {} : { image: ckpt.image }),
            cpu: ckpt.cpu,
            memoryMib: ckpt.memoryMib,
          })),
          platform: {
            os: "linux",
            arch: "x86_64",
            hypervisor: "kvm",
            hypervisorAvailable: true,
            cpus: 16,
            memoryMib: 65536,
          },
          limits: {
            maxRunning: fake.maxRunning,
            defaults: { cpu: 2, memoryMib: 4096 },
            max: { cpu: 8, memoryMib: 16384 },
          },
          labels: { zone: "a" },
          draining: fake.draining !== undefined,
          drainStrict: fake.draining?.strict === true,
          egress: {
            routes: true,
            maxRoutes: 256,
            maxPatterns: 512,
            authSchemes: ["basic"],
            allowedProxies: [
              {
                url: "http://proxy1.corp.example:3128",
                allowByName: ["stg.example.com"],
                allowWildcard: false,
                connectTimeoutMs: 30000,
              },
            ],
          },
        });
        return;
      }
      if (method === "POST" && url.pathname === "/v1/sandboxes/prune-stopped") {
        fake.pruneQueries.push(url.search);
        send(response, fake.pruneStatus, fake.pruneReply);
        return;
      }
      if (url.pathname === "/v1/drain" && (method === "POST" || method === "DELETE")) {
        fake.draining =
          method === "POST" ? { strict: url.searchParams.get("strict") === "true" } : undefined;
        send(response, 200, {
          draining: method === "POST",
          ...(fake.draining ? { strict: fake.draining.strict } : {}),
        });
        return;
      }
      if (method === "POST" && url.pathname === "/v1/dashboard") {
        const { watchOnly, ttlSeconds } = JSON.parse((await body(request)).toString()) as {
          watchOnly?: boolean;
          ttlSeconds?: number;
        };
        const watch = link(fake, "/v1/dashboard/watch/");
        send(response, 200, {
          ...(watchOnly ? watch : link(fake, "/v1/dashboard/control/")),
          watchUrl: watch.url,
          watchPath: watch.path,
          expiresAtMs: (ttlSeconds ?? 3600) * 1000,
        });
        return;
      }
      if (method === "GET" && url.pathname === "/v1/capacity" && !fake.olderDaemon) {
        send(response, 200, {
          running: running(fake),
          maxRunning: fake.maxRunning,
          maxRunningSource: fake.maxRunningSource,
          ...fake.capacityExtra,
          draining: fake.draining !== undefined,
          drainStrict: fake.draining?.strict === true,
        });
        return;
      }
      if (method === "POST" && url.pathname === "/v1/checkpoints") {
        const req = JSON.parse((await body(request)).toString()) as {
          sandboxId: string;
          name?: string;
          labels?: Record<string, string>;
        };
        const source = fake.sandboxes.get(req.sandboxId);
        if (!source) {
          send(response, 404, {
            error: "not_found",
            reason: "sandbox_not_found",
            message: "sandbox not found",
          });
          return;
        }
        if (source.state !== "started" && !source.hibernated) {
          send(response, 409, {
            error: "conflict",
            message: "checkpoint requires a running or hibernated sandbox",
          });
          return;
        }
        counter += 1;
        const ckpt: FakeCheckpoint = {
          id: `ckpt-${counter}`,
          ...(req.name === undefined ? {} : { name: req.name }),
          sourceSandboxId: source.id,
          image: source.image,
          cpu: source.cpu,
          memoryMib: source.memoryMib,
          diskBytes: 4096,
          memoryBytes: source.memoryMib * 1024 * 1024,
          diskSha256: "b".repeat(64),
          memorySha256: "c".repeat(64),
          hasMemory: true,
          architecture: "x86_64",
          guestProtocol: 3,
          createdAtMs: Date.now() + counter,
          labels: req.labels ?? {},
          activeRefs: 0,
          activeMmaps: 0,
        };
        fake.checkpoints.set(ckpt.id, ckpt);
        send(response, 200, ckpt);
        return;
      }
      if (method === "GET" && url.pathname === "/v1/checkpoints") {
        send(response, 200, { checkpoints: [...fake.checkpoints.values()] });
        return;
      }
      if (method === "POST" && url.pathname === "/v1/checkpoints/import") {
        const archive = await body(request);
        fake.checkpointImports.push({ body: archive, host: url.searchParams.get("host") });
        counter += 1;
        const imported: FakeCheckpoint = {
          id: `ckpt-imp-${counter}`,
          name: `imported-${counter}`,
          image: "default",
          cpu: 2,
          memoryMib: 4096,
          diskBytes: 4096,
          memoryBytes: 4096 * 1024 * 1024,
          diskSha256: "d".repeat(64),
          memorySha256: "e".repeat(64),
          hasMemory: true,
          architecture: "x86_64",
          guestProtocol: 3,
          createdAtMs: Date.now() + counter,
          labels: { from: archive.toString("utf8") },
          activeRefs: 0,
          activeMmaps: 0,
        };
        fake.checkpoints.set(imported.id, imported);
        send(response, 200, imported);
        return;
      }
      if (parts[0] === "v1" && parts[1] === "checkpoints" && parts[2]) {
        const key = decodeURIComponent(parts[2]);
        const ckpt =
          fake.checkpoints.get(key) ??
          [...fake.checkpoints.values()].find((each) => each.name === key);
        if (!ckpt) {
          send(response, 404, {
            error: "not_found",
            reason: "checkpoint_not_found",
            message: `checkpoint ${key} not found`,
          });
          return;
        }
        if (method === "GET" && parts[3] === undefined) {
          send(response, 200, ckpt);
          return;
        }
        if (method === "DELETE" && parts[3] === undefined) {
          if (ckpt.activeRefs > 0 || ckpt.activeMmaps > 0) {
            send(response, 409, {
              error: "conflict",
              reason: "checkpoint_in_use",
              message: `checkpoint is in use (${ckpt.activeMmaps} active memory mappings, ${ckpt.activeRefs} active references)`,
            });
            return;
          }
          fake.checkpoints.delete(ckpt.id);
          send(response, 200, { deleted: true });
          return;
        }
        if (method === "GET" && parts[3] === "export") {
          const archive = Buffer.from(`checkpoint archive of ${ckpt.id}`);
          response.writeHead(200, {
            "content-type": "application/vnd.kumoba.checkpoint",
            "content-length": String(archive.length),
            "x-file-size": String(archive.length),
          });
          response.end(archive);
          return;
        }
      }
      if (method === "POST" && url.pathname === "/v1/sandboxes/import") {
        const archive = await body(request);
        fake.imports.push({ body: archive, host: url.searchParams.get("host") });
        counter += 1;
        const imported: FakeSandbox = {
          id: `sbx-${counter}`,
          image: "default",
          labels: { from: archive.toString("utf8") },
          cpu: 2,
          memoryMib: 4096,
          autoStopMinutes: 0,
          autoDeleteMinutes: null,
          network: { mode: "open", hosts: [] },
          createdAtMs: Date.now() + counter,
          lastActivityAtMs: Date.now(),
          state: "stopped",
          files: new Map(),
          secrets: [],
        };
        fake.sandboxes.set(imported.id, imported);
        send(response, 200, summary(imported));
        return;
      }
      if (method === "GET" && sandbox && parts[3] === "export") {
        if (sandbox.state !== "stopped") {
          send(response, 409, {
            error: "conflict",
            message: "stop the sandbox before exporting it",
          });
          return;
        }
        const archive = Buffer.from(`archive of ${sandbox.id}`);
        response.writeHead(200, {
          "content-type": "application/vnd.kumoba.sandbox",
          "content-length": String(archive.length),
          "x-file-size": String(archive.length),
        });
        response.end(archive);
        return;
      }
      if (method === "POST" && url.pathname === "/v1/sandboxes") {
        const raw = JSON.parse((await body(request)).toString()) as Record<string, unknown>;
        fake.createBodies.push(raw);
        const input = raw as Partial<FakeSandbox>;
        const unknown = ["start", "waitMs"].find((field) => field in raw);
        if (fake.olderDaemon && unknown !== undefined) {
          send(response, 400, {
            error: "invalid_request",
            message: `unknown field \`${unknown}\`, expected one of \`image\`, \`labels\` at line 1 column 9`,
          });
          return;
        }
        if (fake.draining) {
          refuseDraining(response);
          return;
        }
        if (raw.start === true && running(fake) >= fake.maxRunning) {
          capacityExhausted(response);
          return;
        }
        if (fake.createRefusal) {
          send(response, fake.createRefusal.status, fake.createRefusal.body);
          return;
        }
        if (fake.createDrop) {
          response.socket?.destroy();
          return;
        }
        if (fake.createGarbled) {
          response.writeHead(200, { "content-type": "application/json" });
          response.end("not json");
          return;
        }
        counter += 1;
        const toRouteMeta = (routes: unknown) => {
          if (!Array.isArray(routes) || routes.length === 0)
            return { routes: undefined, creds: undefined };
          let anyPw = false;
          const mapped = routes.map((route) => {
            const r = route as {
              name?: string;
              hosts: string[];
              action: "direct" | "proxy";
              proxy?: string;
              auth?: { type: string; username: string; password?: string };
            };
            const passwordRequired = Boolean(r.auth?.password);
            if (passwordRequired) anyPw = true;
            return {
              ...(r.name === undefined ? {} : { name: r.name }),
              hosts: r.hosts,
              action: r.action,
              ...(r.proxy === undefined ? {} : { proxy: r.proxy }),
              ...(r.auth === undefined
                ? {}
                : {
                    auth: {
                      type: r.auth.type,
                      username: r.auth.username,
                      ...(passwordRequired ? { passwordRequired: true } : {}),
                    },
                  }),
            };
          });
          return {
            routes: mapped,
            creds: anyPw ? ("loaded" as const) : undefined,
          };
        };
        if (raw.image !== undefined && raw.checkpoint !== undefined) {
          send(response, 400, {
            error: "invalid_request",
            message: "specify either image or checkpoint, not both",
          });
          return;
        }
        if (raw.image === undefined && raw.checkpoint === undefined) {
          send(response, 400, {
            error: "invalid_request",
            message: "specify either image or checkpoint",
          });
          return;
        }
        let ckptRef: FakeCheckpoint | undefined;
        if (typeof raw.checkpoint === "string") {
          ckptRef =
            fake.checkpoints.get(raw.checkpoint) ??
            [...fake.checkpoints.values()].find((each) => each.name === raw.checkpoint);
          if (!ckptRef) {
            send(response, 404, {
              error: "not_found",
              reason: "checkpoint_not_found",
              message: `checkpoint ${raw.checkpoint} not found`,
            });
            return;
          }
        }
        const routeInit = toRouteMeta(raw.egressRoutes);
        const created: FakeSandbox = {
          id: `sbx-${counter}`,
          image: ckptRef?.image ?? input.image ?? "default",
          labels: input.labels ?? {},
          cpu: ckptRef?.cpu ?? input.cpu ?? 2,
          memoryMib: ckptRef?.memoryMib ?? input.memoryMib ?? 4096,
          autoStopMinutes: input.autoStopMinutes ?? 0,
          autoHibernateMinutes: input.autoHibernateMinutes ?? 0,
          autoDeleteMinutes: input.autoDeleteMinutes ?? null,
          network: input.network ?? { mode: "open", hosts: [] },
          ...(routeInit.routes === undefined ? {} : { egressRoutes: routeInit.routes }),
          ...(routeInit.creds === undefined ? {} : { egressRouteCredentials: routeInit.creds }),
          ...(ckptRef === undefined ? {} : { checkpointId: ckptRef.id }),
          createdAtMs: Date.now() + counter,
          lastActivityAtMs: Date.now(),
          state: raw.start === true ? "started" : "stopped",
          files: new Map(),
          secrets: [],
        };
        if (ckptRef) {
          ckptRef.activeRefs += 1;
          if (created.state === "started") ckptRef.activeMmaps += 1;
        }
        fake.sandboxes.set(created.id, created);
        send(response, 200, summary(created));
        return;
      }
      if (method === "GET" && url.pathname === "/v1/sandboxes") {
        const raw = url.searchParams.getAll("label");
        fake.listFilters.push(raw);
        const malformed = raw.find((filter) => filter.indexOf(":") < 1);
        if (malformed !== undefined) {
          send(response, 400, {
            error: "invalid_request",
            message: `label filter must be key:value, got ${JSON.stringify(malformed)}`,
          });
          return;
        }
        const filters = raw.map((filter) => {
          const split = filter.indexOf(":");
          return [filter.slice(0, split), filter.slice(split + 1)] as const;
        });
        fake.listLimits.push(url.searchParams.get("limit"));
        fake.listIdle.push([url.searchParams.get("idle"), url.searchParams.get("idleForMs")]);
        const idle = url.searchParams.get("idle") === "true";
        const idleForMs = Number(url.searchParams.get("idleForMs") ?? 0);
        const limit = Math.min(Number(url.searchParams.get("limit") ?? 1000), fake.listCap);
        const matched = [...fake.sandboxes.values()]
          .filter((candidate) => filters.every(([key, value]) => candidate.labels[key] === value))
          .filter(
            (candidate) =>
              !idle ||
              (candidate.state === "started" &&
                (candidate.activeOperations ?? 0) === 0 &&
                Date.now() - candidate.lastActivityAtMs >= idleForMs)
          )
          .sort(
            (left, right) =>
              right.createdAtMs - left.createdAtMs ||
              (left.id < right.id ? -1 : left.id > right.id ? 1 : 0)
          );
        send(response, 200, {
          sandboxes: matched.slice(0, limit).map(summary),
          truncated: matched.length > limit,
        });
        return;
      }
      if (method === "POST" && url.pathname === "/v1/secrets/delete") {
        const { names } = JSON.parse((await body(request)).toString()) as { names: string[] };
        const deleted = new Set<string>();
        for (const candidate of fake.sandboxes.values()) {
          for (const secret of candidate.secrets)
            if (names.includes(secret.name)) deleted.add(secret.name);
          candidate.secrets = candidate.secrets.filter((secret) => !names.includes(secret.name));
        }
        send(response, 200, { deletedNames: [...deleted] });
        return;
      }
      if (!sandbox) {
        send(response, 404, {
          error: "not_found",
          reason: "sandbox_not_found",
          message: "sandbox not found",
        });
        return;
      }
      const action = parts[3];
      if (method === "GET" && action === undefined) {
        send(response, 200, summary(sandbox));
      } else if (method === "POST" && action === "fork") {
        const { host, labels } = JSON.parse((await body(request)).toString());
        send(response, 200, {
          sandboxes: [{ ...summary(sandbox), id: `${host}.child`, forkedFrom: sandbox.id, labels }],
        });
      } else if (method === "POST" && action === "reset") {
        const req = JSON.parse((await body(request)).toString() || "{}") as {
          checkpoint?: string;
        };
        let target: FakeCheckpoint | undefined;
        if (req.checkpoint !== undefined) {
          target =
            fake.checkpoints.get(req.checkpoint) ??
            [...fake.checkpoints.values()].find((each) => each.name === req.checkpoint);
          if (!target) {
            send(response, 404, {
              error: "not_found",
              reason: "checkpoint_not_found",
              message: `checkpoint ${req.checkpoint} not found`,
            });
            return;
          }
        } else if (sandbox.checkpointId !== undefined) {
          target = fake.checkpoints.get(sandbox.checkpointId);
        }
        fake.resetCalls.push({
          id: sandbox.id,
          ...(req.checkpoint === undefined ? {} : { checkpoint: req.checkpoint }),
        });
        if (sandbox.checkpointId && sandbox.checkpointId !== target?.id) {
          const old = fake.checkpoints.get(sandbox.checkpointId);
          if (old) {
            old.activeRefs = Math.max(0, old.activeRefs - 1);
            if (sandbox.state === "started") old.activeMmaps = Math.max(0, old.activeMmaps - 1);
          }
        }
        if (target && sandbox.checkpointId !== target.id) {
          target.activeRefs += 1;
          target.activeMmaps += 1;
          sandbox.checkpointId = target.id;
        } else if (target && sandbox.state !== "started") {
          target.activeMmaps += 1;
        }
        sandbox.files.clear();
        sandbox.hibernated = false;
        sandbox.state = "started";
        sandbox.lastActivityAtMs = Date.now();
        fake.events.push({
          type: "reset",
          sandboxId: sandbox.id,
          labels: { ...sandbox.labels },
          atMs: Date.now(),
        });
        send(response, 200, summary(sandbox));
      } else if (method === "PATCH" && action === undefined) {
        const patch = JSON.parse((await body(request)).toString()) as Partial<FakeSandbox> & {
          dropUnreachableSecrets?: boolean;
        };
        if (patch.dropUnreachableSecrets && !patch.network) {
          send(response, 400, {
            error: "invalid_request",
            message: "dropUnreachableSecrets needs network",
          });
          return;
        }
        if (patch.labels) sandbox.labels = patch.labels;
        if (patch.autoDeleteMinutes !== undefined)
          sandbox.autoDeleteMinutes = patch.autoDeleteMinutes;
        if (patch.autoHibernateMinutes !== undefined)
          sandbox.autoHibernateMinutes = patch.autoHibernateMinutes;
        if (patch.autoStopMinutes !== undefined) sandbox.autoStopMinutes = patch.autoStopMinutes;
        if ("egressRoutes" in patch) {
          const rawRoutes = (patch as { egressRoutes?: unknown }).egressRoutes;
          if (rawRoutes === null || (Array.isArray(rawRoutes) && rawRoutes.length === 0)) {
            delete sandbox.egressRoutes;
            delete sandbox.egressRouteCredentials;
          } else if (Array.isArray(rawRoutes)) {
            let anyPw = false;
            sandbox.egressRoutes = rawRoutes.map((route) => {
              const r = route as {
                name?: string;
                hosts: string[];
                action: "direct" | "proxy";
                proxy?: string;
                auth?: { type: string; username: string; password?: string };
              };
              const passwordRequired = Boolean(r.auth?.password);
              if (passwordRequired) anyPw = true;
              return {
                ...(r.name === undefined ? {} : { name: r.name }),
                hosts: r.hosts,
                action: r.action,
                ...(r.proxy === undefined ? {} : { proxy: r.proxy }),
                ...(r.auth === undefined
                  ? {}
                  : {
                      auth: {
                        type: r.auth.type,
                        username: r.auth.username,
                        ...(passwordRequired ? { passwordRequired: true } : {}),
                      },
                    }),
              };
            });
            if (anyPw) sandbox.egressRouteCredentials = "loaded";
            else delete sandbox.egressRouteCredentials;
          }
        }
        if (patch.network) {
          const network = patch.network;
          const reaches = (host: string) =>
            network.mode === "open" ||
            (network.mode === "allowlist" && network.hosts.includes(host));
          const unreachable = sandbox.secrets.filter((secret) => !secret.hosts.some(reaches));
          if (unreachable.length > 0 && !patch.dropUnreachableSecrets) {
            send(response, 400, {
              error: "invalid_request",
              message: `the new network reaches none of the hosts of secret ${unreachable.map((secret) => secret.name).join(", ")}; remove it first, or add dropUnreachableSecrets to remove it in the same call`,
            });
            return;
          }
          sandbox.network = network;
          sandbox.secrets = sandbox.secrets.filter((secret) => !unreachable.includes(secret));
          if (patch.dropUnreachableSecrets) {
            send(response, 200, {
              ...summary(sandbox),
              droppedSecrets: unreachable.map((secret) => secret.name),
            });
            return;
          }
        }
        send(response, 200, summary(sandbox));
      } else if (method === "DELETE" && action === undefined) {
        if (sandbox.checkpointId) {
          const ckpt = fake.checkpoints.get(sandbox.checkpointId);
          if (ckpt) {
            ckpt.activeRefs = Math.max(0, ckpt.activeRefs - 1);
            if (sandbox.state === "started") ckpt.activeMmaps = Math.max(0, ckpt.activeMmaps - 1);
          }
        }
        fake.sandboxes.delete(sandbox.id);
        send(response, 200, { deleted: true });
      } else if (
        method === "POST" &&
        action === "start" &&
        sandbox.state !== "started" &&
        fake.draining?.strict
      ) {
        send(response, 409, {
          error: "draining",
          message: "kumobad is draining strictly and starts no stopped sandboxes",
        });
      } else if (
        method === "POST" &&
        action === "start" &&
        sandbox.state !== "started" &&
        running(fake) >= fake.maxRunning
      ) {
        capacityExhausted(response);
      } else if (
        method === "POST" &&
        (action === "stop" || action === "hibernate") &&
        url.searchParams.has("ifIdleForMs")
      ) {
        const idleForMs = Number(url.searchParams.get("ifIdleForMs"));
        fake.stopIdle.push(url.searchParams.get("ifIdleForMs"));
        if (
          sandbox.state === "started" &&
          ((sandbox.activeOperations ?? 0) > 0 || Date.now() - sandbox.lastActivityAtMs < idleForMs)
        ) {
          send(response, 409, {
            error: "not_idle",
            message:
              "the sandbox has open operations or was active recently, so it was left running",
          });
        } else {
          sandbox.state = "stopped";
          if (action === "hibernate") sandbox.hibernated = true;
          send(response, 200, summary(sandbox));
        }
      } else if (method === "POST" && (action === "start" || action === "stop")) {
        sandbox.state = action === "start" ? "started" : "stopped";
        send(response, 200, summary(sandbox));
      } else if (method === "PUT" && action === "secrets") {
        const input = JSON.parse((await body(request)).toString()) as {
          secrets: { name: string; envVars: string[]; hosts: string[] }[];
        };
        sandbox.secrets = input.secrets;
        send(response, 200, { mountedEnvVars: input.secrets.flatMap((secret) => secret.envVars) });
      } else if (method === "POST" && action === "preview") {
        const { port } = JSON.parse((await body(request)).toString()) as { port: number };
        const token = `token-${String(port)}`;
        const domain = fake.previewWildcardDomain;
        send(response, 200, {
          ...link(fake, `/v1/preview/${token}/`),
          token,
          proxyPath: `/v1/sandboxes/${sandbox.id}/ports/${String(port)}/proxy/`,
          ...(domain === undefined
            ? {}
            : {
                wildcardUrl: `https://${String(port)}-${sandbox.id}.${domain}/`,
                bootstrapUrl: `https://${String(port)}-${sandbox.id}.${domain}/_kumoba/auth?token=${token}`,
              }),
          expiresAtMs: Date.now() + 60_000,
        });
      } else if (action === "browser") {
        const raw = (await body(request)).toString();
        fake.browserActions.push({
          method,
          path: parts.slice(4).join("/") + url.search,
          body: raw ? JSON.parse(raw) : null,
        });
        const tab = { id: "A", title: "Test", url: "about:blank", active: true };
        send(
          response,
          200,
          parts[4] === "snapshot"
            ? { tabId: "A", elements: [], truncated: false }
            : parts.length === 5 && parts[4] === "tabs"
              ? method === "GET"
                ? { tabs: [tab] }
                : tab
              : { ok: true, tabId: "A" }
        );
      } else if (action === "desktop" && parts[4] !== undefined && !fake.desktopRoutes) {
        send(response, 404, { error: "not_found", message: "route not found" });
      } else if (action === "desktop" && parts[4] !== undefined) {
        const raw = method === "POST" ? (await body(request)).toString() : "";
        const asked = raw ? (JSON.parse(raw) as Record<string, unknown>) : {};
        fake.desktopActions.push({
          id: sandbox.id,
          action: parts[4],
          query: url.search,
          body: asked,
        });
        if (parts[4] === "screenshot") {
          response.writeHead(200, { "content-type": "image/png", "x-kumoba-state-id": "frame" });
          response.end(fakePng(1024, 768));
        } else if (parts[4] === "actions" && Array.isArray(asked.actions)) {
          send(response, 200, {
            total: asked.actions.length,
            executed: asked.actions.length,
            stateId: null,
          });
        } else if (parts[4] === "ui-tree") {
          send(response, 200, {
            stateId: "tree",
            elements: [
              {
                role: "frame",
                name: "Terminal",
                center: { x: 300, y: 200 },
                bounds: { x: 0, y: 0, width: 600, height: 400 },
                depth: 0,
              },
              {
                role: "push button",
                name: 'Say "hi"',
                center: { x: 40, y: 35 },
                bounds: { x: 20, y: 30, width: 40, height: 10 },
                depth: 1,
              },
            ],
            truncated: true,
          });
        } else send(response, 200, asked);
      } else if (method === "POST" && action === "desktop") {
        const asked = JSON.parse((await body(request)).toString()) as {
          ttlSeconds: number;
          viewer?: string;
          width?: number;
          height?: number;
        };
        fake.desktopRequests.push(asked);
        if (asked.width !== undefined && fake.desktopWithoutSize) {
          send(response, 400, {
            error: "invalid_request",
            message: "invalid request body: unknown field `width`",
          });
          return;
        }
        const wanted =
          asked.width === undefined || asked.height === undefined
            ? undefined
            : { width: asked.width, height: asked.height };
        const current = fake.desktopSize;
        if (
          current !== undefined &&
          wanted !== undefined &&
          (current.width !== wanted.width || current.height !== wanted.height)
        ) {
          send(response, 409, {
            error: "conflict",
            reason: "desktop_size",
            message: `the desktop is running at ${current.width}x${current.height}, not ${wanted.width}x${wanted.height}`,
          });
          return;
        }
        const size = current ?? wanted;
        const vnc =
          fake.desktop === "linux-vnc-only" || (fake.desktop === "linux" && asked.viewer === "vnc");
        const started =
          fake.desktop === "macos"
            ? { processes: { view: true } }
            : fake.desktopGarbled
              ? { processes: null }
              : {
                  processes: {
                    xvfb: true,
                    xfce4: true,
                    x11vnc: true,
                    novnc: true,
                    view: !vnc,
                    watch: !vnc,
                  },
                  ...(fake.desktopPainted === undefined ? {} : { painted: fake.desktopPainted }),
                  ...(size ?? {}),
                  ...(fake.desktopPainted === false
                    ? {
                        warning:
                          "the desktop did not draw within 20 s; take a screenshot to see whether it is still starting",
                      }
                    : {}),
                };
        if (vnc) {
          send(response, 200, {
            ...link(
              fake,
              "/v1/preview/token-6080/vnc.html?autoconnect=1&resize=remote&path=v1%2Fpreview%2Ftoken-6080%2F"
            ),
            expiresAtMs: Date.now() + asked.ttlSeconds * 1000,
            viewer: "vnc",
            ...started,
          });
          return;
        }
        send(response, 200, {
          ...link(fake, `/v1/preview/token-${fake.desktop === "macos" ? "host" : "6090"}/`),
          expiresAtMs: Date.now() + asked.ttlSeconds * 1000,
          viewer: "stream",
          ...started,
          ...(fake.watchLinks
            ? (({ url, path }) => ({ watchUrl: url, watchPath: path }))(
                link(fake, "/v1/preview/token-watch/")
              )
            : {}),
        });
      } else if (method === "POST" && action === "exec") {
        const call = JSON.parse((await body(request)).toString()) as Omit<
          FakeExecCall,
          "sandboxId"
        >;
        const exec = { sandboxId: sandbox.id, ...call };
        fake.execs.push(exec);
        const reply = fake.onExec(exec);
        if ("cut" in reply) {
          cutStream(response, reply, []);
          return;
        }
        response.writeHead(200, { "content-type": "application/x-ndjson" });
        if ("error" in reply) {
          response.end(`${JSON.stringify(errorEvent(reply))}\n`);
          return;
        }
        const lines = [
          ...(reply.stdout
            ? [{ type: "stdout", data: Buffer.from(reply.stdout).toString("base64") }]
            : []),
          ...(reply.stderr
            ? [{ type: "stderr", data: Buffer.from(reply.stderr).toString("base64") }]
            : []),
          {
            type: "exit",
            exitCode: reply.timedOut ? null : (reply.exitCode ?? 0),
            timedOut: reply.timedOut ?? false,
            ...(reply.signal !== undefined ? { signal: reply.signal } : {}),
          },
        ];
        response.end(lines.map((line) => `${JSON.stringify(line)}\n`).join(""));
      } else if (action === "files" && parts[4] === "list") {
        const directoryPath = url.searchParams.get("path") ?? "/";
        const prefix = `${directoryPath.replace(/\/$/, "")}/`;
        const names = new Map<string, { kind: string; size: number }>();
        for (const [filePath, content] of sandbox.files) {
          if (!filePath.startsWith(prefix)) continue;
          const [name, ...rest] = filePath.slice(prefix.length).split("/");
          if (name)
            names.set(
              name,
              rest.length > 0
                ? { kind: "directory", size: 0 }
                : { kind: "file", size: content.length }
            );
        }
        send(response, 200, {
          entries: [...names]
            .map(([name, entry]) => ({ name, ...entry }))
            .sort((a, b) => a.name.localeCompare(b.name)),
        });
      } else if (action === "files" && method === "PUT") {
        const filePath = url.searchParams.get("path") ?? "";
        sandbox.files.set(filePath, await body(request));
        if (fake.uploadCut) {
          response.writeHead(200, { "content-type": "application/json", "content-length": "50" });
          response.write("{", () => response.destroy());
          return;
        }
        send(response, 200, { written: sandbox.files.get(filePath)?.length });
      } else if (action === "files" && method === "GET") {
        const content = sandbox.files.get(url.searchParams.get("path") ?? "");
        if (!content) {
          send(response, 422, { error: "guest_error", message: "No such file or directory" });
          return;
        }
        const cut = fake.downloadCut;
        response.on("close", () => {
          fake.downloadsClosed += 1;
        });
        response.writeHead(200, {
          "content-type": "application/octet-stream",
          "x-file-size": String(content.length),
          ...(cut && cut.finish !== "end" ? { "content-length": String(content.length) } : {}),
        });
        response.write(content.subarray(0, cut?.bytes ?? content.length), () => {
          if (cut?.finish === "abort") response.destroy();
          else if (cut?.finish !== "hang") response.end();
        });
      } else {
        send(response, 404, { error: "not_found", message: "route not found" });
      }
    })().catch(() => response.destroy());
  });
  server.on("upgrade", (request, socket, head) => {
    if (
      request.headers.authorization !== `Bearer ${fake.token}` ||
      !/^\/v1\/sandboxes\/[^/]+\/shell$/.test(request.url ?? "")
    ) {
      socket.end("HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n");
      return;
    }
    let skip = Number(request.headers["content-length"] ?? 0);
    const parser = new FrameParser();
    const headers = Buffer.from(
      "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: kumoba-shell.v1\r\n\r\n"
    );
    socket.on("end", () => socket.destroy());
    socket.write(Buffer.concat([headers, fake.shellHead]));
    const handle = (chunk: Buffer) => {
      const rest = chunk.subarray(Math.min(skip, chunk.length));
      skip -= chunk.length - rest.length;
      for (const frame of parser.push(rest)) {
        if (frame.type === "data") {
          socket.write(
            encodeFrame({ type: "data", data: Buffer.from(frame.data.toString().toUpperCase()) })
          );
        } else if (frame.type === "eof") {
          if (fake.shellDrop) socket.destroy();
          else socket.end(encodeFrame({ type: "exit", code: 3 }));
        }
      }
    };
    request.on("data", (chunk: Buffer) => {
      skip -= chunk.length;
    });
    request.on("end", () => {
      if (head.length > 0) handle(head);
      socket.on("data", handle);
    });
  });
  await new Promise<void>((resolve) => server.listen(socketPath, resolve));
  const forward = (each: Server): Server =>
    each
      .on("request", (request: IncomingMessage, response: ServerResponse) =>
        server.emit("request", request, response)
      )
      .on("upgrade", (request: IncomingMessage, socket: Duplex, head: Buffer) =>
        server.emit("upgrade", request, socket, head)
      );
  const pem = (name: string) => readFileSync(new URL(`./fixtures/tls/${name}`, import.meta.url));
  const identity = { cert: pem("server.pem"), key: pem("server-key.pem") };
  const tcps = [
    forward(createServer()),
    forward(createTlsServer(identity)),
    forward(
      createTlsServer({
        ...identity,
        ca: pem("ca.pem"),
        requestCert: true,
        rejectUnauthorized: false,
      })
    ).on("secureConnection", (socket: TLSSocket) => {
      if (socket.authorized) return;
      const presented = Object.keys(socket.getPeerCertificate()).length > 0;
      fake.tlsRefusals.push(
        presented
          ? `untrusted client certificate: ${String(socket.authorizationError)}`
          : "no client certificate"
      );
      socket.destroy();
    }),
  ];
  const urls: string[] = [];
  for (const [index, each] of tcps.entries()) {
    await new Promise<void>((resolve) => each.listen(0, "127.0.0.1", resolve));
    const address = each.address();
    if (address === null || typeof address === "string") throw new Error("no tcp address");
    urls.push(`${index === 0 ? "http" : "https"}://127.0.0.1:${String(address.port)}`);
  }
  [fake.httpUrl, fake.httpsUrl, fake.mtlsUrl] = urls as [string, string, string];
  return fake;
}
