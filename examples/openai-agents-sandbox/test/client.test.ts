import {
  dir,
  file,
  Manifest,
  SandboxProviderError,
  SandboxUnsupportedFeatureError,
  SandboxWorkspaceReadNotFoundError,
  s3Mount,
} from "@openai/agents/sandbox";
import { describe, expect, it } from "vitest";
import { KumobaSandboxClient } from "../src/index.ts";
import { FakeKumoba, type FakeSandbox } from "./fake.ts";
import { tar } from "./tar.ts";

function setup(options: ConstructorParameters<typeof KumobaSandboxClient>[0] = {}) {
  const kumoba = new FakeKumoba();
  const client = new KumobaSandboxClient({ ...options, kumoba });
  return { kumoba, client };
}

function only(kumoba: FakeKumoba): FakeSandbox {
  const [sandbox] = kumoba.sandboxes.values();
  if (sandbox === undefined) throw new Error("no sandbox was created");
  return sandbox;
}

describe("KumobaSandboxClient.create", () => {
  it("creates a sandbox from client options, overridden per run", async () => {
    const { kumoba, client } = setup({
      image: "default",
      cpu: 4,
      network: "blocked",
      labels: { app: "agents" },
      user: "kumoba",
    });
    const session = await client.create({
      manifest: new Manifest(),
      options: { image: "test", network: { allow: ["pypi.org"] } },
    });
    expect(kumoba.creates).toEqual([
      {
        image: "test",
        cpu: 4,
        network: { allow: ["pypi.org"] },
        labels: { app: "agents" },
        user: "kumoba",
      },
    ]);
    expect(session.state.sandboxId).toBe("sb-1");
    expect(session.state.user).toBe("kumoba");
    expect(client.backendId).toBe("kumoba");
  });

  it("writes manifest entries under the root and resolves the environment", async () => {
    const { kumoba, client } = setup({ env: { BASE: "1", GREETING: "client" } });
    const session = await client.create(
      new Manifest({
        root: "/work",
        entries: {
          "README.md": file({ content: "hello" }),
          src: dir({ children: { "main.py": file({ content: "print(1)" }) } }),
        },
        environment: { GREETING: "manifest" },
      })
    );
    const sandbox = only(kumoba);
    expect(new TextDecoder().decode(sandbox.guestFiles.get("/work/README.md"))).toBe("hello");
    expect(new TextDecoder().decode(sandbox.guestFiles.get("/work/src/main.py"))).toBe("print(1)");
    expect(session.state.environment).toEqual({ BASE: "1", GREETING: "manifest" });
  });

  it.each([
    ["snapshots", { snapshot: { type: "local" as const, baseDir: "/tmp/x" } }],
    ["manifest users", { manifest: new Manifest({ users: [{ name: "agent" }] }) }],
    ["manifest groups", { manifest: new Manifest({ groups: [{ name: "devs" }] }) }],
    ["mount entries", { manifest: new Manifest({ entries: { data: s3Mount({ bucket: "b" }) } }) }],
  ])("refuses %s before creating a sandbox", async (_name, args) => {
    const { kumoba, client } = setup();
    await expect(client.create(args)).rejects.toBeInstanceOf(SandboxUnsupportedFeatureError);
    expect(kumoba.creates).toHaveLength(0);
  });

  it("deletes the sandbox when the manifest cannot be written", async () => {
    const kumoba = new FakeKumoba();
    const create = kumoba.create.bind(kumoba);
    kumoba.create = async (options) => {
      const sandbox = await create(options);
      sandbox.failWrites = true;
      return sandbox;
    };
    const client = new KumobaSandboxClient({ kumoba });
    await expect(
      client.create(new Manifest({ entries: { "a.txt": file({ content: "a" }) } }))
    ).rejects.toBeInstanceOf(SandboxProviderError);
    expect(only(kumoba).deletes).toBe(1);
  });
});

