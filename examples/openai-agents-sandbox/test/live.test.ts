import { RunState, run, setTracingDisabled, tool } from "@openai/agents";
import {
  dir,
  file,
  localDir,
  localFile,
  Manifest,
  SandboxAgent,
  SandboxPathResolutionError,
  SandboxWorkspaceReadNotFoundError,
} from "@openai/agents/sandbox";
import { assistantMessage, functionCall, ScriptedModel } from "@openai/agents/testing";
import { Kumoba } from "kumoba";
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { z } from "zod";
import { KumobaSandboxClient, type KumobaSandboxSession } from "../src/index.ts";

const live = process.env.KUMOBA_LIVE === "1";
const image = process.env.KUMOBA_TEST_IMAGE_NAME ?? "test";
const label = { suite: `openai-agents-${process.pid}` };
const text = (bytes: Uint8Array) => new TextDecoder().decode(bytes);
const PNG = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
  "base64"
);

describe.skipIf(!live)("KumobaSandboxClient against a real kumobad", () => {
  const kumoba = live ? Kumoba.fromEnv() : undefined;
  const client = new KumobaSandboxClient({
    image,
    cpu: 1,
    memoryMib: 512,
    network: "blocked",
    labels: label,
    env: { FROM_CLIENT: "client" },
  });
  const sessions: KumobaSandboxSession[] = [];

  beforeAll(async () => {
    expect(await kumoba?.images()).toContain(image);
  });

  afterEach(async () => {
    await Promise.all(sessions.splice(0).map((session) => session.close()));
  });

  afterAll(async () => {
    expect(await kumoba?.list({ labels: label })).toEqual([]);
  });

  it("does what the SDK asks of a session: commands, files, paths and images", async () => {
    const session = await client.create(
      new Manifest({
        entries: {
          "task.md": file({ content: "count the files\n" }),
          "notes.txt": localFile({ src: "test/fixtures/notes.txt" }),
          project: localDir({ src: "test/fixtures/project" }),
          out: dir({ permissions: { owner: 7, group: 7, other: 7 } }),
        },
        environment: { FROM_MANIFEST: "manifest" },
      })
    );
    sessions.push(session);

    const listing = await session.execCommand({
      cmd: 'echo "$FROM_CLIENT $FROM_MANIFEST"; pwd; find . -type f | sort; echo oops >&2; exit 4',
    });
    expect(listing).toContain("Process exited with code 4");
    expect(listing).toContain("client manifest\n/workspace\n");
    expect(listing).toContain(
      "./notes.txt\n./project/lib/values.py\n./project/main.py\n./task.md\n"
    );
    expect(listing).toContain("oops");

    const asUser = await session.exec({ cmd: "id -un; pwd", workdir: "out", runAs: "kumoba" });
    expect(asUser).toMatchObject({ exitCode: 0, stdout: "kumoba\n/workspace/out\n" });

    const editor = session.createEditor();
    await editor.createFile({
      type: "create_file",
      path: "src/app.py",
      diff: "+x = 1\n+print(x)\n",
    });
    await editor.updateFile({
      type: "update_file",
      path: "src/app.py",
      diff: "@@\n-x = 1\n+x = 2\n print(x)\n",
    });
    expect(text(await session.readFile({ path: "src/app.py" }))).toContain("x = 2\nprint(x)");
    expect(text(await session.readFile({ path: "/workspace/notes.txt" }))).toBe("fixture notes\n");
    expect(text(await session.readFile({ path: "project/lib/values.py", maxBytes: 5 }))).toBe(
      "VALUE"
    );
    await editor.deleteFile({ type: "delete_file", path: "src/app.py" });
    expect(await session.pathExists("src/app.py")).toBe(false);
    expect(await session.directoryExists("src")).toBe(true);

    const entries = await session.listDir({ path: "." });
    expect(entries.map((entry) => `${entry.type}:${entry.name}`).sort()).toEqual([
      "dir:out",
      "dir:project",
      "dir:src",
      "file:notes.txt",
      "file:task.md",
    ]);

    await expect(session.readFile({ path: "missing.txt" })).rejects.toBeInstanceOf(
      SandboxWorkspaceReadNotFoundError
    );
    await session.execCommand({ cmd: "ln -s /etc etc-link && ln -s nonexist/../etc-link tricky" });
    await expect(session.readFile({ path: "etc-link/passwd" })).rejects.toBeInstanceOf(
      SandboxPathResolutionError
    );
    await expect(
      editor.createFile({ type: "create_file", path: "tricky/escaped", diff: "+x\n" })
    ).rejects.toBeInstanceOf(SandboxPathResolutionError);
    expect((await session.exec({ cmd: "test -e /etc/escaped" })).exitCode).toBe(1);

    await session.materializeEntry({ path: "pixel.png", entry: file({ content: PNG }) });
    const image = await session.viewImage({ path: "pixel.png" });
    expect(JSON.stringify(image)).toContain("image/png");
  });

  it("moves a workspace between sandboxes and resumes from serialized state", async () => {
    const first = await client.create(
      new Manifest({
        entries: {
          "keep.txt": file({ content: "kept\n" }),
          "cache/scratch.txt": file({ content: "scratch\n", ephemeral: true }),
        },
      })
    );
    sessions.push(first);
    await first.execCommand({ cmd: "mkdir -p data && echo made > data/later.txt" });
    const archive = await first.persistWorkspace();

    const second = await client.create(
      new Manifest({ entries: { "old.txt": file({ content: "old\n" }) } })
    );
    sessions.push(second);
    await second.hydrateWorkspace(archive);
    expect(text(await second.readFile({ path: "data/later.txt" }))).toBe("made\n");
    expect(text(await second.readFile({ path: "keep.txt" }))).toBe("kept\n");
    expect(await second.pathExists("cache/scratch.txt")).toBe(false);
    expect(await second.pathExists("old.txt")).toBe(false);

    const serialized = JSON.parse(JSON.stringify(await client.serializeSessionState(first.state)));
    const resumed = await client.resume(await client.deserializeSessionState(serialized));
    expect(resumed.state.sandboxId).toBe(first.state.sandboxId);
    expect(await resumed.execCommand({ cmd: "cat keep.txt data/later.txt" })).toContain(
      "kept\nmade\n"
    );

    const endpoint = await first.resolveExposedPort(8080);
    expect(endpoint.url).toContain("/v1/preview/");

    await first.close();
    expect(await first.running()).toBe(false);
    expect(await kumoba?.find(first.state.sandboxId)).toBeUndefined();
  });

  it("runs a SandboxAgent turn through the runner with a scripted model", async () => {
    setTracingDisabled(true);
    const model = new ScriptedModel([
      [functionCall("exec_command", { cmd: "cat task.md && uname -s" }, { callId: "exec-1" })],
      [
        {
          type: "apply_patch_call",
          callId: "patch-1",
          status: "completed",
          operation: { type: "create_file", path: "answer.txt", diff: "+42\n" },
        },
      ],
      [functionCall("exec_command", { cmd: "cat answer.txt" }, { callId: "exec-2" })],
      [assistantMessage("The answer is in answer.txt.")],
    ]);
    const agent = new SandboxAgent({
      name: "Kumoba tester",
      model,
      instructions: "Use the sandbox.",
      defaultManifest: new Manifest({ entries: { "task.md": file({ content: "find 42\n" }) } }),
    });

    const before = (await kumoba?.list({ labels: label }))?.length;
    const result = await run(agent, "Go.", { sandbox: { client } });

    expect(result.finalOutput).toBe("The answer is in answer.txt.");
    const tools = model.firstCall?.request.tools.map((tool) => tool.name);
    expect(tools).toEqual(expect.arrayContaining(["exec_command", "apply_patch", "view_image"]));
    const outputs = model.calls.slice(1).map((call) => JSON.stringify(call.request.input));
    expect(outputs[0]).toContain("find 42");
    expect(outputs[0]).toContain("Linux");
    expect(outputs[2]).toContain("Process exited with code 0");
    expect(outputs[2]).toContain("42");
    model.assertComplete();
    expect(await kumoba?.list({ labels: label })).toHaveLength(before ?? -1);
  });

  it("keeps a session you create across runs and adds the agent's manifest entries", async () => {
    setTracingDisabled(true);
    const session = await client.create({
      manifest: new Manifest({ entries: { "base.txt": file({ content: "base\n" }) } }),
    });
    sessions.push(session);
    const model = new ScriptedModel([
      [functionCall("exec_command", { cmd: "echo one > run1.txt" }, { callId: "a-1" })],
      [assistantMessage("first done")],
      [functionCall("exec_command", { cmd: "cat base.txt extra.txt run1.txt" }, { callId: "b-1" })],
      [assistantMessage("second done")],
    ]);
    const agent = new SandboxAgent({
      name: "Kumoba session tester",
      model,
      instructions: "Use the sandbox.",
      defaultManifest: new Manifest({ entries: { "extra.txt": file({ content: "extra\n" }) } }),
    });

    expect((await run(agent, "First.", { sandbox: { session } })).finalOutput).toBe("first done");
    expect(await session.running()).toBe(true);
    expect((await run(agent, "Second.", { sandbox: { session } })).finalOutput).toBe("second done");

    expect(JSON.stringify(model.lastCall?.request.input)).toContain("base\\nextra\\none\\n");
    expect(Object.keys(session.state.manifest.entries).sort()).toEqual(["base.txt", "extra.txt"]);
    model.assertComplete();
  });

  it("resumes a paused run from serialized RunState in the same sandbox", async () => {
    setTracingDisabled(true);
    const model = new ScriptedModel([
      [functionCall("exec_command", { cmd: "echo before > state.txt" }, { callId: "r-1" })],
      [functionCall("publish", { name: "report" }, { callId: "r-2" })],
      [functionCall("exec_command", { cmd: "cat state.txt" }, { callId: "r-3" })],
      [assistantMessage("published")],
    ]);
    const publish = tool({
      name: "publish",
      description: "Publish a report.",
      parameters: z.object({ name: z.string() }),
      needsApproval: true,
      execute: async ({ name }) => `published ${name}`,
    });
    const agent = new SandboxAgent({
      name: "Kumoba approval tester",
      model,
      instructions: "Use the sandbox.",
      tools: [publish],
    });

    const paused = await run(agent, "Go.", { sandbox: { client } });
    const [approval] = paused.interruptions;
    expect(approval?.name).toBe("publish");
    expect(await kumoba?.list({ labels: label })).toHaveLength(1);

    const restored = await RunState.fromString(agent, paused.state.toString());
    const [pending] = restored.getInterruptions();
    if (pending === undefined) throw new Error("the restored run has no interruption");
    restored.approve(pending);
    const resume = vi.spyOn(client, "resume");
    const finished = await run(agent, restored, { sandbox: { client } });
    expect(resume).toHaveBeenCalledTimes(1);
    resume.mockRestore();

    expect(finished.finalOutput).toBe("published");
    expect(JSON.stringify(model.lastCall?.request.input)).toContain("before");
    model.assertComplete();
    expect(await kumoba?.list({ labels: label })).toEqual([]);
  });
});
