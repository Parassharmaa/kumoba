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
  paused?: boolean;
  autoDeleteMinutes: number | null;
  maxLifetimeSeconds?: number;
  leaseSeconds?: number;
  deleteOnExpiry?: boolean;
  expiresAtMs?: number;
  leaseExpiresAtMs?: number;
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
  files: Map<string, Buffer>;
  secrets: { name: string; envVars: string[]; hosts: string[] }[];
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

export type FakeKumobad = {
  url: string;
  httpUrl: string;
  httpsUrl: string;
  mtlsUrl: string;
  tlsRefusals: string[];
  previewUrl: string | null | undefined;
  token: string;
  sandboxes: Map<string, FakeSandbox>;
  pools: Map<
    string,
    {
      name: string;
      image: string;
      cpu: number;
      memoryMib: number;
      network: { mode: string; hosts: string[] };
      labels: Record<string, string>;
      autoStopMinutes: number;
      autoHibernateMinutes: number;
      autoDeleteMinutes: number | null;
      maxLifetimeSeconds?: number;
      leaseSeconds?: number;
      deleteOnExpiry?: boolean;
      minWarm: number;
      maxWarm: number;
      warmState: "running" | "paused";
      readyIds: string[];
    }
  >;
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
    token: "fake-token-0123456789abcdef0123456789",
    sandboxes: new Map(),
    pools: new Map(),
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
      if (request.headers.authorization !== `Bearer ${fake.token}`) {
        send(response, 401, { error: "unauthorized" });
        return;
      }
      const url = new URL(request.url ?? "/", "http://fake");
      const parts = url.pathname.split("/").filter(Boolean);
      const method = request.method ?? "GET";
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
        const routeInit = toRouteMeta(raw.egressRoutes);
        const now = Date.now() + counter;
        const created: FakeSandbox = {
          id: `sbx-${counter}`,
          image: input.image ?? "default",
          labels: input.labels ?? {},
          cpu: input.cpu ?? 2,
          memoryMib: input.memoryMib ?? 4096,
          autoStopMinutes: input.autoStopMinutes ?? 0,
          autoHibernateMinutes: input.autoHibernateMinutes ?? 0,
          autoDeleteMinutes: input.autoDeleteMinutes ?? null,
          ...(input.maxLifetimeSeconds === undefined
            ? {}
            : {
                maxLifetimeSeconds: input.maxLifetimeSeconds,
                expiresAtMs: now + input.maxLifetimeSeconds * 1000,
              }),
          ...(input.leaseSeconds === undefined
            ? {}
            : {
                leaseSeconds: input.leaseSeconds,
                leaseExpiresAtMs: now + input.leaseSeconds * 1000,
              }),
          ...(input.deleteOnExpiry ? { deleteOnExpiry: true } : {}),
          network: input.network ?? { mode: "open", hosts: [] },
          ...(routeInit.routes === undefined ? {} : { egressRoutes: routeInit.routes }),
          ...(routeInit.creds === undefined ? {} : { egressRouteCredentials: routeInit.creds }),
          createdAtMs: now,
          lastActivityAtMs: Date.now(),
          state: raw.start === true ? "started" : "stopped",
          files: new Map(),
          secrets: [],
        };
        fake.sandboxes.set(created.id, created);
        send(response, 200, summary(created));
        return;
      }
      if (method === "POST" && url.pathname === "/v1/sandboxes/renew-leases") {
        const req = JSON.parse((await body(request)).toString()) as {
          ids: string[];
          leaseSeconds?: number;
        };
        const renewed: { id: string; leaseExpiresAtMs: number }[] = [];
        const failed: { id: string; status: number; error: string; message: string }[] = [];
        for (const id of req.ids) {
          const target = fake.sandboxes.get(id);
          if (!target) {
            failed.push({
              id,
              status: 404,
              error: "not_found",
              message: `sandbox ${id} not found`,
            });
            continue;
          }
          const secs = req.leaseSeconds ?? target.leaseSeconds;
          if (secs === undefined) {
            failed.push({
              id,
              status: 400,
              error: "invalid_request",
              message: "sandbox has no leaseSeconds",
            });
            continue;
          }
          target.leaseSeconds = secs;
          target.leaseExpiresAtMs = Date.now() + secs * 1000;
          renewed.push({ id, leaseExpiresAtMs: target.leaseExpiresAtMs });
        }
        send(response, 200, { renewed, failed });
        return;
      }
      if (method === "POST" && url.pathname === "/v1/sandboxes/batch") {
        const req = JSON.parse((await body(request)).toString()) as {
          action: string;
          ids?: string[];
          count?: number;
          items?: {
            labels?: Record<string, string>;
            maxLifetimeSeconds?: number;
            leaseSeconds?: number;
            deleteOnExpiry?: boolean;
          }[];
          image?: string;
          labels?: Record<string, string>;
          cpu?: number;
          memoryMib?: number;
          autoStopMinutes?: number;
          autoHibernateMinutes?: number;
          autoDeleteMinutes?: number | null;
          maxLifetimeSeconds?: number;
          leaseSeconds?: number;
          deleteOnExpiry?: boolean;
          network?: { mode: string; hosts: string[] };
          start?: boolean;
        };
        if (req.action === "create") {
          const count = req.count ?? req.items?.length ?? 0;
          const sandboxes: unknown[] = [];
          const succeeded: unknown[] = [];
          for (let i = 0; i < count; i += 1) {
            counter += 1;
            const item = req.items?.[i];
            const now = Date.now() + counter;
            const maxLife = item?.maxLifetimeSeconds ?? req.maxLifetimeSeconds;
            const lease = item?.leaseSeconds ?? req.leaseSeconds;
            const delExp = item?.deleteOnExpiry ?? req.deleteOnExpiry;
            const created: FakeSandbox = {
              id: `sbx-${counter}`,
              image: req.image ?? "default",
              labels: { ...(req.labels ?? {}), ...(item?.labels ?? {}) },
              cpu: req.cpu ?? 2,
              memoryMib: req.memoryMib ?? 4096,
              autoStopMinutes: req.autoStopMinutes ?? 0,
              autoHibernateMinutes: req.autoHibernateMinutes ?? 0,
              autoDeleteMinutes: req.autoDeleteMinutes ?? null,
              ...(maxLife === undefined
                ? {}
                : { maxLifetimeSeconds: maxLife, expiresAtMs: now + maxLife * 1000 }),
              ...(lease === undefined
                ? {}
                : { leaseSeconds: lease, leaseExpiresAtMs: now + lease * 1000 }),
              ...(delExp ? { deleteOnExpiry: true } : {}),
              network: req.network ?? { mode: "open", hosts: [] },
              createdAtMs: now,
              lastActivityAtMs: now,
              state: req.start ? "started" : "stopped",
              files: new Map(),
              secrets: [],
            };
            fake.sandboxes.set(created.id, created);
            const sum = summary(created);
            sandboxes.push(sum);
            succeeded.push({ index: i, id: created.id, sandbox: sum });
          }
          send(response, 200, { action: "create", sandboxes, succeeded, failed: [] });
          return;
        }
        const ids = req.ids ?? [];
        const sandboxes: unknown[] = [];
        const succeeded: unknown[] = [];
        const failed: unknown[] = [];
        for (const [index, id] of ids.entries()) {
          const target = fake.sandboxes.get(id);
          if (!target) {
            failed.push({
              index,
              id,
              status: 404,
              error: "not_found",
              message: `sandbox ${id} not found`,
            });
            continue;
          }
          if (req.action === "delete") {
            fake.sandboxes.delete(id);
            succeeded.push({ index, id, deleted: true });
          } else {
            if (req.action === "start") target.state = "started";
            else if (req.action === "stop") target.state = "stopped";
            else if (req.action === "hibernate") {
              target.state = "stopped";
              target.hibernated = true;
            } else if (req.action === "pause") target.paused = true;
            else if (req.action === "resume") {
              target.paused = false;
              target.hibernated = false;
              target.state = "started";
            }
            const sum = summary(target);
            sandboxes.push(sum);
            succeeded.push({ index, id, sandbox: sum });
          }
        }
        send(response, 200, {
          action: req.action,
          ...(sandboxes.length > 0 ? { sandboxes } : {}),
          succeeded,
          failed,
        });
        return;
      }
      if (method === "DELETE" && url.pathname === "/v1/sandboxes") {
        const raw = url.searchParams.getAll("label");
        if (raw.length === 0) {
          send(response, 400, {
            error: "invalid_request",
            message: "at least one label filter is required for bulk delete",
          });
          return;
        }
        const filters = raw.map((filter) => {
          const split = filter.indexOf(":");
          return [filter.slice(0, split), filter.slice(split + 1)] as const;
        });
        const dryRun = url.searchParams.get("dryRun") === "true";
        const deleted: string[] = [];
        for (const candidate of [...fake.sandboxes.values()]) {
          if (filters.every(([key, value]) => candidate.labels[key] === value)) {
            deleted.push(candidate.id);
            if (!dryRun) fake.sandboxes.delete(candidate.id);
          }
        }
        send(response, 200, { deleted, failed: [], dryRun });
        return;
      }
      if (url.pathname === "/v1/pools" && method === "POST") {
        const raw = JSON.parse((await body(request)).toString()) as {
          name: string;
          image?: string;
          cpu?: number;
          memoryMib?: number;
          network?: { mode: string; hosts: string[] };
          labels?: Record<string, string>;
          autoStopMinutes?: number;
          autoHibernateMinutes?: number;
          autoDeleteMinutes?: number | null;
          maxLifetimeSeconds?: number;
          leaseSeconds?: number;
          deleteOnExpiry?: boolean;
          minWarm: number;
          maxWarm?: number;
          warmState?: "running" | "paused";
        };
        const readyIds: string[] = [];
        for (let i = 0; i < raw.minWarm; i += 1) {
          counter += 1;
          const now = Date.now() + counter;
          const warm: FakeSandbox = {
            id: `sbx-${counter}`,
            image: raw.image ?? "default",
            labels: { ...(raw.labels ?? {}) },
            cpu: raw.cpu ?? 2,
            memoryMib: raw.memoryMib ?? 4096,
            autoStopMinutes: 0,
            autoHibernateMinutes: 0,
            autoDeleteMinutes: null,
            network: raw.network ?? { mode: "open", hosts: [] },
            createdAtMs: now,
            lastActivityAtMs: now,
            state: "started",
            ...(raw.warmState === "paused" ? { paused: true } : {}),
            files: new Map(),
            secrets: [],
          };
          fake.sandboxes.set(warm.id, warm);
          readyIds.push(warm.id);
        }
        const pool = {
          name: raw.name,
          image: raw.image ?? "default",
          cpu: raw.cpu ?? 2,
          memoryMib: raw.memoryMib ?? 4096,
          network: raw.network ?? { mode: "open", hosts: [] },
          labels: raw.labels ?? {},
          autoStopMinutes: raw.autoStopMinutes ?? 0,
          autoHibernateMinutes: raw.autoHibernateMinutes ?? 0,
          autoDeleteMinutes: raw.autoDeleteMinutes ?? null,
          ...(raw.maxLifetimeSeconds === undefined
            ? {}
            : { maxLifetimeSeconds: raw.maxLifetimeSeconds }),
          ...(raw.leaseSeconds === undefined ? {} : { leaseSeconds: raw.leaseSeconds }),
          ...(raw.deleteOnExpiry ? { deleteOnExpiry: true } : {}),
          minWarm: raw.minWarm,
          maxWarm: raw.maxWarm ?? raw.minWarm,
          warmState: raw.warmState ?? "running",
          readyIds,
        };
        fake.pools.set(pool.name, pool);
        const { readyIds: _ids, ...rest } = pool;
        send(response, 200, { ...rest, ready: readyIds.length, warming: 0 });
        return;
      }
      if (url.pathname === "/v1/pools" && method === "GET") {
        const pools = [...fake.pools.values()].map(({ readyIds, ...rest }) => ({
          ...rest,
          ready: readyIds.length,
          warming: 0,
        }));
        send(response, 200, { pools });
        return;
      }
      if (parts[0] === "v1" && parts[1] === "pools" && parts[2]) {
        const poolName = decodeURIComponent(parts[2]);
        const pool = fake.pools.get(poolName);
        if (!pool) {
          send(response, 404, {
            error: "not_found",
            reason: "pool_not_found",
            message: `pool ${poolName} not found`,
          });
          return;
        }
        if (method === "GET" && parts[3] === undefined) {
          const { readyIds, ...rest } = pool;
          send(response, 200, { ...rest, ready: readyIds.length, warming: 0 });
          return;
        }
        if (method === "DELETE" && parts[3] === undefined) {
          const removedWarm = pool.readyIds.length;
          for (const id of pool.readyIds) fake.sandboxes.delete(id);
          fake.pools.delete(poolName);
          send(response, 200, { deleted: true, name: poolName, removedWarm });
          return;
        }
        if (method === "POST" && parts[3] === "claim") {
          const raw = JSON.parse((await body(request)).toString() || "{}") as {
            labels?: Record<string, string>;
            maxLifetimeSeconds?: number;
            leaseSeconds?: number;
            deleteOnExpiry?: boolean;
            fallbackCreate?: boolean;
          };
          const warmId = pool.readyIds.shift();
          const now = Date.now();
          const target = warmId ? fake.sandboxes.get(warmId) : undefined;
          if (target) {
            target.labels = { ...pool.labels, ...(raw.labels ?? {}) };
            target.paused = false;
            const maxLife = raw.maxLifetimeSeconds ?? pool.maxLifetimeSeconds;
            const lease = raw.leaseSeconds ?? pool.leaseSeconds;
            if (maxLife !== undefined) {
              target.maxLifetimeSeconds = maxLife;
              target.expiresAtMs = now + maxLife * 1000;
            }
            if (lease !== undefined) {
              target.leaseSeconds = lease;
              target.leaseExpiresAtMs = now + lease * 1000;
            }
            if (raw.deleteOnExpiry ?? pool.deleteOnExpiry) target.deleteOnExpiry = true;
            send(response, 200, { ...summary(target), pool: poolName, warm: true });
            return;
          }
          if (raw.fallbackCreate === false) {
            send(response, 409, {
              error: "pool_empty",
              message: `pool ${poolName} has no ready warm sandboxes`,
            });
            return;
          }
          counter += 1;
          const maxLife = raw.maxLifetimeSeconds ?? pool.maxLifetimeSeconds;
          const lease = raw.leaseSeconds ?? pool.leaseSeconds;
          const created: FakeSandbox = {
            id: `sbx-${counter}`,
            image: pool.image,
            labels: { ...pool.labels, ...(raw.labels ?? {}) },
            cpu: pool.cpu,
            memoryMib: pool.memoryMib,
            autoStopMinutes: pool.autoStopMinutes,
            autoHibernateMinutes: pool.autoHibernateMinutes,
            autoDeleteMinutes: pool.autoDeleteMinutes,
            ...(maxLife === undefined
              ? {}
              : { maxLifetimeSeconds: maxLife, expiresAtMs: now + maxLife * 1000 }),
            ...(lease === undefined
              ? {}
              : { leaseSeconds: lease, leaseExpiresAtMs: now + lease * 1000 }),
            ...((raw.deleteOnExpiry ?? pool.deleteOnExpiry) ? { deleteOnExpiry: true } : {}),
            network: pool.network,
            createdAtMs: now,
            lastActivityAtMs: now,
            state: "started",
            files: new Map(),
            secrets: [],
          };
          fake.sandboxes.set(created.id, created);
          send(response, 200, { ...summary(created), pool: poolName, warm: false });
          return;
        }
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
        if ("maxLifetimeSeconds" in patch) {
          const val = (patch as { maxLifetimeSeconds?: number | null }).maxLifetimeSeconds;
          if (val === null) {
            delete sandbox.maxLifetimeSeconds;
            delete sandbox.expiresAtMs;
          } else if (val !== undefined) {
            sandbox.maxLifetimeSeconds = val;
            sandbox.expiresAtMs = Date.now() + val * 1000;
          }
        }
        if ("leaseSeconds" in patch) {
          const val = (patch as { leaseSeconds?: number | null }).leaseSeconds;
          if (val === null) {
            delete sandbox.leaseSeconds;
            delete sandbox.leaseExpiresAtMs;
          } else if (val !== undefined) {
            sandbox.leaseSeconds = val;
            sandbox.leaseExpiresAtMs = Date.now() + val * 1000;
          }
        }
        if (patch.deleteOnExpiry !== undefined) sandbox.deleteOnExpiry = patch.deleteOnExpiry;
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
        send(response, 200, {
          ...link(fake, `/v1/preview/token-${String(port)}/`),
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