describe("KumobaSandboxSession commands", () => {
  it("runs a command through the shell in the workspace with the session environment", async () => {
    const { kumoba, client } = setup({ env: { TOKEN: "t" }, commandTimeoutMs: 5000 });
    const session = await client.create(new Manifest());
    const sandbox = only(kumoba);
    sandbox.exec = () => ({
      exitCode: 2,
      stdout: "out\n",
      stderr: "err\n",
      timedOut: false,
      ok: false,
      truncated: false,
    });
    const text = await session.execCommand({ cmd: "make", workdir: "src", runAs: "kumoba" });
    const call = sandbox.runs.at(-1);
    expect(call?.argv).toEqual(["/bin/sh", "-lc", "make"]);
    expect(call?.options).toMatchObject({
      cwd: "/workspace/src",
      env: { TOKEN: "t" },
      timeoutMs: 5000,
      user: "kumoba",
    });
    expect(text).toContain("Process exited with code 2");
    expect(text).toContain("out\n\nerr");
  });

  it("uses the requested shell without login semantics", async () => {
    const { kumoba, client } = setup();
    const session = await client.create(new Manifest());
    const result = await session.exec({ cmd: "echo hi", shell: "/bin/bash", login: false });
    expect(only(kumoba).runs.at(-1)?.argv).toEqual(["/bin/bash", "-c", "echo hi"]);
    expect(result).toMatchObject({ exitCode: 0, stdout: "ok\n", output: "ok\n" });
  });

  it("reports a timeout in the output", async () => {
    const { kumoba, client } = setup({ commandTimeoutMs: 10 });
    const session = await client.create(new Manifest());
    only(kumoba).exec = () => ({
      exitCode: null,
      stdout: "",
      stderr: "",
      timedOut: true,
      ok: false,
      truncated: false,
    });
    const result = await session.exec({ cmd: "sleep 60" });
    expect(result.exitCode).toBeNull();
    expect(result.output).toContain("timed out after 10 ms");
  });

  it("has no PTY", async () => {
    const { client } = setup();
    const session = await client.create(new Manifest());
    expect(session.supportsPty()).toBe(false);
    await expect(session.execCommand({ cmd: "top", tty: true })).rejects.toBeInstanceOf(
      SandboxUnsupportedFeatureError
    );
    await expect(session.writeStdin({ sessionId: 1, chars: "q" })).rejects.toBeInstanceOf(
      SandboxUnsupportedFeatureError
    );
  });
});

describe("KumobaSandboxSession files", () => {
  it("creates, updates, moves and deletes files with the editor", async () => {
    const { kumoba, client } = setup();
    const session = await client.create(new Manifest());
    const sandbox = only(kumoba);
    const editor = session.createEditor();
    await editor.createFile({ type: "create_file", path: "notes/a.md", diff: "+one\n+two\n" });
    await expect(
      editor.createFile({ type: "create_file", path: "notes/a.md", diff: "+again\n" })
    ).rejects.toThrow("already exists");
    await editor.updateFile({
      type: "update_file",
      path: "notes/a.md",
      moveTo: "notes/b.md",
      diff: "@@\n-one\n+uno\n two\n",
    });
    expect(sandbox.guestFiles.has("/workspace/notes/a.md")).toBe(false);
    expect(new TextDecoder().decode(sandbox.guestFiles.get("/workspace/notes/b.md"))).toContain(
      "uno\ntwo"
    );
    await editor.deleteFile({ type: "delete_file", path: "notes/b.md" });
    expect(sandbox.guestFiles.has("/workspace/notes/b.md")).toBe(false);
  });

  it("reads, truncates and lists files", async () => {
    const { client } = setup();
    const session = await client.create(
      new Manifest({ entries: { "a.txt": file({ content: "abcdef" }), sub: dir() } })
    );
    expect(new TextDecoder().decode(await session.readFile({ path: "a.txt", maxBytes: 3 }))).toBe(
      "abc"
    );
    const entries = await session.listDir({ path: "." });
    expect(entries).toEqual(
      expect.arrayContaining([
        { name: "a.txt", path: "/workspace/a.txt", type: "file" },
        { name: "sub", path: "/workspace/sub", type: "dir" },
      ])
    );
    expect(await session.pathExists("a.txt")).toBe(true);
    expect(await session.pathExists("b.txt")).toBe(false);
    expect(await session.directoryExists("sub")).toBe(true);
  });

  it("maps a missing file to the SDK's not-found error", async () => {
    const { client } = setup();
    const session = await client.create(new Manifest());
    await expect(session.readFile({ path: "missing.txt" })).rejects.toBeInstanceOf(
      SandboxWorkspaceReadNotFoundError
    );
  });

  it("acts as runAs, then the session user, for file operations", async () => {
    const { kumoba, client } = setup({ user: "kumoba" });
    const session = await client.create(
      new Manifest({ entries: { "a.txt": file({ content: "a" }) } })
    );
    const sandbox = only(kumoba);
    sandbox.fileUsers.length = 0;
    await session.readFile({ path: "a.txt" });
    await session.readFile({ path: "a.txt", runAs: "root" });
    expect(sandbox.fileUsers).toEqual(["kumoba", "root"]);
  });

  it("refuses paths that leave the workspace", async () => {
    const { client } = setup();
    const session = await client.create(new Manifest());
    await expect(session.readFile({ path: "/etc/passwd" })).rejects.toThrow("escapes");
    await expect(session.readFile({ path: "../etc/passwd" })).rejects.toThrow("escape");
  });

  it("adds entries with materializeEntry and records them in the manifest", async () => {
    const { kumoba, client } = setup();
    const session = await client.create(new Manifest());
    await session.materializeEntry({ path: "skills/x.md", entry: file({ content: "x" }) });
    expect(only(kumoba).guestFiles.has("/workspace/skills/x.md")).toBe(true);
    expect(Object.keys(session.state.manifest.entries)).toEqual(["skills/x.md"]);
  });
});

