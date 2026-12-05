import { posix } from "node:path";
import {
  type CreateOptions,
  type Exposed,
  type FileEntry,
  type GetOptions,
  KumobaError,
  type RunOptions,
  type RunResult,
  type SandboxInfo,
} from "kumoba";
import type { KumobaLike } from "../src/index.ts";

export type RunCall = { argv: readonly string[]; options: RunOptions };

function result(exitCode: number, stdout = "", stderr = ""): RunResult {
  return { exitCode, stdout, stderr, timedOut: false, ok: exitCode === 0, truncated: false };
}

function guestError(): KumobaError {
  return new KumobaError("guest operation failed: No such file or directory (os error 2)", {
    status: 422,
    code: "guest_error",
  });
}

export class FakeSandbox {
  readonly id: string;
  state: "started" | "stopped" | "destroyed" = "started";
  readonly runs: RunCall[] = [];
  readonly fileUsers: (string | undefined)[] = [];
  readonly guestFiles = new Map<string, Uint8Array>();
  readonly dirs = new Set<string>(["/", "/tmp"]);
  starts = 0;
  deletes = 0;
  failWrites = false;
  deleteFailures = 0;
  previewUrl: string | null = "http://127.0.0.1:7789/v1/preview/token/";
  exec: (argv: readonly string[]) => RunResult = () => result(0, "ok\n");
  readonly files = {
    read: async (path: string, options?: { user?: string }): Promise<Buffer> => {
      this.fileUsers.push(options?.user);
      const content = this.guestFiles.get(path);
      if (content === undefined) throw guestError();
      return Buffer.from(content);
    },
    write: async (path: string, content: unknown, options?: { user?: string }): Promise<void> => {
      this.fileUsers.push(options?.user);
      if (this.failWrites) throw new KumobaError("disk full", { status: 507, code: "disk_full" });
      if (!this.dirs.has(posix.dirname(path))) throw guestError();
      this.guestFiles.set(
        path,
        typeof content === "string" ? Buffer.from(content) : (content as Uint8Array)
      );
    },
    list: async (path: string): Promise<FileEntry[]> => {
      if (!this.dirs.has(path)) throw guestError();
      const children = new Map<string, FileEntry>();
      for (const dir of this.dirs) {
        if (dir !== path && posix.dirname(dir) === path) {
          children.set(dir, { name: posix.basename(dir), kind: "directory", size: 0 });
        }
      }
      for (const [file, content] of this.guestFiles) {
        if (posix.dirname(file) === path) {
          children.set(file, { name: posix.basename(file), kind: "file", size: content.length });
        }
      }
      return [...children.values()];
    },
  };

  constructor(id: string) {
    this.id = id;
  }

  exists(path: string): boolean {
    return this.dirs.has(path) || this.guestFiles.has(path);
  }

  async run(command: string | readonly string[], options: RunOptions = {}): Promise<RunResult> {
    const argv = typeof command === "string" ? ["/bin/sh", "-c", command] : command;
    this.runs.push({ argv, options });
    const [program, flag, script] = argv;
    if (program === "/bin/sh" && flag === "-c" && script?.startsWith("resolve()")) {
      return result(0, `${argv.slice(4).join("\n")}\n`);
    }
    if (program === "/bin/sh" && flag === "-c" && script?.startsWith("test -e ")) {
      const path = /^test -e '([^']*)'/.exec(script)?.[1] ?? "";
      if (script.includes("test -d")) return result(this.dirs.has(path) ? 0 : 1);
      return result(this.exists(path) ? 0 : 1);
    }
    if (program === "/bin/sh" && flag === "-c" && script?.startsWith("test -d ")) {
      const path = /^test -d '([^']*)'/.exec(script)?.[1] ?? "";
      return result(this.dirs.has(path) ? 0 : 1);
    }
    if (program === "mkdir") {
      let dir = argv.at(-1) ?? "/";
      while (dir !== "/") {
        this.dirs.add(dir);
        dir = posix.dirname(dir);
      }
      return result(0);
    }
    if (program === "rm") {
      const path = argv.at(-1) ?? "";
      if (!this.guestFiles.delete(path) && !argv.includes("-f")) {
        return result(1, "", `rm: can't remove '${path}': No such file or directory`);
      }
      return result(0);
    }
    if (program === "chmod") return result(0);
    return this.exec(argv);
  }

  async start(): Promise<void> {
    this.starts += 1;
    this.state = "started";
  }

  async delete(): Promise<void> {
    if (this.deleteFailures > 0) {
      this.deleteFailures -= 1;
      throw new KumobaError("busy", {
        status: 409,
        code: "conflict",
        retryable: true,
        retryAfterSeconds: 0,
      });
    }
    this.deletes += 1;
    this.state = "destroyed";
  }

  async refresh(): Promise<SandboxInfo> {
    return { state: this.state } as SandboxInfo;
  }

  async expose(port: number, options?: { ttlSeconds?: number }): Promise<Exposed> {
    return {
      path: `/v1/preview/${port}-${options?.ttlSeconds ?? 600}/`,
      url: this.previewUrl,
      expiresAt: new Date(Date.UTC(2030, 0, 1)),
    };
  }
}

export class FakeKumoba implements KumobaLike {
  readonly creates: CreateOptions[] = [];
  readonly gets: { id: string; options: GetOptions | undefined }[] = [];
  readonly sandboxes = new Map<string, FakeSandbox>();
  #next = 0;

  async create(options: CreateOptions): Promise<FakeSandbox> {
    this.creates.push(options);
    const sandbox = new FakeSandbox(`sb-${++this.#next}`);
    this.sandboxes.set(sandbox.id, sandbox);
    return sandbox;
  }

  async get(id: string, options?: GetOptions): Promise<FakeSandbox> {
    this.gets.push({ id, options });
    const sandbox = this.sandboxes.get(id);
    if (sandbox === undefined || sandbox.state === "destroyed") {
      throw new KumobaError("no such sandbox", {
        status: 404,
        code: "not_found",
        reason: "sandbox_not_found",
      });
    }
    return sandbox;
  }
}
