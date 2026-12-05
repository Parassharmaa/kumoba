import { readFileSync } from "node:fs";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import { type AddressInfo, createServer as createNetServer, type Socket } from "node:net";
import { Readable } from "node:stream";
import { afterEach, describe, expect, it } from "vitest";
import type { CommandSpec } from "../src/cli-args.js";
import { VERSION } from "../src/cli-errors.js";
import { Capture, jsonText, type McpIo, McpServer, mcpMain, serve, tools } from "../src/mcp.js";

type Json = Record<string, unknown>;

type Case = {
  name: string;
  request?: unknown;
  line?: string;
  env?: Record<string, string>;
  unreachable?: boolean;
  response?: {
    status: number;
    headers?: Record<string, string>;
    body?: unknown;
    bodyBase64?: string;
  };
  sent?: Json;
  prefixes?: Record<string, string>;
  reply: unknown;
};

const fixture = (name: string): unknown =>
  JSON.parse(readFileSync(new URL(`./fixtures/${name}`, import.meta.url), "utf8"));
const catalog = fixture("commands.json") as { commands: CommandSpec[] };
const sharedTools = fixture("mcp-tools.json") as { tools: unknown; toolsWithSandbox: unknown };
const cases = (fixture("mcp.json") as { cases: Case[] }).cases;

let servers: { close: (done: () => void) => void }[] = [];
let sockets = new Set<Socket>();

afterEach(async () => {
  for (const socket of sockets) socket.destroy();
  sockets = new Set();
  await Promise.all(
    servers.map((server) => new Promise((resolve) => server.close(() => resolve(undefined))))
  );
  servers = [];
});

async function listen(server: Server | ReturnType<typeof createNetServer>): Promise<string> {
  server.on("connection", (socket: Socket) => sockets.add(socket));
  servers.push(server);
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  return `http://127.0.0.1:${String((server.address() as AddressInfo).port)}`;
}

async function fakeDaemon(test: Case): Promise<{ url: string; sent: Json[] }> {
  const sent: Json[] = [];
  const handler = async (request: IncomingMessage, response: ServerResponse) => {
    const chunks: Buffer[] = [];
    for await (const chunk of request) chunks.push(chunk as Buffer);
    const body = Buffer.concat(chunks);
    if (request.url === "/v1/commands") {
      response.end(JSON.stringify({ version: "fake", ...catalog }));
      return;
    }
    const record: Json = { method: request.method, path: request.url };
    if (body.length > 0) {
      record.body =
        request.headers["content-type"] === "application/json"
          ? JSON.parse(body.toString("utf8"))
          : body.toString("utf8");
    }
    sent.push(record);
    const reply = test.response ?? { status: 500 };
    response.writeHead(reply.status, reply.headers ?? {});
    if (reply.bodyBase64 !== undefined) response.end(Buffer.from(reply.bodyBase64, "base64"));
    else if (reply.body === undefined) response.end();
    else response.end(typeof reply.body === "string" ? reply.body : JSON.stringify(reply.body));
  };
  const url = await listen(createServer((request, response) => void handler(request, response)));
  return { url, sent };
}

function filled(value: unknown): unknown {
  if (value === "<tools>") return sharedTools.tools;
  if (value === "<tools-with-sandbox>") return sharedTools.toolsWithSandbox;
  if (typeof value === "string") return value.replaceAll("<version>", VERSION);
  if (Array.isArray(value)) return value.map(filled);
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, filled(item)]));
  }
  return value;
}

function parsedTexts(reply: unknown): void {
  if (Array.isArray(reply)) {
    reply.forEach(parsedTexts);
    return;
  }
  const content = (reply as { result?: { content?: unknown } } | null)?.result?.content;
  if (!Array.isArray(content)) return;
  for (const item of content as Json[]) {
    if (typeof item.text !== "string") continue;
    try {
      const parsed: unknown = JSON.parse(item.text);
      if (parsed && typeof parsed === "object") item.text = parsed;
    } catch {}
  }
}

function pointer(root: unknown, path: string): { parent: Json; key: string } {
  const keys = path.split("/").slice(1);
  const key = keys.pop() as string;
  let parent = root as Json;
  for (const each of keys) parent = parent[each] as Json;
  return { parent, key };
}

