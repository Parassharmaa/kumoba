import {
  chmodSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Readable } from "node:stream";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { type Io, main, screenshotPath, writeImage } from "../src/cli.js";
import {
  type CommandSpec,
  missing,
  parseArgs,
  parseDefaulted,
  parseObject,
  UsageError,
} from "../src/cli-args.js";
import { elementLine, imageSize, owedNote } from "../src/cli-run.js";
import { Kumoba } from "../src/index.js";
import { encodeFrame, FrameParser } from "../src/terminal.js";
import { type FakeKumobad, fakePng, startFakeKumobad } from "./fake-kumobad.js";

const catalog = JSON.parse(
  readFileSync(new URL("./fixtures/commands.json", import.meta.url), "utf8")
) as { commands: CommandSpec[] };
const spec = (name: string) =>
  catalog.commands.find((command) => command.name === name) as CommandSpec;

let fake: FakeKumobad;
let out: Buffer[];
let err: string[];
let opened: string[];
let stdin: Buffer | undefined;

const io = (env: NodeJS.ProcessEnv = { KUMOBA_URL: fake.url, KUMOBA_TOKEN: fake.token }): Io => ({
  env,
  stdout: (chunk) => out.push(Buffer.from(chunk)),
  stderr: (chunk) => err.push(String(chunk)),
  stdin: () => stdin ?? Buffer.alloc(0),
  stdinIsTty: stdin === undefined,
  stdoutIsTty: false,
  open: (url) => opened.push(url),
  terminal: {
    input: Readable.from(stdin === undefined ? [] : [stdin]),
    isTty: false,
    setRaw: () => {},
    size: () => undefined,
    onResize: () => () => {},
    release: () => {},
  },
});
const text = () => Buffer.concat(out).toString("utf8");

beforeEach(async () => {
  fake = await startFakeKumobad();
  out = [];
  err = [];
  opened = [];
  stdin = undefined;
});

afterEach(async () => {
  await fake.close();
});

describe("terminal frames", () => {
  it("round-trip in any chunking", () => {
    const frames = [
      { type: "data", data: Buffer.from("ls -la\r") },
      { type: "resize", rows: 40, cols: 120 },
      { type: "eof" },
      { type: "exit", code: -1 },
    ] as const;
    const wire = Buffer.concat(frames.map((frame) => encodeFrame(frame)));
    const parser = new FrameParser();
    const seen = [...wire].flatMap((byte) => parser.push(Buffer.from([byte])));
    expect(seen).toEqual(frames);
  });

  it("rejects unknown frames", () => {
    expect(() => new FrameParser().push(Buffer.from([9, 0, 0, 0, 0]))).toThrow(/invalid/);
  });

  it("parses multiple frames in one chunk, empty chunks, and large fragmented payloads", () => {
    const large = Buffer.alloc(128 * 1024, 0x5a);
    for (let i = 0; i < large.length; i += 257) large[i] = i & 0xff;
    const frames = [
      { type: "data", data: Buffer.alloc(0) },
      { type: "data", data: Buffer.from("first") },
      { type: "resize", rows: 24, cols: 80 },
      { type: "data", data: large },
      { type: "eof" },
      { type: "exit", code: 42 },
    ] as const;

    // All frames in a single chunk
    const combined = Buffer.concat(frames.map((frame) => encodeFrame(frame)));
    expect(new FrameParser().push(combined)).toEqual(frames);

    // Fragmented into 512-byte chunks with empty chunks interspersed
    const fragmented = new FrameParser();
    const out = [];
    for (let off = 0; off < combined.length; off += 512) {
      out.push(...fragmented.push(Buffer.alloc(0)));
      out.push(...fragmented.push(combined.subarray(off, Math.min(off + 512, combined.length))));
    }
    expect(out).toEqual(frames);

    // Rejects oversize frame even when header is split byte-by-byte
    const oversize = Buffer.alloc(5);
    oversize.writeUInt8(1, 0);
    oversize.writeUInt32BE(1024 * 1024 + 1, 1);
    const guard = new FrameParser();
    for (let i = 0; i < 4; i += 1) expect(guard.push(oversize.subarray(i, i + 1))).toEqual([]);
    expect(() => guard.push(oversize.subarray(4, 5))).toThrow(/too large/);
  });
});

