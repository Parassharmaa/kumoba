import { randomUUID } from "node:crypto";
import { posix } from "node:path";
import { applyDiff, type Editor, UserError } from "@openai/agents";
import {
  type ExecCommandArgs,
  type ExposedPortEndpoint,
  type ListDirectoryArgs,
  Manifest,
  type MaterializeEntryArgs,
  normalizeExposedPort,
  type ReadFileArgs,
  SandboxArchiveError,
  type SandboxArchiveLimits,
  type SandboxDirectoryEntry,
  type SandboxExecResult,
  SandboxProviderError,
  type SandboxSession,
  type SandboxSessionState,
  SandboxWorkspaceReadNotFoundError,
  type ViewImageArgs,
  type WorkspaceArchiveData,
  type WorkspaceArchiveOptions,
  WorkspacePathPolicy,
  type WriteStdinArgs,
} from "@openai/agents/sandbox";
import {
  elapsedSeconds,
  formatExecResponse,
  imageOutputFromBytes,
  mergeManifestDelta,
  mergeManifestEntryDelta,
  probeSandboxDirectoryExists,
  probeSandboxPathExists,
  toUint8Array,
  truncateOutput,
  withExclusiveSandboxManifestMutation,
} from "@openai/agents-core/sandbox/internal";
import type {
  Exposed,
  FileEntry,
  Files,
  RunOptions,
  RunResult,
  Sandbox,
  SandboxInfo,
} from "kumoba";
import { KumobaError } from "kumoba";
import { isNotFound, provider, providerError } from "./errors.ts";
import {
  assertEntrySupported,
  assertManifestSupported,
  type GuestWriter,
  materializeManifest,
  unsupported,
} from "./manifest.ts";
import { resolveGuestPath } from "./paths.ts";

export type KumobaSandboxHandle = Pick<
  Sandbox,
  "id" | "run" | "start" | "delete" | "refresh" | "expose"
> & {
  readonly files: Pick<Files, "read" | "write" | "list">;
};

export interface KumobaSandboxSessionState extends SandboxSessionState {
  sandboxId: string;
  environment: Record<string, string>;
  user?: string;
  commandTimeoutMs?: number;
  previewTtlSeconds?: number;
}

const DEFAULT_COMMAND_TIMEOUT_MS = 10 * 60 * 1000;
const DEFAULT_LOCAL_DIR_FILES = 8;

export class KumobaSandboxSession implements SandboxSession<KumobaSandboxSessionState> {
  readonly state: KumobaSandboxSessionState;
  readonly sandbox: KumobaSandboxHandle;
  readonly #localDirFiles: number;
  #archiveLimits: SandboxArchiveLimits | null | undefined;
  #deleted: Promise<void> | undefined;

  constructor(args: {
    state: KumobaSandboxSessionState;
    sandbox: KumobaSandboxHandle;
    localDirFiles?: number;
    archiveLimits?: SandboxArchiveLimits | null;
  }) {
    this.state = args.state;
    this.sandbox = args.sandbox;
    this.#localDirFiles = args.localDirFiles ?? DEFAULT_LOCAL_DIR_FILES;
    this.#archiveLimits = args.archiveLimits;
  }

  async start(): Promise<void> {
    await provider("start the sandbox", this.state.sandboxId, () => this.sandbox.start());
  }

  async running(): Promise<boolean> {
    try {
      const info: SandboxInfo = await this.sandbox.refresh();
      return info.state === "started";
    } catch {
      return false;
    }
  }

