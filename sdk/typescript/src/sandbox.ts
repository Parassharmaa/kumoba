import type { Readable } from "node:stream";
import { type Api, type ExecEvent, type ExecRequest, toCheckpointInfo, toInfo } from "./api.js";
import { Browser } from "./browser.js";
import { Desktop } from "./desktop.js";
import { KumobaError } from "./errors.js";
import { Files } from "./files.js";
import { abortedError, readBody, withDeadline } from "./http.js";
import { toNetwork } from "./network.js";
import { toArgv } from "./shell.js";
import type {
  CallOptions,
  CheckpointInfo,
  CreateCheckpointOptions,
  Exposed,
  ExposeOptions,
  ForkOptions,
  HibernateOptions,
  ProxyOptions,
  ProxyResponse,
  ResetOptions,
  RunOptions,
  RunResult,
  SandboxInfo,
  SandboxState,
  Secret,
  StopOptions,
  UpdateOptions,
  UpdateResult,
} from "./types.js";

const DEFAULT_TIMEOUT_MS = 10 * 60 * 1000;
const DEFAULT_MAX_OUTPUT_BYTES = 1024 * 1024;
const DESKTOP_START_LINK_SECONDS = 60;

export type SandboxContext = {
  api: Api;
  defaultUser: string | undefined;
  publicUrl: string | null;
};

/** One microVM. Obtain it from `Kumoba.create`, `Kumoba.get` or `Kumoba.list`. */
export class Sandbox implements AsyncDisposable {
  readonly id: string;
  readonly files: Files;
  readonly browser: Browser;
  readonly desktop: Desktop;
  private current: SandboxInfo;
  private readonly defaultUser: string | undefined;

  constructor(
    private readonly context: SandboxContext,
    info: SandboxInfo
  ) {
    this.id = info.id;
    this.current = info;
    this.defaultUser = context.defaultUser;
    this.browser = new Browser(context.api, this.id);
    this.files = new Files(context.api, this.id, this.defaultUser, async (command, options) =>
      this.run(command, options)
    );
    const asUser = (input: import("./desktop.js").DesktopAction) =>
      this.defaultUser === undefined ? input : { user: this.defaultUser, ...input };
    this.desktop = new Desktop(async (command, options) => this.run(command, options), this.files, {
      start: async (signal, size) =>
        context.api.desktop(
          this.id,
          DESKTOP_START_LINK_SECONDS,
          undefined,
          signal,
          this.defaultUser,
          size
        ),
      observe: (settle, signal) =>
        context.api.screenshotWithState(this.id, settle, this.defaultUser, signal),
      tree: (options, signal) => context.api.uiTree(this.id, options, this.defaultUser, signal),
      action: (input, stateId, signal) =>
        context.api.action(this.id, asUser(input), stateId, signal),
      actions: (inputs, stateId, signal) =>
        context.api.actions(this.id, inputs.map(asUser), stateId, signal),
      settledScreenshot: async (signal) =>
        context.api.screenshot(this.id, true, this.defaultUser, signal),
      key: async (key, signal) => context.api.key(this.id, key, this.defaultUser, signal),
      liveView: async (options) => {
        const view = await context.api.desktop(
          this.id,
          options.ttlSeconds ?? 600,
          options.viewer,
          options.signal,
          this.defaultUser
        );
        if (options.watchOnly !== true) return { ...this.link(view), viewer: view.viewer };
        if (view.watchPath === undefined) {
          throw new KumobaError(
            "this sandbox's live view has no watch-only link; it needs a newer image and kumobad",
            { code: "upgrade_required" }
          );
        }
        return {
          ...this.link({ url: view.watchUrl, path: view.watchPath, expiresAtMs: view.expiresAtMs }),
          viewer: "stream",
        };
      },
    });
  }

  /** Last known state. Call `refresh()` for a fresh copy. */
  get info(): SandboxInfo {
    return this.current;
  }

  get state(): SandboxState {
    return this.current.state;
  }

  get labels(): Record<string, string> {
    return this.current.labels;
  }

  async refresh(options: CallOptions = {}): Promise<SandboxInfo> {
    this.current = toInfo(
      await withDeadline(options, (signal) => this.context.api.get(this.id, signal))
    );
    return this.current;
  }