describe("argument parsing", () => {
  it("passes a fleet host to fork", () => {
    expect(parseArgs(spec("fork"), ["a.parent", "--host", "b"]).values).toEqual({
      id: "a.parent",
      host: "b",
    });
  });

  it("maps positionals, flags, key=value pairs and the trailing list", () => {
    const parsed = parseArgs(spec("exec"), [
      "sbx-1",
      "--timeout-ms",
      "5000",
      "env=A=1",
      "--env",
      "B=2",
      "--",
      "python3",
      "-c",
      "print(1)",
    ]);
    expect(parsed.values).toEqual({
      id: "sbx-1",
      timeoutMs: 5000,
      env: { A: "1", B: "2" },
      argv: ["python3", "-c", "print(1)"],
    });
  });

  it("builds nested objects from dotted keys and checks enums and types", () => {
    const parsed = parseArgs(spec("create"), [
      "--image",
      "test",
      "--network.mode",
      "allowlist",
      "network.hosts=a.com,b.com",
      "--memory-mib=512",
    ]);
    expect(parsed.values).toEqual({
      image: "test",
      network: { mode: "allowlist", hosts: ["a.com", "b.com"] },
      memoryMib: 512,
    });
    expect(() => parseArgs(spec("create"), ["--network.mode", "sometimes"])).toThrow(/one of/);
    expect(() => parseArgs(spec("create"), ["--cpu", "two"])).toThrow(/integer/);
    expect(() => parseArgs(spec("create"), ["--nope", "1"])).toThrow(/unknown option/);
  });

  it("refuses a single value given twice", () => {
    expect(() => parseArgs(spec("type"), ["a", "b", "--text", "c"])).toThrow("text given twice");
    expect(() => parseArgs(spec("click"), ["a", "1", "2", "y=3"])).toThrow("y given twice");
  });

  it("takes a boolean flag without a value", () => {
    const parsed = parseArgs(spec("update"), [
      "sbx-1",
      "--network.mode",
      "allowlist",
      "--network.hosts",
      "pypi.org",
      "--drop-unreachable-secrets",
    ]);
    expect(parsed.values).toMatchObject({
      network: { mode: "allowlist", hosts: ["pypi.org"] },
      dropUnreachableSecrets: true,
    });
  });

  it("checks strings against the schema's pattern and lists against minItems", () => {
    const parsed = parseArgs(spec("list"), ["--label", "task:fix-tests", "label=url:http://x:1"]);
    expect(parsed.values).toEqual({ label: ["task:fix-tests", "url:http://x:1"] });
    for (const malformed of [":v", "task"]) {
      expect(() => parseArgs(spec("list"), ["--label", malformed])).toThrow(
        new RegExp(`^label must look like task:fix-tests, got ${malformed}$`)
      );
    }
    expect(() => parseArgs(spec("list"), ["--label", "task=fix-tests"])).toThrow(
      /^label must look like task:fix-tests$/
    );
    for (const tokens of [
      ["--label", ""],
      ["--label", " , "],
      ["--label", "[]"],
      ["--args", '{"label":[]}'],
    ]) {
      expect(() => parseArgs(spec("list"), tokens)).toThrow(/^label /);
    }
    expect(parseArgs(spec("list"), ["--args", '{"label":["task:x"]}']).values).toEqual({
      label: ["task:x"],
    });
    expect(parseArgs(spec("create"), ["network.hosts="]).values).toEqual({
      network: { hosts: [] },
    });
  });

  it("takes address, range and port entries in a host list", () => {
    expect(
      parseArgs(spec("create"), [
        "--network.hosts",
        "10.20.0.0/16,git.example.com:7999,[2001:db8::/32]:443",
      ]).values
    ).toEqual({
      network: { hosts: ["10.20.0.0/16", "git.example.com:7999", "[2001:db8::/32]:443"] },
    });
    expect(parseArgs(spec("create"), ["--network.hosts", '["[2001:db8::7]:8443"]']).values).toEqual(
      { network: { hosts: ["[2001:db8::7]:8443"] } }
    );
  });
});

