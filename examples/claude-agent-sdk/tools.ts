import { posix } from "node:path";
import { createSdkMcpServer, tool } from "@anthropic-ai/claude-agent-sdk";
import type { Sandbox } from "kumoba";
import { z } from "zod";

const interpreters = {
  python: ["python3", "-c"],
  javascript: ["node", "-e"],
  bash: ["bash", "-c"],
} as const;

function text(value: unknown) {
  return { content: [{ type: "text" as const, text: JSON.stringify(value) }] };
}

export function createTools(sandbox: Sandbox) {
  return [
    tool(
      "run_code",
      "Run Python, JavaScript or Bash code in an isolated Linux VM. Returns the exit code, stdout and stderr. Files in /workspace persist between calls.",
      {
        language: z.enum(["python", "javascript", "bash"]),
        code: z.string().describe("Source code to run"),
      },
      async ({ language, code }) => {
        const result = await sandbox.run([...interpreters[language], code], {
          cwd: "/workspace",
          timeoutMs: 60_000,
          maxOutputBytes: 64 * 1024,
        });
        return text({
          exitCode: result.exitCode,
          stdout: result.stdout,
          stderr: result.stderr,
          timedOut: result.timedOut,
          truncated: result.truncated,
        });
      }
    ),
    tool(
      "write_file",
      "Write a text file in the VM, creating parent directories.",
      {
        path: z.string().describe("Absolute path, for example /workspace/main.py"),
        content: z.string(),
      },
      async ({ path, content }) => {
        await sandbox.files.mkdir(posix.dirname(path));
        await sandbox.files.write(path, content);
        return text({ written: path });
      }
    ),
    tool(
      "read_file",
      "Read a text file from the VM.",
      { path: z.string().describe("Absolute path, for example /workspace/output.txt") },
      async ({ path }) => text({ content: await sandbox.files.readText(path) })
    ),
    tool("screenshot", "Take a screenshot of the VM's Linux desktop.", {}, async () => {
      await sandbox.desktop.start();
      const png = await sandbox.desktop.screenshot();
      return { content: [{ type: "image" as const, data: png.toString("base64"), mimeType: "image/png" }] };
    }),
  ];
}

export function createKumobaServer(sandbox: Sandbox) {
  return createSdkMcpServer({ name: "kumoba", version: "1.0.0", tools: createTools(sandbox) });
}