describe("kumoba mcp", () => {
  for (const test of cases) {
    it(`matches the shared fixture: ${test.name}`, async () => {
      const daemon = test.unreachable
        ? { url: "unix:///nonexistent/kumobad.sock", sent: [] }
        : await fakeDaemon(test);
      const server = new McpServer(
        { KUMOBA_URL: daemon.url, KUMOBA_TOKEN: "t", ...test.env },
        () => "/nonexistent-home"
      );
      const reply = (await server.answer(test.line ?? JSON.stringify(test.request))) ?? null;
      for (const [path, prefix] of Object.entries(test.prefixes ?? {})) {
        const { parent, key } = pointer(reply, path);
        expect(String(parent[key]).startsWith(prefix)).toBe(true);
        parent[key] = null;
      }
      const expected = filled(test.reply);
      parsedTexts(reply);
      parsedTexts(expected);
      expect(reply).toEqual(expected);
      if (test.sent) expect(daemon.sent.at(-1)).toEqual(test.sent);
    });
  }

  it("builds the shared tool list", () => {
    expect({
      tools: tools(catalog, undefined),
      toolsWithSandbox: tools(catalog, "sbx-1"),
    }).toEqual(sharedTools);
  });

  it("escapes every control character in JSON text", () => {
    const value = { name: "a\u001b[2J\u007f\u009bb " };
    const escaped = jsonText(value);
    expect(escaped).not.toMatch(/\p{Cc}/u);
    expect(escaped).toBe('{"name":"a\\u001b[2J\\u007f\\u009bb "}');
    expect(JSON.parse(escaped)).toEqual(value);
  });

  it("keeps the head and the tail of long output", () => {
    const capture = new Capture();
    for (let index = 0; index < 3; index += 1) capture.push(Buffer.alloc(Capture.HALF, "a"));
    capture.push(Buffer.from("end"));
    const note = `\n... ${String(Capture.HALF + 3)} bytes cut ...\n`;
    const output = capture.text();
    expect(output.includes(note)).toBe(true);
    expect(output.endsWith("aend")).toBe(true);
    expect(output.length).toBe(2 * Capture.HALF + note.length);
    const short = new Capture();
    const word = Buffer.from("hé");
    short.push(word.subarray(0, 2));
    short.push(word.subarray(2));
    expect(short.text()).toBe("hé");
  });

  it("answers every line but a cancelled call", async () => {
    const silent = createNetServer(() => {});
    const url = await listen(silent);
    const lines = [
      '{"jsonrpc":"2.0","id":1,"method":"ping"}',
      "",
      "garbage",
      '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get","arguments":{"id":"x"}}}',
      '{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}',
      '{"jsonrpc":"2.0","method":"notifications/initialized"}',
      '{"jsonrpc":"2.0","id":"3","method":"ping"}',
    ];
    const written: string[] = [];
    await serve(
      new McpServer({ KUMOBA_URL: url, KUMOBA_TOKEN: "t" }, () => "/nonexistent-home"),
      Readable.from([lines.join("\n")]),
      (line) => written.push(line)
    );
    const replies = written
      .join("")
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line) as Json)
      .sort((a, b) => JSON.stringify(a.id).localeCompare(JSON.stringify(b.id)));
    expect(replies).toEqual([
      { jsonrpc: "2.0", id: "3", result: {} },
      { jsonrpc: "2.0", id: 1, result: {} },
      { jsonrpc: "2.0", id: null, error: { code: -32700, message: "Parse error" } },
    ]);
  });

  it("prints its help and refuses arguments", async () => {
    const out: string[] = [];
    const err: string[] = [];
    const io: McpIo = {
      env: {},
      stdout: (chunk) => out.push(String(chunk)),
      stderr: (chunk) => err.push(String(chunk)),
      terminal: { input: Readable.from([]) },
    };
    expect(await mcpMain(["--help"], io)).toBe(0);
    expect(out.join("")).toBe(
      readFileSync(new URL("./fixtures/cli-mcp-help.txt", import.meta.url), "utf8")
    );
    expect(await mcpMain(["extra"], io)).toBe(2);
    expect(err.join("")).toBe(
      "kumoba: mcp takes no arguments [usage]\nhint: run `kumoba mcp` alone; `kumoba mcp --help` shows the arguments\n"
    );
  });
});
