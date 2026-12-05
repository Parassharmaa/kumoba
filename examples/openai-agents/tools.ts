import { posix } from "node:path";
import { type Computer, tool } from "@openai/agents";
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
  return [
    tool({
      name: "run_code",
      description:
        "Run Python, JavaScript or Bash code in an isolated Linux VM. Returns the exit code, stdout and stderr. Files in /workspace persist between calls.",
      parameters: z.object({
        language: z.enum(["python", "javascript", "bash"]),
        code: z.string().describe("Source code to run"),
      }),
      execute: async ({ language, code }, _context, details) =>
        summary(
          await sandbox.run([...interpreters[language], code], {
            cwd: "/workspace",
            timeoutMs: 60_000,
            maxOutputBytes: 64 * 1024,
            signal: details?.signal,
          })
        ),
    }),
    tool({
      name: "write_file",
      description: "Write a text file in the VM, creating parent directories.",
      parameters: z.object({
        path: z.string().describe("Absolute path, for example /workspace/main.py"),
        content: z.string(),
      }),
      execute: async ({ path, content }) => {
        await sandbox.files.mkdir(posix.dirname(path));
        await sandbox.files.write(path, content);
        return { written: path };
      },
    }),
    tool({
      name: "read_file",
      description: "Read a text file from the VM.",
      parameters: z.object({
        path: z.string().describe("Absolute path, for example /workspace/output.txt"),
      }),
      execute: async ({ path }) => ({ content: await sandbox.files.readText(path) }),
    }),
  ];
}

const keyNames: Record<string, string> = {
  ARROWUP: "Up",
  ARROWDOWN: "Down",
  ARROWLEFT: "Left",
  ARROWRIGHT: "Right",
};

function keyName(key: string): string {
  const upper = key.toUpperCase();
  return keyNames[upper] ?? (key.length === 1 ? key.toLowerCase() : key);
}

export async function createComputer(sandbox: Sandbox): Promise<Computer> {
  const desktop = sandbox.desktop;
  await desktop.start();
  const { width, height } = await desktop.display();
  return {
    environment: "ubuntu",
    dimensions: [width, height],
    screenshot: async () => (await desktop.screenshot()).toString("base64"),
    click: async (x, y, button) => {
      if (button === "back") return desktop.hotkey("alt+Left");
      if (button === "forward") return desktop.hotkey("alt+Right");
      return desktop.click(x, y, {
        button: button === "right" ? "right" : button === "wheel" ? "middle" : "left",
      });
    },
    doubleClick: (x, y) => desktop.click(x, y, { double: true }),
    scroll: (x, y, _scrollX, scrollY) =>
      desktop.scroll(
        x,
        y,
        scrollY < 0 ? "up" : "down",
        Math.max(1, Math.round(Math.abs(scrollY) / 100))
      ),
    type: (text) => desktop.type(text),
    wait: () => new Promise((resolve) => setTimeout(resolve, 1000)),
    move: (x, y) => desktop.move(x, y),
    keypress: (keys) => desktop.hotkey(keys.map(keyName).join("+")),
    drag: async (path) => {
      const start = path[0];
      const end = path[path.length - 1];
      if (start && end) await desktop.drag({ x: start[0], y: start[1] }, { x: end[0], y: end[1] });
    },
  };
}