  /** Boot the VM. No-op when it is already running. */
  async start(options: CallOptions = {}): Promise<void> {
    this.current = toInfo(
      await withDeadline(options, (signal) => this.context.api.start(this.id, signal))
    );
  }

  /** Shut the VM down; its disk is kept and `start()` resumes from it. */
  async stop(options: StopOptions = {}): Promise<void> {
    this.current = toInfo(
      await withDeadline(options, (signal) =>
        this.context.api.stop(this.id, { signal, ifIdleForMs: options.ifIdleForMs })
      )
    );
  }

  /**
   * Freeze the VM's vCPUs. Its processes and memory stay in RAM, and `resume()`, or any
   * command or file call, picks up where it left off. Supports Linux guests on x86_64 Linux, arm64 Linux or Apple silicon
   * and macOS guests on Apple silicon.
   */
  async pause(options: CallOptions = {}): Promise<void> {
    this.current = toInfo(
      await withDeadline(options, (signal) => this.context.api.pause(this.id, signal))
    );
  }

  /** Resume a paused sandbox, or restore a hibernated one with its processes and memory. */
  async resume(options: CallOptions = {}): Promise<void> {
    this.current = toInfo(
      await withDeadline(options, (signal) => this.context.api.resume(this.id, signal))
    );
  }

  /**
   * Save the VM's memory next to its disk and stop it, freeing its RAM. The next command, `resume()` or
   * `start()` restores it with every process where it was; `stop()` discards the saved memory.
   * Supports Linux guests on x86_64 Linux, arm64 Linux or Apple silicon.
   * ARM Linux guests need a kernel GICv3. Native macOS guests need Apple silicon and APFS.
   * Restore a macOS guest on the same Mac. A failed restore keeps its save for retry.
   */
  async hibernate(options: HibernateOptions = {}): Promise<void> {
    this.current = toInfo(
      await withDeadline(options, (signal) =>
        this.context.api.hibernate(this.id, signal, options.ifIdleForMs)
      )
    );
  }

  /**
   * Copy this started sandbox, memory and disk, into `count` new started sandboxes (1 by
   * default, up to 16) that carry on from the same moment, each with its own disk, random
   * seed and machine id. They keep its network policy and labels, not its secrets.
   * Needs a Linux guest and, on ARM, a kernel GICv3.
   */
  async fork(options: ForkOptions = {}): Promise<Sandbox[]> {
    const summaries = await withDeadline(options, (signal) =>
      this.context.api.fork(this.id, options, signal)
    );
    return summaries.map((summary) => new Sandbox(this.context, toInfo(summary)));
  }

  /** Capture an immutable reusable checkpoint (memory + CoW disk) from this sandbox. */
  async checkpoint(options: CreateCheckpointOptions = {}): Promise<CheckpointInfo> {
    const summary = await withDeadline(options, (signal) =>
      this.context.api.createCheckpoint(
        { sandboxId: this.id, name: options.name, labels: options.labels },
        signal
      )
    );
    return toCheckpointInfo(summary);
  }

  /**
   * Reset this sandbox in place to a clean state from a checkpoint (or its current checkpoint /
   * base image if omitted), preserving its id, labels, network policy, egress routes, secrets,
   * and running slot.
   */
  async reset(options: ResetOptions = {}): Promise<void> {
    this.current = toInfo(
      await withDeadline(options, (signal) =>
        this.context.api.reset(this.id, options.checkpoint, signal)
      )
    );
  }

  /** Destroy the VM and its disk. */
  async delete(options: CallOptions = {}): Promise<void> {
    await withDeadline(options, (signal) => this.context.api.delete(this.id, signal));
    this.current = { ...this.current, state: "destroyed" };
  }

  /**
   * Stream this stopped sandbox as an archive that `Kumoba.import()` recreates, on this host or
   * another. The archive holds the whole disk as the guest sees it, the labels and the settings,
   * not secrets. Throws status 409 while the sandbox runs.
   */
  async export(options: CallOptions = {}): Promise<Readable> {
    return withDeadline(options, (signal) => this.context.api.exportSandbox(this.id, signal));
  }

