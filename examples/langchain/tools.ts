import { posix } from "node:path";
import type { Sandbox } from "kumoba";
import { tool } from "langchain";
import { z } from "zod";

const interpreters = {
  python: ["python3", "-c"],
  javascript: ["node", "-e"],
  bash: ["bash", "-c"],
} as const;

export function createTools(sandbox: Sandbox) {
  return [
    tool(
      async ({ language, code }, config) => {
        const result = await sandbox.run([...interpreters[language], code], {
          cwd: "/workspace",
          timeoutMs: 60_000,
          maxOutputBytes: 64 * 1024,
          signal: config?.signal,
        });
        return JSON.stringify({
          exitCode: result.exitCode,
          stdout: result.stdout,
          stderr: result.stderr,
          timedOut: result.timedOut,
          truncated: result.truncated,
        });
      },
      {
        name: "run_code",
        description:
          "Run Python, JavaScript or Bash code in an isolated Linux VM. Returns the exit code, stdout and stderr. Files in /workspace persist between calls.",
        schema: z.object({
          language: z.enum(["python", "javascript", "bash"]),
          code: z.string().describe("Source code to run"),
        }),
      }
    ),
    tool(
      async ({ path, content }) => {
        await sandbox.files.mkdir(posix.dirname(path));
        await sandbox.files.write(path, content);
        return `Wrote ${path}`;
      },
      {
        name: "write_file",
        description: "Write a text file in the VM, creating parent directories.",
        schema: z.object({
          path: z.string().describe("Absolute path, for example /workspace/main.py"),
          content: z.string(),
        }),
      }
    ),
    tool(async ({ path }) => sandbox.files.readText(path), {
      name: "read_file",
      description: "Read a text file from the VM.",
      schema: z.object({
        path: z.string().describe("Absolute path, for example /workspace/output.txt"),
      }),
    }),
  ];
}