  async delete(): Promise<void> {
    this.#deleted ??= provider("delete the sandbox", this.state.sandboxId, async () => {
      try {
        await this.sandbox.delete();
      } catch (error) {
        if (!isNotFound(error)) throw error;
      }
    });
    try {
      await this.#deleted;
    } catch (error) {
      this.#deleted = undefined;
      throw error;
    }
  }

  async close(): Promise<void> {
    await this.delete();
  }

  supportsPty(): boolean {
    return false;
  }

  async writeStdin(_args: WriteStdinArgs): Promise<string> {
    throw unsupported(
      "pty",
      "has no interactive exec sessions: kumoba commands run with pipes and return when they exit."
    );
  }

  setArchiveLimits(limits?: SandboxArchiveLimits | null): void {
    this.#archiveLimits = limits;
  }

  async exec(args: ExecCommandArgs): Promise<SandboxExecResult> {
    if (args.tty) {
      throw unsupported(
        "tty",
        "cannot allocate a TTY: kumoba commands run with pipes and return when they exit."
      );
    }
    const timeoutMs = this.state.commandTimeoutMs ?? DEFAULT_COMMAND_TIMEOUT_MS;
    const cwd = this.#policy().resolve(args.workdir).path;
    const argv = [args.shell ?? "/bin/sh", args.login === false ? "-c" : "-lc", args.cmd];
    const started = Date.now();
    const result = await this.#run(argv, {
      cwd,
      env: this.state.environment,
      timeoutMs,
      user: args.runAs,
    });
    const notes = [
      result.timedOut ? `[kumoba: the command timed out after ${timeoutMs} ms]` : "",
      result.truncated ? "[kumoba: output over 1 MiB was cut]" : "",
    ];
    const combined = [result.stdout, result.stderr, ...notes]
      .filter((part) => part.trim().length > 0)
      .join("\n");
    const output = truncateOutput(combined, args.maxOutputTokens);
    return {
      output: output.text,
      stdout: result.stdout,
      stderr: result.stderr,
      wallTimeSeconds: elapsedSeconds(started),
      exitCode: result.exitCode,
      ...(output.originalTokenCount === undefined
        ? {}
        : { originalTokenCount: output.originalTokenCount }),
    };
  }

  async execCommand(args: ExecCommandArgs): Promise<string> {
    const result = await this.exec(args);
    return formatExecResponse({
      output: result.output,
      wallTimeSeconds: result.wallTimeSeconds,
      exitCode: result.exitCode ?? null,
      ...(result.originalTokenCount === undefined
        ? {}
        : { originalTokenCount: result.originalTokenCount }),
    });
  }

  async readFile(args: ReadFileArgs): Promise<Uint8Array> {
    const path = await this.#resolve(args.path, false, args.runAs);
    const bytes = await this.#read(path, args.runAs);
    return args.maxBytes !== undefined && bytes.byteLength > args.maxBytes
      ? bytes.subarray(0, args.maxBytes)
      : bytes;
  }

  async viewImage(args: ViewImageArgs) {
    const path = await this.#resolve(args.path, false, args.runAs);
    return imageOutputFromBytes(args.path, await this.#read(path, args.runAs));
  }

  async listDir(args: ListDirectoryArgs): Promise<SandboxDirectoryEntry[]> {
    const path = await this.#resolve(args.path, false, args.runAs);
    let entries: FileEntry[];
    try {
      entries = await this.sandbox.files.list(path, this.#fileOptions(args.runAs));
    } catch (error) {
      throw await this.#fileError("list a directory", path, args.runAs, error);
    }
    return entries.map((entry) => ({
      name: entry.name,
      path: posix.join(path, entry.name),
      type: entry.kind === "directory" ? "dir" : entry.kind === "file" ? "file" : "other",
    }));
  }

  async pathExists(path: string, runAs?: string): Promise<boolean> {
    const resolved = await this.#resolve(path, false, runAs);
    return probeSandboxPathExists({ path: resolved, runCommand: this.#probe(runAs) });
  }

  async directoryExists(path: string, runAs?: string): Promise<boolean> {
    const resolved = await this.#resolve(path, false, runAs);
    return probeSandboxDirectoryExists({ path: resolved, runCommand: this.#probe(runAs) });
  }

  createEditor(runAs?: string): Editor {
    const writer = this.#writer(runAs);
    return {
      createFile: async (operation) => {
        const path = await this.#resolve(operation.path, true, runAs);
        if (await probeSandboxPathExists({ path, runCommand: this.#probe(runAs) })) {
          throw new UserError(`Cannot create file because it already exists: ${operation.path}`);
        }
        await writer.mkdir(posix.dirname(path));
        await writer.write(path, applyDiff("", operation.diff, "create"));
        return {};
      },
      updateFile: async (operation) => {
        const path = await this.#resolve(operation.path, true, runAs);
        const destination =
          operation.moveTo === undefined
            ? path
            : await this.#resolve(operation.moveTo, true, runAs);
        const current = new TextDecoder().decode(await this.#read(path, runAs));
        await writer.mkdir(posix.dirname(destination));
        await writer.write(destination, applyDiff(current, operation.diff));
        if (destination !== path) await this.#must(["rm", "--", path], runAs);
        return {};
      },
      deleteFile: async (operation) => {
        const path = await this.#resolve(operation.path, true, runAs);
        await this.#must(["rm", "--", path], runAs);
        return {};
      },
    };
  }

  async materializeEntry(args: MaterializeEntryArgs): Promise<void> {
    await withExclusiveSandboxManifestMutation(this.state, async () => {
      const resolved = this.#policy().resolve(args.path, { forWrite: true });
      if (resolved.workspaceRelativePath === undefined || resolved.workspaceRelativePath === "") {
        throw new UserError(`Manifest entries must be inside the workspace root: ${args.path}`);
      }
      assertEntrySupported(resolved.workspaceRelativePath, args.entry);
      const single = new Manifest({
        root: this.state.manifest.root,
        entries: { [resolved.workspaceRelativePath]: structuredClone(args.entry) },
        extraPathGrants: this.state.manifest.extraPathGrants,
      });
      await materializeManifest(this.#writer(args.runAs), single, this.#localDirFiles);
      this.state.manifest = mergeManifestEntryDelta(
        this.state.manifest,
        resolved.workspaceRelativePath,
        args.entry
      );
    });
  }

  async applyManifest(manifest: Manifest, runAs?: string): Promise<void> {
    await withExclusiveSandboxManifestMutation(this.state, async () => {
      assertManifestSupported(manifest);
      await materializeManifest(this.#writer(runAs), manifest, this.#localDirFiles);
      this.state.manifest = mergeManifestDelta(this.state.manifest, manifest);
    });
  }

  async persistWorkspace(): Promise<Uint8Array> {
    const root = this.state.manifest.root;
    const excludes = [...this.state.manifest.ephemeralPersistencePaths()].flatMap((path) => [
      "--exclude",
      `./${path}`,
    ]);
    const archive = this.#archivePath();
    try {
      await this.#must(["tar", "-C", root, ...excludes, "-cf", archive, "."]);
      return await this.#read(archive, undefined, this.#archiveLimits?.maxInputBytes ?? undefined);
    } finally {
      await this.#run(["rm", "-f", "--", archive], {}).catch(() => undefined);
    }
  }

  async hydrateWorkspace(
    data: WorkspaceArchiveData,
    options: WorkspaceArchiveOptions = {}
  ): Promise<void> {
    const limits =
      options.archiveLimits === undefined ? this.#archiveLimits : options.archiveLimits;
    const bytes = await toUint8Array(data);
    if (typeof limits?.maxInputBytes === "number" && bytes.byteLength > limits.maxInputBytes) {
      throw new SandboxArchiveError(
        `Workspace archive is ${bytes.byteLength} bytes, over the ${limits.maxInputBytes} byte limit.`
      );
    }
    const root = this.state.manifest.root;
    const archive = this.#archivePath();
    try {
      await provider("upload the workspace archive", this.state.sandboxId, () =>
        this.sandbox.files.write(archive, bytes, this.#fileOptions())
      );
      await this.#checkArchive(archive, limits);
      await this.#must(["mkdir", "-p", "--", root]);
      await this.#must(["tar", "-C", root, "-xf", archive]);
    } finally {
      await this.#run(["rm", "-f", "--", archive], {}).catch(() => undefined);
    }
  }

  async resolveExposedPort(port: number): Promise<ExposedPortEndpoint> {
    const exposed: Exposed = await provider("expose a port", this.state.sandboxId, () =>
      this.sandbox.expose(
        normalizeExposedPort(port),
        this.state.previewTtlSeconds === undefined
          ? {}
          : { ttlSeconds: this.state.previewTtlSeconds }
      )
    );
    if (exposed.url === null) {
      throw new SandboxProviderError(
        "kumobad has no preview listener, so it cannot expose ports. Set KUMOBAD_PREVIEW_LISTEN or pass publicUrl to Kumoba.",
        { provider: "kumoba", port, path: exposed.path }
      );
    }
    const url = new URL(exposed.url);
    const tls = url.protocol === "https:";
    return {
      host: url.hostname.replace(/^\[(.*)\]$/, "$1"),
      port: url.port === "" ? (tls ? 443 : 80) : Number(url.port),
      tls,
      url: exposed.url,
      path: exposed.path,
      expiresAt: exposed.expiresAt.toISOString(),
    };
  }

  async #checkArchive(
    archive: string,
    limits: SandboxArchiveLimits | null | undefined
  ): Promise<void> {
    const names = (await this.#must(["tar", "-tf", archive])).stdout
      .split("\n")
      .filter((name) => name.length > 0);
    const unsafe = names.find(
      (name) => name.startsWith("/") || name.split("/").some((segment) => segment === "..")
    );
    if (unsafe !== undefined) {
      throw new SandboxArchiveError(`Workspace archive member escapes the workspace: ${unsafe}`);
    }
    if (typeof limits?.maxMembers === "number" && names.length > limits.maxMembers) {
      throw new SandboxArchiveError(
        `Workspace archive has ${names.length} members, over the ${limits.maxMembers} member limit.`
      );
    }
    if (typeof limits?.maxExtractedBytes === "number") {
      const listing = (await this.#must(["tar", "-tvf", archive])).stdout;
      const total = listing
        .split("\n")
        .map((line) => Number(line.trim().split(/\s+/)[2] ?? 0))
        .reduce((sum, size) => sum + (Number.isFinite(size) ? size : 0), 0);
      if (total > limits.maxExtractedBytes) {
        throw new SandboxArchiveError(
          `Workspace archive extracts to ${total} bytes, over the ${limits.maxExtractedBytes} byte limit.`
        );
      }
    }
  }

  #archivePath(): string {
    return `/tmp/kumoba-openai-agents-${randomUUID()}.tar`;
  }

  #policy(): WorkspacePathPolicy {
    return new WorkspacePathPolicy({
      root: this.state.manifest.root,
      extraPathGrants: this.state.manifest.extraPathGrants,
    });
  }

  #user(runAs: string | undefined): string | undefined {
    return runAs ?? this.state.user;
  }

  #fileOptions(runAs?: string): { user?: string } {
    const user = this.#user(runAs);
    return user === undefined ? {} : { user };
  }

  async #run(argv: string[], options: RunOptions): Promise<RunResult> {
    const user = this.#user(options.user);
    return provider("run a command", this.state.sandboxId, () =>
      this.sandbox.run(argv, { ...options, ...(user === undefined ? {} : { user }) })
    );
  }

  async #must(argv: string[], runAs?: string): Promise<RunResult> {
    const result = await this.#run(argv, { user: runAs });
    if (result.exitCode !== 0) {
      throw new SandboxProviderError(
        `${argv[0] ?? "command"} failed in the kumoba sandbox with exit ${String(result.exitCode)}: ${result.stderr.trim() || result.stdout.trim()}`,
        { provider: "kumoba", sandboxId: this.state.sandboxId, argv }
      );
    }
    return result;
  }

  #probe(runAs: string | undefined) {
    return async (command: string) => {
      const result = await this.#run(["/bin/sh", "-c", command], { user: runAs });
      return {
        status: result.exitCode,
        stdout: result.stdout,
        stderr: result.stderr,
        timedOut: result.timedOut,
      };
    };
  }

  async #resolve(path: string, forWrite: boolean, runAs: string | undefined): Promise<string> {
    return resolveGuestPath(this.state.manifest, path, forWrite, (argv) =>
      this.#run(argv, { user: runAs })
    );
  }

  async #read(path: string, runAs?: string, maxBytes?: number): Promise<Uint8Array> {
    try {
      return await this.sandbox.files.read(path, {
        ...this.#fileOptions(runAs),
        ...(maxBytes === undefined ? {} : { maxBytes }),
      });
    } catch (error) {
      throw await this.#fileError("read a file", path, runAs, error);
    }
  }

  async #fileError(
    operation: string,
    path: string,
    runAs: string | undefined,
    error: unknown
  ): Promise<unknown> {
    if (!(error instanceof KumobaError)) return error;
    const missing =
      error.code === "guest_error" &&
      !(await probeSandboxPathExists({ path, runCommand: this.#probe(runAs) }));
    if (!missing) return providerError(operation, this.state.sandboxId, error);
    return Object.assign(
      new SandboxWorkspaceReadNotFoundError(`Sandbox path not found: ${path}`, {
        provider: "kumoba",
        path,
      }),
      { cause: error }
    );
  }

  #writer(runAs: string | undefined): GuestWriter {
    return {
      mkdir: async (path) => {
        await this.#must(["mkdir", "-p", "--", path], runAs);
      },
      write: async (path, content) => {
        await provider("write a file", this.state.sandboxId, () =>
          this.sandbox.files.write(path, content, this.#fileOptions(runAs))
        );
      },
      chmod: async (path, mode) => {
        await this.#must(["chmod", mode, "--", path], runAs);
      },
    };
  }
}