  async update(options: UpdateOptions): Promise<UpdateResult> {
    const {
      labels,
      autoStopMinutes,
      autoHibernateMinutes,
      autoDeleteMinutes,
      network,
      dropUnreachableSecrets,
      egressRoutes,
    } = options;
    const patch = {
      ...(labels === undefined ? {} : { labels }),
      ...(autoStopMinutes === undefined ? {} : { autoStopMinutes }),
      ...(autoHibernateMinutes === undefined ? {} : { autoHibernateMinutes }),
      ...(autoDeleteMinutes === undefined ? {} : { autoDeleteMinutes }),
      ...(network === undefined ? {} : { network: toNetwork(network) }),
      ...(dropUnreachableSecrets === undefined ? {} : { dropUnreachableSecrets }),
      ...(egressRoutes === undefined ? {} : { egressRoutes }),
    };
    const { droppedSecrets, ...summary } = await withDeadline(options, (signal) =>
      this.context.api.update(this.id, patch, signal)
    );
    this.current = toInfo(summary);
    return droppedSecrets === undefined ? this.current : { ...this.current, droppedSecrets };
  }

  /**
   * Run a command and wait for it to finish.
   * A string runs through `/bin/sh -c`; an array is an argv.
   */
  async run(command: string | readonly string[], options: RunOptions = {}): Promise<RunResult> {
    const request = execRequest(command, options, options.user ?? this.defaultUser);
    return collectRun(
      (onEvent) => this.context.api.exec(this.id, request, onEvent, options.signal),
      options
    );
  }

  /**
   * Make a guest TCP port reachable through kumobad for a limited time.
   * `url` is under `publicUrl` when the client has one, otherwise it is the link kumobad returns,
   * `null` when kumobad has no preview listener. `path` is always set.
   */
  async expose(port: number, options: ExposeOptions = {}): Promise<Exposed> {
    const preview = await withDeadline(options, (signal) =>
      this.context.api.preview(this.id, port, options.ttlSeconds ?? 600, signal)
    );
    return this.link(preview);
  }

  /**
   * Build the programmatic API port proxy path for `port` and an optional guest `path`
   * (for custom HTTP/WebSocket clients such as `ws` or Playwright).
   */
  proxyPath(port: number, path = "/"): string {
    return this.context.api.portProxyPath(this.id, port, path);
  }

  /** Alias for {@link proxyPath}. */
  portProxyPath(port: number, path = "/"): string {
    return this.proxyPath(port, path);
  }

  /**
   * Send an HTTP/1.1 request to a TCP port listening inside the sandbox via kumobad's
   * header-authenticated port proxy (`/v1/sandboxes/{id}/ports/{port}/proxy[/{*path}]`).
   * Preserves status codes, `Content-Type`, `Cookie`, `Set-Cookie`, `Origin`, `Range`, `ETag`,
   * and custom headers, and works even when `network` is `"blocked"`.
   */
  async proxy(port: number, options: ProxyOptions = {}): Promise<ProxyResponse> {
    const response = await withDeadline(options, (signal) =>
      this.context.api.proxyPort(this.id, port, options, signal)
    );
    const bytes = (maxBytes?: number) => readBody(response, maxBytes);
    const text = async (maxBytes?: number) => (await bytes(maxBytes)).toString("utf8");
    const json = async <T = unknown>(maxBytes?: number): Promise<T> =>
      JSON.parse(await text(maxBytes)) as T;
    return {
      status: response.statusCode ?? 500,
      headers: { ...response.headers },
      body: response,
      bytes,
      text,
      json,
    };
  }

  /** Alias for {@link proxy}. */
  async portProxy(port: number, options: ProxyOptions = {}): Promise<ProxyResponse> {
    return this.proxy(port, options);
  }

  private link(preview: {
    url?: string | null | undefined;
    path: string;
    token?: string | undefined;
    proxyPath?: string | undefined;
    wildcardUrl?: string | null | undefined;
    bootstrapUrl?: string | null | undefined;
    expiresAtMs: number;
  }): Exposed {
    const base = this.context.publicUrl;
    return {
      path: preview.path,
      url: base === null ? (preview.url ?? null) : `${base.replace(/\/$/, "")}${preview.path}`,
      expiresAt: new Date(preview.expiresAtMs),
      ...(preview.token === undefined ? {} : { token: preview.token }),
      ...(preview.proxyPath === undefined ? {} : { proxyPath: preview.proxyPath }),
      ...(preview.wildcardUrl === undefined ? {} : { wildcardUrl: preview.wildcardUrl }),
      ...(preview.bootstrapUrl === undefined ? {} : { bootstrapUrl: preview.bootstrapUrl }),
    };
  }