describe("kumoba CLI", () => {
  it("lists the daemon's commands", async () => {
    expect(await main([], io())).toBe(0);
    expect(text()).toContain("Commands served by kumobad fake");
    expect(text()).toMatch(/ {2}exec {13}Run a command/);
  });

  it("prints a command's arguments from its schema", async () => {
    expect(await main(["exec", "--help"], io())).toBe(0);
    expect(text()).toContain("kumoba exec <id> [--flag value | key=value ...] -- <argv...>");
    expect(text()).toContain("--timeout-ms <integer>");
  });

  it("creates with -q, then streams exec output and returns the guest's exit code", async () => {
    expect(await main(["create", "--image", "test", "-q"], io())).toBe(0);
    const id = text().trim();
    expect(fake.sandboxes.has(id)).toBe(true);
    out = [];
    fake.onExec = () => ({ stdout: "hello\n", stderr: "warn\n", exitCode: 7 });
    expect(await main(["exec", id, "--", "sh", "-c", "exit 7"], io())).toBe(7);
    expect(text()).toBe("hello\n");
    expect(err.join("")).toBe("warn\n");
    expect(fake.execs.at(-1)).toMatchObject({ sandboxId: id, argv: ["sh", "-c", "exit 7"] });
  });

  it("creates a started sandbox with --start and reads the running capacity", async () => {
    fake.maxRunning = 1;
    expect(
      await main(["create", "--image", "test", "--start", "-q", "--wait-ms", "2000"], io())
    ).toBe(0);
    expect(fake.createBodies.at(-1)).toMatchObject({ start: true, waitMs: 2000 });
    out = [];
    expect(await main(["capacity"], io())).toBe(0);
    expect(JSON.parse(text())).toEqual({
      running: 1,
      maxRunning: 1,
      draining: false,
      drainStrict: false,
    });
    expect(await main(["create", "--image", "test", "--start", "-q"], io())).not.toBe(0);
    expect(err.join("")).toContain("capacity");
    expect(fake.sandboxes.size).toBe(1);
  });

  it("drains with --strict and undrains", async () => {
    expect(await main(["drain", "--strict"], io())).toBe(0);
    expect(JSON.parse(text())).toEqual({ draining: true, strict: true });
    expect(fake.draining).toEqual({ strict: true });
    out = [];
    expect(await main(["undrain"], io())).toBe(0);
    expect(fake.draining).toBeUndefined();
  });

  it("prunes one host of a fleet with --host", async () => {
    expect(
      await main(["prune-stopped", "--older-than-ms", "0", "--dry-run", "--host", "h1"], io())
    ).toBe(0);
    expect(fake.pruneQueries).toEqual(["?olderThanMs=0&dryRun=true&host=h1"]);
  });

  it("prints the host's info", async () => {
    expect(await main(["info"], io())).toBe(0);
    expect(JSON.parse(text())).toMatchObject({ hostId: "3f9a0c2e7b1d4e65", labels: { zone: "a" } });
  });

  it("runs a one-shot command through /v1/run", async () => {
    fake.onExec = () => ({ stdout: "aarch64\n", exitCode: 0 });
    expect(await main(["run", "--image", "test", "--", "uname", "-m"], io())).toBe(0);
    expect(text()).toBe("aarch64\n");
    expect(fake.execs.at(-1)).toMatchObject({
      sandboxId: "run",
      argv: ["uname", "-m"],
      image: "test",
    });
  });

  it("writes a file from stdin and reads it back", async () => {
    const sandbox = await new Kumoba({ url: fake.url, token: fake.token }).create({
      image: "test",
    });
    stdin = Buffer.from("from stdin");
    expect(await main(["write-file", sandbox.id, "--path", "/tmp/a.txt"], io())).toBe(0);
    stdin = undefined;
    out = [];
    expect(await main(["read-file", sandbox.id, "path=/tmp/a.txt"], io())).toBe(0);
    expect(text()).toBe("from stdin");
  });

  it("reopens read-file after restore but never reopens a partial download", async () => {
    const sandbox = await new Kumoba({ url: fake.url, token: fake.token }).create();
    fake.sandboxes.get(sandbox.id)?.files.set("/tmp/a", Buffer.from("abcdef"));
    let reads = 0;
    fake.restored = (_, path) => path.endsWith("/files") && ++reads === 1;
    const args = ["read-file", sandbox.id, "path=/tmp/a"];
    expect(await main(args, io())).toBe(0);
    expect(text()).toBe("abcdef");
    expect(reads).toBe(2);
    fake.downloadCut = { bytes: 3, finish: "abort" };
    expect(await main(args, io())).toBe(1);
    expect(reads).toBe(3);
  });

  it("fails read-file when the download ends before the declared size", async () => {
    const sandbox = await new Kumoba({ url: fake.url, token: fake.token }).create({
      image: "test",
    });
    fake.sandboxes.get(sandbox.id)?.files.set("/tmp/a.bin", Buffer.alloc(10, 1));
    fake.downloadCut = { bytes: 3, finish: "end" };
    expect(await main(["read-file", sandbox.id, "path=/tmp/a.bin"], io())).toBe(1);
    expect(err.join("")).toMatch(/3 of 10 bytes/);
    const directory = mkdtempSync(join(tmpdir(), "kumoba-cli-"));
    const file = join(directory, "a.bin");
    try {
      fake.downloadCut = { bytes: 3, finish: "abort" };
      expect(await main(["read-file", sandbox.id, "path=/tmp/a.bin", "-o", file], io())).toBe(1);
      expect(readdirSync(directory)).toEqual([]);
      writeFileSync(file, "previous", { mode: 0o600 });
      for (const finish of ["end", "abort"] as const) {
        fake.downloadCut = { bytes: 3, finish };
        expect(await main(["read-file", sandbox.id, "path=/tmp/a.bin", "-o", file], io())).toBe(1);
        expect(readFileSync(file, "utf8")).toBe("previous");
        expect(readdirSync(directory)).toEqual(["a.bin"]);
      }
      fake.downloadCut = undefined;
      expect(await main(["read-file", sandbox.id, "path=/tmp/a.bin", "-o", file], io())).toBe(0);
      expect(readFileSync(file)).toEqual(Buffer.alloc(10, 1));
      expect(statSync(file).mode & 0o777).toBe(0o600);
      expect(readdirSync(directory)).toEqual(["a.bin"]);
      fake.downloadCut = { bytes: 3, finish: "hang" };
      const missing = join(directory, "no-such-dir", "a.bin");
      expect(await main(["read-file", sandbox.id, "path=/tmp/a.bin", "-o", missing], io())).toBe(2);
      expect(err.join("")).toContain(`kumoba: cannot write ${missing}: `);
    } finally {
      rmSync(directory, { recursive: true, force: true });
    }
  });

  it("cleans up an interrupted read-file without touching the previous copy", async () => {
    const sandbox = await new Kumoba({ url: fake.url, token: fake.token }).create();
    await sandbox.files.write("/tmp/a.bin", "0123456789");
    const directory = mkdtempSync(join(tmpdir(), "kumoba-cli-"));
    const file = join(directory, "out");
    try {
      writeFileSync(file, "previous");
      fake.downloadCut = { bytes: 3, finish: "hang" };
      const listeners = process.listeners("SIGINT");
      const result = main(["read-file", sandbox.id, "path=/tmp/a.bin", "-o", file], io());
      await vi.waitFor(() => expect(readdirSync(directory)).toHaveLength(2));
      expect(readFileSync(file, "utf8")).toBe("previous");
      // Invoke only the CLI's handler, leaving the test runner's listeners alone.
      const interrupt = process.listeners("SIGINT").find((fn) => !listeners.includes(fn));
      if (!interrupt) throw new Error("no interrupt handler");
      interrupt("SIGINT");
      expect(await result).toBe(130);
      expect(process.listeners("SIGINT")).toEqual(listeners);
      expect(readdirSync(directory)).toEqual(["out"]);
      expect(readFileSync(file, "utf8")).toBe("previous");
    } finally {
      rmSync(directory, { recursive: true, force: true });
    }
  });

  it("refuses a symlink for read-file and writes a new regular file", async () => {
    const sandbox = await new Kumoba({ url: fake.url, token: fake.token }).create();
    await sandbox.files.write("/tmp/a.bin", "xyz");
    const directory = mkdtempSync(join(tmpdir(), "kumoba-cli-"));
    const file = join(directory, "out");
    const link = join(directory, "link");
    try {
      symlinkSync(file, link);
      const args = ["read-file", sandbox.id, "path=/tmp/a.bin", "-o"];
      expect(await main([...args, link], io())).toBe(2);
      expect(lstatSync(link).isSymbolicLink()).toBe(true);
      expect(readdirSync(directory)).toEqual(["link"]);
      expect(await main([...args, file], io())).toBe(0);
      expect(readFileSync(file, "utf8")).toBe("xyz");
      expect(readdirSync(directory).sort()).toEqual(["link", "out"]);
    } finally {
      rmSync(directory, { recursive: true, force: true });
    }
  });

  it("opens and prints only a watch dashboard when requested", async () => {
    const client = new Kumoba({ url: fake.url, token: fake.token });
    expect((await client.dashboard()).path).toBe("/v1/dashboard/control/");
    const watch = await client.dashboard({ watchOnly: true, ttlSeconds: 60 });
    expect(watch.url).toBe(watch.watchUrl);
    expect(watch.expiresAtMs).toBe(60000);
    expect(
      await main(["dashboard", "--watch-only", "--ttl-seconds", "60", "--open", "--json"], io())
    ).toBe(0);
    expect(JSON.parse(text())).toEqual(watch);
    expect(opened).toEqual([watch.watchUrl]);
  });

  it("opens a returned url with --open", async () => {
    const sandbox = await new Kumoba({ url: fake.url, token: fake.token }).create({
      image: "test",
    });
    const args = ["expose", sandbox.id, "--port", "8080", "--ttl-seconds", "60", "--open"];
    expect(await main(args, io())).toBe(0);
    expect(opened).toEqual(["http://127.0.0.1:7789/v1/preview/token-8080/"]);
    opened = [];
    fake.previewUrl = null;
    expect(await main(args, io())).toBe(1);
    expect(err.join("")).toContain("no browser URL");
    expect(opened).toEqual([]);
  });

  it("saves a screenshot and prints its path and size, or JSON with --json", async () => {
    const { id } = await new Kumoba({ url: fake.url, token: fake.token }).create({ image: "test" });
    const dir = mkdtempSync(join(tmpdir(), "kumoba-shot-"));
    try {
      const file = join(dir, "shot.png");
      expect(await main(["screenshot", id, "-o", file, "--settle"], io())).toBe(0);
      expect(text()).toBe(`${file} 1024x768\n`);
      expect(readFileSync(file)).toEqual(fakePng(1024, 768));
      expect(fake.desktopActions).toEqual([
        { id, action: "screenshot", query: "?settle=true", body: {} },
      ]);
      out = [];
      expect(await main(["screenshot", id, "-o", file, "--json"], io())).toBe(0);
      expect(JSON.parse(text())).toEqual({
        path: file,
        format: "png",
        width: 1024,
        height: 768,
        bytes: fakePng(1024, 768).length,
        stateId: "frame",
      });
      out = [];
      expect(await main(["screenshot", id, "-o", "-"], io())).toBe(0);
      expect(Buffer.concat(out)).toEqual(fakePng(1024, 768));
      out = [];
      const env = { KUMOBA_URL: fake.url, KUMOBA_TOKEN: fake.token, KUMOBA_HOME: dir };
      expect(await main(["screenshot", id], io(env))).toBe(0);
      const [saved, size] = text().trim().split(" ");
      expect(size).toBe("1024x768");
      expect(saved?.startsWith(join(dir, "screenshots", `${id}-`))).toBe(true);
      expect(statSync(join(dir, "screenshots")).mode & 0o777).toBe(0o700);
      expect(statSync(saved as string).mode & 0o777).toBe(0o600);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("routes grouped browser commands", async () => {
    const { id } = await new Kumoba({ url: fake.url, token: fake.token }).create();
    expect(await main(["--json", "browser", "click", id, "2"], io())).toBe(0);
    expect(await main(["browser", "type", id, "--selector", "#q", "--text", "hello"], io())).toBe(
      0
    );
    expect(fake.browserActions.map((a) => a.body)).toEqual([
      { index: 2 },
      { selector: "#q", text: "hello" },
    ]);
  });

  it("routes grouped checkpoint commands and sandbox reset", async () => {
    expect(await main(["checkpoint"], io())).toBe(0);
    expect(text()).toContain("kumoba checkpoint");

    out = [];
    expect(await main(["create", "--image", "test", "--start", "-q"], io())).toBe(0);
    const sbxId = text().trim();

    out = [];
    expect(
      await main(
        ["checkpoint", "create", "--sandbox-id", sbxId, "--name", "snap-1", "--json"],
        io()
      )
    ).toBe(0);
    const created = JSON.parse(text()) as { id: string; name: string };
    expect(created.name).toBe("snap-1");

    out = [];
    expect(await main(["checkpoint", "list", "--json"], io())).toBe(0);
    expect((JSON.parse(text()) as { checkpoints: { id: string }[] }).checkpoints).toHaveLength(1);

    out = [];
    expect(await main(["checkpoint", "get", "snap-1", "--json"], io())).toBe(0);
    expect((JSON.parse(text()) as { id: string }).id).toBe(created.id);

    out = [];
    expect(await main(["create", "--checkpoint", "snap-1", "--start", "-q"], io())).toBe(0);
    const clonedId = text().trim();

    out = [];
    expect(await main(["reset", clonedId, "--checkpoint", "snap-1", "--json"], io())).toBe(0);
    expect(JSON.parse(text()) as { id: string; state: string }).toMatchObject({
      id: clonedId,
      state: "started",
    });

    expect(await main(["delete", clonedId], io())).toBe(0);
    out = [];
    expect(await main(["checkpoint", "delete", "snap-1", "--json"], io())).toBe(0);
    expect(JSON.parse(text())).toEqual({ deleted: true });
  });
  it("prints the ui tree as lines and says when it was cut", async () => {
    const { id } = await new Kumoba({ url: fake.url, token: fake.token }).create({ image: "test" });
    expect(await main(["ui-tree", id, "--limit", "2"], io())).toBe(0);
    expect(text()).toBe('frame "Terminal" at 300,200\n  push button "Say \\"hi\\"" at 40,35\n');
    expect(err.join("")).toContain("raise --limit or --max-depth");
    expect(fake.desktopActions[0]?.query).toBe("?limit=2");
    out = [];
    expect(await main(["ui-tree", id, "--json"], io())).toBe(0);
    expect(JSON.parse(text()).elements).toHaveLength(2);
  });

  it("drives the desktop of the sandbox KUMOBA_SANDBOX names", async () => {
    const kumoba = new Kumoba({ url: fake.url, token: fake.token });
    const { id } = await kumoba.create({ image: "test" });
    const other = await kumoba.create({ image: "test" });
    const env = { KUMOBA_URL: fake.url, KUMOBA_TOKEN: fake.token, KUMOBA_SANDBOX: id };
    expect(await main(["click", "300", "200", "--button", "right"], io(env))).toBe(0);
    expect(await main(["type", "--text=-v"], io(env))).toBe(0);
    expect(await main(["key", other.id, "ctrl+l"], io(env))).toBe(0);
    expect(await main(["scroll", "10", "20", "down", "--amount", "5"], io(env))).toBe(0);
    expect(await main(["drag", "1", "2", "3", "4"], io(env))).toBe(0);
    expect(await main(["type", other.id, "--text=-v"], io(env))).toBe(0);
    expect(await main(["type", other.id, "text=hello"], io(env))).toBe(0);
    expect(await main(["key", other.id, "--key", "Return"], io(env))).toBe(0);
    expect(await main(["hover", "5", "6"], io(env))).toBe(0);
    expect(fake.desktopActions).toEqual([
      { id, action: "click", query: "", body: { x: 300, y: 200, button: "right" } },
      { id, action: "type", query: "", body: { text: "-v" } },
      { id: other.id, action: "key", query: "", body: { key: "ctrl+l" } },
      { id, action: "scroll", query: "", body: { x: 10, y: 20, direction: "down", amount: 5 } },
      { id, action: "drag", query: "", body: { fromX: 1, fromY: 2, toX: 3, toY: 4 } },
      { id: other.id, action: "type", query: "", body: { text: "-v" } },
      { id: other.id, action: "type", query: "", body: { text: "hello" } },
      { id: other.id, action: "key", query: "", body: { key: "Return" } },
      { id, action: "hover", query: "", body: { x: 5, y: 6 } },
    ]);
    expect(await main(["delete"], io(env))).toBe(2);
    expect(err.join("")).toContain("missing id");
    expect(await main(["get"], io(env))).toBe(0);
    expect(JSON.parse(text().trim().split("\n").at(-1) as string).id).toBe(id);
    err = [];
    expect(await main(["scroll", "1", "1", "sideways"], io(env))).toBe(2);
    expect(err.join("")).toContain("direction must be one of up, down");
  });

  it("relays a shell through the upgraded connection and returns its exit status", async () => {
    const sandbox = await new Kumoba({ url: fake.url, token: fake.token }).create({
      image: "test",
    });
    stdin = Buffer.from("echo hi\n");
    expect(await main(["shell", sandbox.id], io())).toBe(3);
    expect(text()).toBe("ECHO HI\n");
  });

  it.each([
    {
      name: "an immediate exit",
      head: encodeFrame({ type: "exit", code: 3 }),
      code: 3,
      raw: [false],
    },
    { name: "an invalid frame", head: Buffer.from([9, 0, 0, 0, 0]), code: 1, raw: [false] },
    {
      name: "initial output and a delayed exit",
      head: encodeFrame({ type: "data", data: Buffer.from("ready\n") }),
      code: 3,
      raw: [true, false],
      output: "ready\nECHO HI\n",
    },
    {
      name: "a normal shell exit",
      head: Buffer.alloc(0),
      code: 3,
      raw: [true, false],
      output: "ECHO HI\n",
    },
  ])("releases the terminal once after $name", async ({ head, code, raw, output }) => {
    const sandbox = await new Kumoba({ url: fake.url, token: fake.token }).create({
      image: "test",
    });
    fake.shellHead = head;
    stdin = Buffer.from("echo hi\n");
    const cli = io();
    const { terminal } = cli;
    const modes: boolean[] = [];
    const resize = new Set<() => void>();
    let releases = 0;
    terminal.isTty = true;
    terminal.setRaw = (on) => modes.push(on);
    terminal.onResize = (listener) => {
      resize.add(listener);
      return () => resize.delete(listener);
    };
    terminal.release = () => releases++;

    expect(await main(["shell", sandbox.id], cli)).toBe(code);
    expect({
      modes,
      releases,
      data: terminal.input.listenerCount("data"),
      end: terminal.input.listenerCount("end"),
      resize: resize.size,
    }).toEqual({ modes: raw, releases: 1, data: 0, end: 0, resize: 0 });
    if (code === 1) expect(err.join("")).toContain("[protocol]");
    expect(text()).toBe(output ?? "");
  });

  it("says a shell may have run when its connection ends before the shell exits", async () => {
    const sandbox = await new Kumoba({ url: fake.url, token: fake.token }).create({
      image: "test",
    });
    fake.shellDrop = true;
    stdin = Buffer.from("echo hi\n");
    expect(await main(["shell", sandbox.id], io())).toBe(1);
    expect(err.join("")).toContain(
      "kumoba: the shell connection ended before the shell exited [protocol]\nhint: the command may have run"
    );
  });

  it("relays a shell over https to a daemon that requires a client certificate", async () => {
    const fixture = (name: string) => new URL(`./fixtures/tls/${name}`, import.meta.url).pathname;
    const sandbox = await new Kumoba({ url: fake.url, token: fake.token }).create({
      image: "test",
    });
    const env = {
      KUMOBA_URL: fake.mtlsUrl,
      KUMOBA_TOKEN: fake.token,
      KUMOBA_CA_FILE: fixture("ca.pem"),
      KUMOBA_CERT_FILE: fixture("client.pem"),
      KUMOBA_KEY_FILE: fixture("client-key.pem"),
    };
    stdin = Buffer.from("echo hi\n");
    expect(await main(["shell", sandbox.id], io(env))).toBe(3);
    expect(text()).toBe("ECHO HI\n");
    out = [];
    const { KUMOBA_CERT_FILE: _cert, KUMOBA_KEY_FILE: _key, ...withoutIdentity } = env;
    expect(await main(["images"], io(withoutIdentity))).toBe(3);
    expect(err.join("")).toContain("Cannot reach kumobad at https://127.0.0.1:");
    expect(fake.tlsRefusals).toEqual(["no client certificate"]);
  });

  it("lists by label and refuses a malformed label filter before asking the daemon", async () => {
    expect(
      await main(["create", "--image", "test", "--labels", "task=fix-tests", "-q"], io())
    ).toBe(0);
    const id = text().trim();
    expect(await main(["create", "--image", "test", "--labels", "task=other", "-q"], io())).toBe(0);
    out = [];
    expect(await main(["list", "--label", "task:fix-tests", "-q"], io())).toBe(0);
    expect(text().trim()).toBe(id);
    out = [];
    expect(await main(["list", "--label", "task=fix-tests", "-q"], io())).toBe(2);
    expect(text()).toBe("");
    expect(err.join("")).toContain("label must look like task:fix-tests");
    for (const tokens of [
      ["--label", ""],
      ["--label", "[]"],
      ["--args", '{"label":[]}'],
    ]) {
      expect(await main(["list", ...tokens, "-q"], io())).toBe(2);
    }
    expect(text()).toBe("");
    expect(fake.listFilters).toEqual([["task:fix-tests"]]);
  });

  it("says on stderr when -q prints only part of the matching sandboxes", async () => {
    for (let index = 0; index < 2; index += 1) {
      expect(await main(["create", "--image", "test", "--labels", "job=q", "-q"], io())).toBe(0);
    }
    out = [];
    expect(await main(["list", "--label", "job:q", "--limit", "1", "-q"], io())).toBe(0);
    expect(text().trim().split("\n")).toHaveLength(1);
    expect(err.join("")).toContain("--limit");
    out = [];
    err = [];
    expect(await main(["list", "--label", "job:q", "-q"], io())).toBe(0);
    expect(text().trim().split("\n")).toHaveLength(2);
    expect(err).toEqual([]);
  });

  it("separates usage errors, daemon errors and an unreachable daemon", async () => {
    expect(await main(["exec"], io())).toBe(2);
    expect(err.join("")).toContain("missing id, argv");
    expect(await main(["teleport"], io())).toBe(2);
    expect(await main(["get", "missing"], io())).toBe(1);
    const unreachable = io({ KUMOBA_URL: "unix:///nonexistent/kumobad.sock", KUMOBA_TOKEN: "t" });
    expect(await main(["images"], unreachable)).toBe(3);
    expect(err.join("")).toContain("start it with `kumobad`");
  });
});

describe("desktop output", () => {
  it("reads the image size and names screenshots safely", () => {
    const jpeg = (frame: number) =>
      Buffer.from([
        0xff,
        0xd8,
        0xff,
        0xe0,
        0x00,
        0x04,
        0x4a,
        0x46,
        0xff,
        frame,
        0x00,
        0x11,
        0x08,
        0x06,
        0x40,
        0x0a,
        0x00,
        0x03,
        0x03,
        0x03,
      ]);
    expect(imageSize(fakePng(800, 600))).toEqual({ format: "png", width: 800, height: 600 });
    expect(imageSize(jpeg(0xc0))).toEqual({ format: "jpeg", width: 2560, height: 1600 });
    expect(imageSize(jpeg(0xc2))).toEqual({ format: "jpeg", width: 2560, height: 1600 });
    expect(imageSize(jpeg(0xc0).subarray(0, 14))).toBeUndefined();
    expect(imageSize(Buffer.from([0xff, 0xd8, 0x00, 0x00, 0x00, 0x00]))).toBeUndefined();
    expect(imageSize(Buffer.from("GIF89a"))).toBeUndefined();
    expect(screenshotPath("/k", "host-a.sbx/1", 42)).toBe(
      join("/k", "screenshots", "host-a.sbx_1-42.png")
    );
    expect(screenshotPath("/k", "s1", 42, "jpeg")).toBe(join("/k", "screenshots", "s1-42.jpg"));
  });

  it("never writes a default screenshot through a planted file or link", () => {
    const dir = mkdtempSync(join(tmpdir(), "kumoba-plant-"));
    try {
      const path = screenshotPath(dir, "s1", 7);
      writeImage(path, Buffer.from("png"), true);
      expect(() => writeImage(path, Buffer.from("again"), true)).toThrow();
      const target = join(dir, "target");
      writeFileSync(target, "keep");
      const link = join(dir, "screenshots", "link.png");
      symlinkSync(target, link);
      expect(() => writeImage(link, Buffer.from("evil"), true)).toThrow();
      expect(readFileSync(target, "utf8")).toBe("keep");
      const open = join(dir, "open");
      mkdirSync(open);
      chmodSync(open, 0o755);
      expect(() => writeImage(join(open, "x.png"), Buffer.from("png"), true)).toThrow();
      const elsewhere = join(dir, "elsewhere");
      mkdirSync(elsewhere, { mode: 0o700 });
      symlinkSync(elsewhere, join(dir, "linked"));
      expect(() => writeImage(join(dir, "linked", "x.png"), Buffer.from("png"), true)).toThrow();
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("keeps control characters from the guest out of the terminal", () => {
    const line = elementLine({
      role: "push\u001b]52;c;ZXZpbA==\u0007button\u009b",
      name: "a\u001b[2Jb\u007f\u009bc",
      center: { x: 1, y: 2 },
      depth: 0,
    });
    expect(line).toBe('push ]52;c;ZXZpbA== button "a [2Jb  c" at 1,2');
    expect(/\p{Cc}/u.test(line)).toBe(false);
  });

  it("indents elements by depth, at most six levels", () => {
    expect(elementLine({ role: "label", name: "x", center: { x: 1, y: 2 }, depth: 40 })).toBe(
      `${"  ".repeat(6)}label "x" at 1,2`
    );
  });
});

describe("pages hosts still owe", () => {
  it("names the hosts that did not answer and the cursor to resume with", () => {
    expect(
      owedNote({ entries: [], truncated: false, nextCursor: "c1", unavailableHosts: ["h2"] })
    ).toBe("h2 did not answer; pass --cursor c1 later to read what they still owe");
    expect(owedNote({ sandboxes: [], truncated: true, unavailableHosts: ["h2", "h3"] })).toBe(
      "h2, h3 did not answer, so this is incomplete"
    );
    expect(owedNote({ entries: [], nextCursor: "c" })).toBeUndefined();
  });
});

describe("shared argument-parsing fixture", () => {
  type ParseCase = {
    name: string;
    command: string;
    tokens: string[];
    sandbox?: string;
    values?: Record<string, unknown>;
    bytes?: string;
    flags?: {
      help?: boolean;
      quiet?: boolean;
      json?: boolean;
      open?: boolean;
      output?: string;
      defaultedId?: boolean;
    };
    missing?: string[];
    error?: string;
    suggestion?: string;
  };
  type ObjectCase = {
    name: string;
    command: string;
    input: Record<string, unknown>;
    sandbox?: string;
    values?: Record<string, unknown>;
    bytes?: string;
    defaultedId?: boolean;
    missing?: string[];
    error?: string;
    suggestion?: string;
  };
  const sharedArgs = JSON.parse(
    readFileSync(new URL("./fixtures/cli-args.json", import.meta.url), "utf8")
  ) as { parseCases: ParseCase[]; objectCases: ObjectCase[] };

  for (const testCase of sharedArgs.parseCases) {
    it(`parseDefaulted: ${testCase.name}`, () => {
      const command = spec(testCase.command);
      if (testCase.error !== undefined) {
        let caught: unknown;
        try {
          parseDefaulted(command, testCase.tokens, () => Buffer.alloc(0), testCase.sandbox);
        } catch (error) {
          caught = error;
        }
        expect(caught).toBeInstanceOf(UsageError);
        expect((caught as UsageError).message).toBe(testCase.error);
        expect((caught as UsageError).suggestion).toBe(testCase.suggestion);
        return;
      }
      const parsed = parseDefaulted(
        command,
        testCase.tokens,
        () => Buffer.alloc(0),
        testCase.sandbox
      );
      expect(parsed.values).toEqual(testCase.values);
      expect(parsed.bytes?.toString("utf8")).toBe(testCase.bytes);
      expect(parsed.help).toBe(testCase.flags?.help ?? false);
      expect(parsed.quiet).toBe(testCase.flags?.quiet ?? false);
      expect(parsed.json).toBe(testCase.flags?.json ?? false);
      expect(parsed.open).toBe(testCase.flags?.open ?? false);
      expect(parsed.output).toBe(testCase.flags?.output);
      expect(parsed.defaultedId ?? false).toBe(testCase.flags?.defaultedId ?? false);
      expect(missing(command, parsed)).toEqual(testCase.missing ?? []);
    });
  }

  for (const testCase of sharedArgs.objectCases) {
    it(`parseObject: ${testCase.name}`, () => {
      const command = spec(testCase.command);
      if (testCase.error !== undefined) {
        let caught: unknown;
        try {
          parseObject(command, testCase.input, testCase.sandbox);
        } catch (error) {
          caught = error;
        }
        expect(caught).toBeInstanceOf(UsageError);
        expect((caught as UsageError).message).toBe(testCase.error);
        expect((caught as UsageError).suggestion).toBe(testCase.suggestion);
        return;
      }
      const parsed = parseObject(command, testCase.input, testCase.sandbox);
      expect(parsed.values).toEqual(testCase.values);
      expect(parsed.bytes?.toString("utf8")).toBe(testCase.bytes);
      expect(parsed.defaultedId ?? false).toBe(testCase.defaultedId ?? false);
      expect(missing(command, parsed)).toEqual(testCase.missing ?? []);
    });
  }
});
