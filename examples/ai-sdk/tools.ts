import { posix } from "node:path";
import { tool } from "ai";
import type { RunResult, Sandbox } from "kumoba";
import { z } from "zod";

const interpreters = {
  python: ["python3", "-c"],
  javascript: ["node", "-e"],
  bash: ["bash", "-c"],
} as const;

function summary(result: RunResult) {
  return {
    exitCode: result.exitCode,
    stdout: result.stdout,
    stderr: result.stderr,
    timedOut: result.timedOut,
    truncated: result.truncated,
  };
}

export function createTools(sandbox: Sandbox) {
  return {
    run_code: tool({
      description:
        "Run Python, JavaScript or Bash code in an isolated Linux VM. Returns the exit code, stdout and stderr. Files in /workspace persist between calls.",
      inputSchema: z.object({
        language: z.enum(["python", "javascript", "bash"]),
        code: z.string().describe("Source code to run"),
      }),
      execute: async ({ language, code }, { abortSignal }) =>
        summary(
          await sandbox.run([...interpreters[language], code], {
            cwd: "/workspace",
            timeoutMs: 60_000,
            maxOutputBytes: 64 * 1024,
            signal: abortSignal,
          })
        ),
    }),
    write_file: tool({
      description: "Write a text file in the VM, creating parent directories.",
      inputSchema: z.object({
        path: z.string().describe("Absolute path, for example /workspace/main.py"),
        content: z.string(),
      }),
      execute: async ({ path, content }) => {
        await sandbox.files.mkdir(posix.dirname(path));
        await sandbox.files.write(path, content);
        return { written: path };
      },
    }),
    read_file: tool({
      description: "Read a text file from the VM.",
      inputSchema: z.object({
        path: z.string().describe("Absolute path, for example /workspace/output.txt"),
      }),
      execute: async ({ path }) => ({ content: await sandbox.files.readText(path) }),
    }),
  };
}

export function createComputerTool(sandbox: Sandbox) {
  return tool({
    description:
      "Use the Linux desktop of the VM. Each action returns a screenshot taken after it. Coordinates are pixels from the top left.",
    inputSchema: z.object({
      action: z.enum(["screenshot", "click", "double_click", "type", "key", "scroll"]),
      x: z.number().int().optional(),
      y: z.number().int().optional(),
      text: z.string().optional().describe("Text for the type action"),
      keys: z.string().optional().describe("Keys for the key action, such as Return or ctrl+l"),
      direction: z.enum(["up", "down"]).optional(),
    }),
    execute: async ({ action, x = 0, y = 0, text = "", keys = "Return", direction = "down" }) => {
      const desktop = sandbox.desktop;
      switch (action) {
        case "click":
          await desktop.click(x, y);
          break;
        case "double_click":
          await desktop.click(x, y, { double: true });
          break;
        case "type":
          await desktop.type(text);
          break;
        case "key":
          await desktop.hotkey(keys);
          break;
        case "scroll":
          await desktop.scroll(x, y, direction, 3);
          break;
        case "screenshot":
          break;
      }
      return { png: (await desktop.screenshot()).toString("base64") };
    },
    toModelOutput: ({ output }) => ({
      type: "content",
      value: [{ type: "file", mediaType: "image/png", data: { type: "data", data: output.png } }],
    }),
  });
}