  /**
   * Attach secrets. The guest only sees placeholders in `envVars`; kumobad swaps
   * in the real value on HTTPS requests to `hosts`. Returns the mounted variable names.
   */
  async setSecrets(secrets: readonly Secret[], options: CallOptions = {}): Promise<string[]> {
    return withDeadline(options, (signal) => this.context.api.putSecrets(this.id, secrets, signal));
  }

  /** `await using sandbox = await kumoba.create()` deletes the sandbox on scope exit. */
  async [Symbol.asyncDispose](): Promise<void> {
    if (this.current.state === "destroyed") return;
    await this.delete();
  }
}

export function execRequest(
  command: string | readonly string[],
  options: RunOptions,
  user: string | undefined
): ExecRequest {
  return {
    argv: toArgv(command),
    ...(options.cwd !== undefined ? { cwd: options.cwd } : {}),
    ...(options.env !== undefined ? { env: options.env } : {}),
    timeoutMs: options.timeoutMs ?? DEFAULT_TIMEOUT_MS,
    ...(user !== undefined ? { user } : {}),
  };
}

export async function collectRun(
  stream: (onEvent: (event: ExecEvent) => void) => Promise<void>,
  options: RunOptions
): Promise<RunResult> {
  const maxBytes = options.maxOutputBytes ?? DEFAULT_MAX_OUTPUT_BYTES;
  const stdout = new OutputBuffer(maxBytes, options.onStdout);
  const stderr = new OutputBuffer(maxBytes, options.onStderr);
  let exit: Extract<ExecEvent, { type: "exit" }> | undefined;
  let failure: Extract<ExecEvent, { type: "error" }> | undefined;
  await stream((event) => {
    switch (event.type) {
      case "stdout":
        stdout.push(event.data);
        break;
      case "stderr":
        stderr.push(event.data);
        break;
      case "exit":
        exit = event;
        break;
      case "error":
        failure = event;
        break;
      case "sandbox":
        break;
    }
  });
  if (failure !== undefined) {
    throw new KumobaError(`kumobad could not run the command: ${failure.message}`, {
      status: 502,
      code: failure.error ?? "daemon_error",
      ...(failure.reason === undefined ? {} : { reason: failure.reason }),
    });
  }
  if (exit === undefined) {
    if (options.signal?.aborted) throw abortedError(options.signal);
    throw new KumobaError("kumobad output stream ended before the command exited", {
      status: 502,
      code: "protocol",
      retryable: false,
      reason: "outcome_unknown",
    });
  }
  const exitCode = exit.exitCode;
  return {
    exitCode,
    stdout: stdout.text(),
    stderr: stderr.text(),
    timedOut: exit.timedOut,
    ...(exit.signal !== undefined ? { signal: exit.signal } : {}),
    ok: exitCode === 0,
    truncated: stdout.truncated || stderr.truncated,
  };
}

class OutputBuffer {
  private readonly chunks: Buffer[] = [];
  private kept = 0;
  truncated = false;
  private readonly decoder = new TextDecoder();

  constructor(
    private readonly limit: number,
    private readonly listener: ((text: string) => void) | undefined
  ) {}

  push(base64: string): void {
    const bytes = Buffer.from(base64, "base64");
    if (this.listener) this.listener(this.decoder.decode(bytes, { stream: true }));
    const room = this.limit - this.kept;
    if (room <= 0) {
      this.truncated = true;
      return;
    }
    if (bytes.length > room) {
      this.chunks.push(bytes.subarray(0, room));
      this.kept += room;
      this.truncated = true;
      return;
    }
    this.chunks.push(bytes);
    this.kept += bytes.length;
  }

  text(): string {
    return Buffer.concat(this.chunks).toString("utf8");
  }
}