describe("KumobaSandboxSession lifecycle and ports", () => {
  it("deletes once, however many times it is closed", async () => {
    const { kumoba, client } = setup();
    const session = await client.create(new Manifest());
    await Promise.all([session.close(), session.delete(), session.close()]);
    expect(only(kumoba).deletes).toBe(1);
    expect(await session.running()).toBe(false);
  });

  it("resolves an exposed port to the preview URL", async () => {
    const { kumoba, client } = setup({ previewTtlSeconds: 120 });
    const session = await client.create(new Manifest());
    const endpoint = await session.resolveExposedPort(3000);
    expect(endpoint).toEqual({
      host: "127.0.0.1",
      port: 7789,
      tls: false,
      url: "http://127.0.0.1:7789/v1/preview/token/",
      path: "/v1/preview/3000-120/",
      expiresAt: "2030-01-01T00:00:00.000Z",
    });
    only(kumoba).previewUrl = null;
    await expect(session.resolveExposedPort(3000)).rejects.toBeInstanceOf(SandboxProviderError);
  });
});

describe("KumobaSandboxClient state", () => {
  it("serializes without ephemeral or client-only environment values", async () => {
    const { client } = setup({ env: { CLIENT_SECRET: "c" }, user: "kumoba" });
    const session = await client.create(
      new Manifest({
        environment: {
          MODE: "dev",
          API_KEY: { value: "secret", ephemeral: true },
        },
      })
    );
    const serialized = await client.serializeSessionState(session.state);
    expect(serialized).toMatchObject({
      sandboxId: "sb-1",
      user: "kumoba",
      environment: { MODE: "dev" },
    });
    expect(JSON.stringify(serialized)).not.toContain("secret");
    expect(JSON.stringify(serialized)).not.toContain("CLIENT_SECRET");
    const restored = await client.deserializeSessionState(
      JSON.parse(JSON.stringify(serialized)) as Record<string, unknown>
    );
    expect(restored.sandboxId).toBe("sb-1");
    expect(restored.user).toBe("kumoba");
    expect(restored.environment).toMatchObject({ CLIENT_SECRET: "c", MODE: "dev" });
    expect(restored.manifest.root).toBe("/workspace");
  });

  it("resumes a stopped sandbox by starting it", async () => {
    const { kumoba, client } = setup({ user: "kumoba" });
    const session = await client.create(new Manifest());
    const sandbox = only(kumoba);
    sandbox.state = "stopped";
    const resumed = await client.resume(session.state);
    expect(kumoba.gets).toEqual([{ id: "sb-1", options: { user: "kumoba" } }]);
    expect(sandbox.starts).toBe(1);
    expect(resumed.state.sandboxId).toBe("sb-1");
  });

  it("recreates the workspace when the sandbox is gone", async () => {
    const { kumoba, client } = setup();
    const session = await client.create(
      new Manifest({ entries: { "a.txt": file({ content: "a" }) } })
    );
    await session.delete();
    const resumed = await client.resume(session.state);
    expect(resumed.state.sandboxId).toBe("sb-2");
    expect(kumoba.sandboxes.get("sb-2")?.guestFiles.has("/workspace/a.txt")).toBe(true);
  });

  it("deletes a sandbox from its state and ignores one already gone", async () => {
    const { kumoba, client } = setup();
    const session = await client.create(new Manifest());
    await client.delete(session.state);
    await client.delete(session.state);
    expect(only(kumoba).deletes).toBe(1);
  });
});

