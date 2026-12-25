import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import { createServer as createHttpsServer } from "node:https";
import { type AddressInfo, createServer as createNetServer, type Socket } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Readable } from "node:stream";
import { afterEach, describe, expect, it, vi } from "vitest";
import { z } from "zod";
import type { CommandSpec } from "../src/cli-args.js";
import { VERSION } from "../src/cli-errors.js";
import { Http } from "../src/http.js";
import {
  Capture,
  fileContent,
  fileNote,
  IMAGE_LIMIT,
  imageContent,
  jpegPath,
  jsonContent,
  jsonText,
  type McpIo,
  McpServer,
  mcpMain,
  outputNote,
  replyNote,
  screenshotContent,
  serve,
  TEXT_LIMIT,
  tools,
} from "../src/mcp.js";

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
      const answered = await server.answer(test.line ?? JSON.stringify(test.request));
      const reply: unknown = answered === undefined ? null : JSON.parse(answered);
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

  it("fills the output prefix one byte at a time without concatenating it", () => {
    const capture = new Capture(TEXT_LIMIT / 2);
    const chunk = Buffer.from("x");
    using concat = vi.spyOn(Buffer, "concat");
    for (let index = 0; index < TEXT_LIMIT / 4; index += 1) capture.push(chunk);
    expect(concat.mock.calls.length).toBe(0);
    expect(capture.head.toString()).toBe("x".repeat(TEXT_LIMIT / 4));
  });

  it("only returns written bytes from a fragmented binary file", () => {
    const capture = new Capture(8);
    expect(capture.head.length).toBe(0);
    capture.push(Buffer.from([0xff]));
    capture.push(Buffer.from([0x00]));
    expect(fileContent(capture)).toEqual([{ type: "text", text: '{"base64":"/wA=","bytes":2}' }]);
    capture.push(Buffer.from([1, 2, 3, 4, 5, 6, 7]));
    const binary = fileContent(capture);
    expect(binary[0]?.text).toBe('{"base64":"/wABAg==","bytes":9}');
    expect(binary[1]?.text).toContain("first 4 of 9 bytes");
  });

  it("joins split UTF-8 and counts both partial characters when truncating", () => {
    const fragmented = (value: string) => {
      const capture = new Capture(8);
      for (const byte of Buffer.from(value)) capture.push(Buffer.from([byte]));
      expect(capture.readable()).toBe(true);
      expect(capture.total()).toBe(Buffer.byteLength(value));
      return capture.text(outputNote);
    };
    expect(fragmented("ab🌎cd")).toBe("ab🌎cd");
    expect(fragmented("ab🌎0123456789🌎cd")).toBe(`ab${outputNote(18)}cd`);
  });

  it("keeps the head and the tail of long output", () => {
    const half = TEXT_LIMIT / 4;
    const capture = new Capture(TEXT_LIMIT / 2);
    for (let index = 0; index < 3; index += 1) capture.push(Buffer.alloc(half, "a"));
    capture.push(Buffer.from("end"));
    const output = capture.text(outputNote);
    const note = outputNote(half + 3);
    expect(output.includes(note)).toBe(true);
    expect(output.endsWith("aend")).toBe(true);
    expect(output.length).toBe(2 * half + note.length);
    const split = new Capture(8);
    split.push(Buffer.from("abcé"));
    split.push(Buffer.from("0123456789"));
    split.push(Buffer.from("éz"));
    expect(split.text((cut) => `[${String(cut)}]`)).toBe("abc[11]9éz");
    const short = new Capture(8);
    const word = Buffer.from("hé");
    short.push(word.subarray(0, 2));
    short.push(word.subarray(2));
    expect(short.text(outputNote)).toBe("hé");
  });

  it("returns a file as text when it reads as text and as base64 otherwise", () => {
    const file = (data: Buffer) => {
      const capture = new Capture(TEXT_LIMIT);
      capture.push(data);
      return fileContent(capture);
    };
    expect(file(Buffer.from("one\n\ttwo\r\n"))).toEqual([{ type: "text", text: "one\n\ttwo\r\n" }]);
    expect(file(Buffer.from("\u001b[0m"))).toEqual([
      { type: "text", text: '{"base64":"G1swbQ==","bytes":4}' },
    ]);
    const shown = file(Buffer.from("0123456789".repeat(20_000)))[0]?.text as string;
    expect(shown.startsWith("0123456789")).toBe(true);
    expect(shown.includes(fileNote(200_000 - TEXT_LIMIT))).toBe(true);
    expect(shown.length).toBe(TEXT_LIMIT + fileNote(200_000 - TEXT_LIMIT).length);
    const binary = file(Buffer.alloc(200_000));
    expect(binary.length).toBe(2);
    expect(binary[1]?.text).toBe(
      "base64 holds the first 49152 of 200000 bytes; read the rest with exec, such as with dd and base64"
    );
  });

  it("keeps the head and the tail of a long reply and says how to ask for less", () => {
    const value = { entries: Array.from({ length: 20_000 }, () => "x".repeat(10)) };
    const shown = jsonContent(value)[0]?.text as string;
    const total = Buffer.byteLength(jsonText(value));
    expect(shown.startsWith('{"entries":["xxxxxxxxxx"')).toBe(true);
    expect(shown.endsWith('"xxxxxxxxxx"]}')).toBe(true);
    expect(shown.includes(replyNote(total - TEXT_LIMIT))).toBe(true);
    expect(jsonContent({ id: "a" })).toEqual([{ type: "text", text: '{"id":"a"}' }]);
  });

  const shot = (size: number, format: "png" | "jpeg" = "png") => ({
    bytes: Buffer.alloc(size),
    format,
    width: 2560,
    height: 1600,
  });

  it("refuses a screenshot over the reply limit", () => {
    expect(imageContent(shot(10)).length).toBe(2);
    expect(() => imageContent(shot(IMAGE_LIMIT + 1))).toThrow(/^the screenshot is 3145729 bytes/);
    expect(jpegPath("/v1/x", 80)).toBe("/v1/x?format=jpeg&quality=80");
    expect(jpegPath("/v1/x?settle=true&user=kumoba", 55)).toBe(
      "/v1/x?user=kumoba&format=jpeg&quality=55"
    );
  });

  it("falls back to a smaller JPEG when a PNG is over the reply limit", async () => {
    const asked: number[] = [];
    const sizes = [IMAGE_LIMIT + 5, IMAGE_LIMIT - 5];
    const content = await screenshotContent(shot(IMAGE_LIMIT + 1), true, async (quality) => {
      asked.push(quality);
      return shot(sizes.shift() ?? 0, "jpeg");
    });
    expect(asked).toEqual([80, 55]);
    expect(content[0]).toMatchObject({ mimeType: "image/jpeg" });
    const details = JSON.parse((content[1] as { text: string }).text) as Record<string, unknown>;
    expect(details).toMatchObject({ format: "jpeg", bytes: IMAGE_LIMIT - 5 });
    expect(details.note).toContain("JPEG at quality 55");
    const small = await screenshotContent(shot(10), true, async () => {
      throw new Error("no retry for a small PNG");
    });
    expect(small[0]).toMatchObject({ mimeType: "image/png" });
    await expect(
      screenshotContent(shot(IMAGE_LIMIT + 1), false, async () => {
        throw new Error("no retry when the format was chosen or kumobad has no format");
      })
    ).rejects.toThrow(/more than the 3 MiB/);
    await expect(
      screenshotContent(shot(IMAGE_LIMIT + 1), true, async () => shot(IMAGE_LIMIT + 1, "jpeg"))
    ).rejects.toThrow(/more than the 3 MiB/);
  });

  describe("the stdin loop", () => {
    const stdinCases = (
      fixture("mcp-stdin.json") as {
        cases: {
          name: string;
          daemon?: string;
          input?: string;
          inputBase64?: string;
          output: string[];
        }[];
      }
    ).cases;
    for (const test of stdinCases) {
      it(`matches the shared fixture: ${test.name}`, async () => {
        const url =
          test.daemon === "silent"
            ? await listen(createNetServer(() => {}))
            : "unix:///nonexistent/kumobad.sock";
        const input =
          test.inputBase64 === undefined
            ? Buffer.from(test.input ?? "")
            : Buffer.from(test.inputBase64, "base64");
        const written: string[] = [];
        const started = Date.now();
        await serve(
          new McpServer({ KUMOBA_URL: url, KUMOBA_TOKEN: "t" }, () => "/nonexistent-home"),
          Readable.from([input]),
          (line) => written.push(line)
        );
        expect(Date.now() - started).toBeLessThan(4000);
        const lines = written.join("").split("\n").filter(Boolean).sort();
        expect(lines).toEqual([...test.output].sort());
      });
    }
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

  it("reuses a keep-alive mTLS connection across MCP tool calls and closes cleanly", async () => {
    const dir = mkdtempSync(join(tmpdir(), "kumoba-mcp-mtls-"));
    try {
      const caKey = join(dir, "ca.key");
      const caCert = join(dir, "ca.pem");
      execFileSync(
        "openssl",
        ["ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", caKey],
        { stdio: "ignore" }
      );
      execFileSync(
        "openssl",
        [
          "req",
          "-x509",
          "-new",
          "-key",
          caKey,
          "-sha256",
          "-days",
          "1",
          "-subj",
          "/CN=mcp-test-ca",
          "-out",
          caCert,
        ],
        { stdio: "ignore" }
      );
      const ext = join(dir, "ext.cnf");
      writeFileSync(ext, "subjectAltName=DNS:localhost,IP:127.0.0.1\n");
      const sign = (name: string) => {
        const key = join(dir, `${name}.key`);
        const csr = join(dir, `${name}.csr`);
        const cert = join(dir, `${name}.pem`);
        execFileSync(
          "openssl",
          ["ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", key],
          { stdio: "ignore" }
        );
        execFileSync(
          "openssl",
          ["req", "-new", "-key", key, "-subj", "/CN=localhost", "-out", csr],
          {
            stdio: "ignore",
          }
        );
        execFileSync(
          "openssl",
          [
            "x509",
            "-req",
            "-in",
            csr,
            "-CA",
            caCert,
            "-CAkey",
            caKey,
            "-CAcreateserial",
            "-out",
            cert,
            "-days",
            "1",
            "-sha256",
            "-extfile",
            ext,
          ],
          { stdio: "ignore" }
        );
        return { key, cert };
      };
      const srv = sign("server");
      const cli = sign("client");

      let handshakes = 0;
      const httpsServer = createHttpsServer(
        {
          ca: readFileSync(caCert),
          cert: readFileSync(srv.cert),
          key: readFileSync(srv.key),
          requestCert: true,
          rejectUnauthorized: true,
        },
        (req, res) => {
          res.writeHead(200, { "content-type": "application/json" });
          if (req.url === "/v1/commands") {
            res.end(JSON.stringify({ version: "fake", ...catalog }));
          } else {
            res.end(JSON.stringify({ images: ["default"] }));
          }
        }
      );
      httpsServer.on("secureConnection", (socket: Socket) => {
        handshakes += 1;
        sockets.add(socket);
      });
      servers.push(httpsServer);
      await new Promise<void>((resolve) => httpsServer.listen(0, "127.0.0.1", resolve));
      const port = (httpsServer.address() as AddressInfo).port;
      const mcp = new McpServer(
        {
          KUMOBA_URL: `https://localhost:${String(port)}`,
          KUMOBA_TOKEN: "t",
          KUMOBA_CA_FILE: caCert,
          KUMOBA_CERT_FILE: cli.cert,
          KUMOBA_KEY_FILE: cli.key,
        },
        () => "/nonexistent-home"
      );
      try {
        const call = JSON.stringify({
          jsonrpc: "2.0",
          id: 1,
          method: "tools/call",
          params: { name: "images", arguments: {} },
        });
        for (let i = 0; i < 10; i += 1) {
          const reply = await mcp.answer(call);
          expect(reply).toContain("default");
        }
        expect(handshakes).toBe(1);
      } finally {
        mcp.close();
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("recovers from a server-dropped idle keep-alive socket without duplicating POST", async () => {
    const activeSockets: Socket[] = [];
    let postCount = 0;
    let dropOnPost = false;
    const srv = createServer((req, res) => {
      if (req.method === "POST") {
        postCount += 1;
        if (dropOnPost) {
          req.socket.destroy();
          return;
        }
      }
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ ok: true }));
    });
    srv.on("connection", (socket: Socket) => {
      activeSockets.push(socket);
    });
    const url = await listen(srv);
    const http = new Http(url, "t", {}, true, true);
    const schema = z.object({ ok: z.boolean() });
    try {
      // Prime keep-alive socket
      expect(await http.json(schema, { method: "GET", path: "/healthz" })).toEqual({ ok: true });
      expect(activeSockets.length).toBe(1);

      // Server drops idle socket right before next GET (both immediate race and after tick)
      activeSockets[0]?.destroy();
      expect(await http.json(schema, { method: "GET", path: "/healthz" })).toEqual({ ok: true });
      expect(activeSockets.length).toBe(2);

      // Server drops idle socket and lets FIN settle before next POST -> dials fresh, executes once
      activeSockets[1]?.destroy();
      await new Promise((resolve) => setTimeout(resolve, 20));
      expect(await http.json(schema, { method: "POST", path: "/v1/action", json: {} })).toEqual({
        ok: true,
      });
      expect(postCount).toBe(1);

      // Server drops socket AFTER receiving a POST on a reused socket -> must NOT retry/duplicate
      dropOnPost = true;
      await expect(
        http.json(schema, { method: "POST", path: "/v1/action", json: {} })
      ).rejects.toMatchObject({ reason: "outcome_unknown" });
      expect(postCount).toBe(2);
    } finally {
      http.close();
    }
  });
});