describe("review fixes", () => {
  it("merges per-run labels into client labels", async () => {
    const { kumoba, client } = setup({ labels: { app: "agents", team: "a" } });
    await client.create({ manifest: new Manifest(), options: { labels: { team: "b", run: "1" } } });
    expect(kumoba.creates[0]?.labels).toEqual({ app: "agents", team: "b", run: "1" });
  });

  it("refuses a command timeout over kumobad's one hour limit", async () => {
    const { kumoba, client } = setup({ commandTimeoutMs: 2 * 60 * 60 * 1000 });
    await expect(client.create(new Manifest())).rejects.toThrow("1 hour");
    expect(kumoba.creates).toHaveLength(0);
  });

  it("recreates a missing sandbox with the per-run settings it was created with", async () => {
    const { kumoba, client } = setup({ image: "default" });
    const session = await client.create({
      manifest: new Manifest(),
      options: { image: "python", network: "blocked", labels: { a: "b" }, cpu: 1 },
    });
    const restored = await client.deserializeSessionState(
      JSON.parse(JSON.stringify(await client.serializeSessionState(session.state)))
    );
    await session.delete();
    await client.resume(restored);
    expect(kumoba.creates[1]).toEqual({
      image: "python",
      network: "blocked",
      labels: { a: "b" },
      cpu: 1,
    });
  });

  it("applies resume archive limits to the reattached session", async () => {
    const { client } = setup();
    const session = await client.create(new Manifest());
    const resumed = await client.resume(session.state, { archiveLimits: { maxInputBytes: 10 } });
    await expect(resumed.hydrateWorkspace(new Uint8Array(1024))).rejects.toThrow("byte limit");
  });

  it("retries a delete the daemon reports as retryable", async () => {
    const { kumoba, client } = setup();
    const session = await client.create(new Manifest());
    only(kumoba).deleteFailures = 2;
    await session.close();
    expect(only(kumoba).deletes).toBe(1);
  });

  it("says when a command was killed by a signal", async () => {
    const { kumoba, client } = setup();
    const session = await client.create(new Manifest());
    only(kumoba).exec = () => ({
      exitCode: 137,
      signal: 9,
      stdout: "",
      stderr: "",
      timedOut: false,
      ok: false,
      truncated: false,
    });
    expect((await session.exec({ cmd: "kill -9 $$" })).output).toContain("killed by signal 9");
  });

  it("clears the workspace before extracting an archive", async () => {
    const { kumoba, client } = setup();
    const session = await client.create(new Manifest());
    await session.hydrateWorkspace(tar([{ name: "./a.txt", body: "a" }]));
    const script = only(kumoba).runs.find(
      (call) => call.argv[1] === "-c" && call.argv[3] === "hydrate"
    );
    expect(script?.argv[2]).toContain("-mindepth 1 -maxdepth 1 -exec rm -rf");
    expect(script?.argv.slice(4, 5)).toEqual(["/workspace"]);
  });
});
