import { randomUUID } from "node:crypto";
import { z } from "zod";
import { KumobaError } from "./errors.js";
import type { Files } from "./files.js";
import { CLEANUP_TIMEOUT_MS, withDeadline } from "./http.js";
import { shellQuote } from "./shell.js";
import type {
  AccessibilityNode,
  CallOptions,
  DisplayInfo,
  Exposed,
  ExposeOptions,
  MouseButton,
  RunOptions,
  RunResult,
  ScreenshotOptions,
} from "./types.js";

const HELPER = "/usr/local/bin/kumoba-desktop";
const SCRATCH = "/tmp/kumoba-desktop";
/** Port of the noVNC websocket bridge the helper starts. */
export const DESKTOP_VNC_PORT = 6080;
/** Port of kumoba's own live view, which images built for 0.5 or later include. */
export const DESKTOP_STREAM_PORT = 6090;

const runningSchema = z.object({ running: z.boolean() });
const processesSchema = z.record(z.string(), z.boolean());
const displaySchema = z.object({
  displays: z.array(z.object({ isActive: z.boolean(), width: z.number(), height: z.number() })),
});
const positionSchema = z.object({ x: z.number(), y: z.number() });
const nodeSchema: z.ZodType<AccessibilityNode> = z.lazy(() =>
  z.object({
    role: z.string().optional(),
    name: z.string().optional(),
    states: z.array(z.string()).optional(),
    bounds: z
      .object({
        x: z.number().optional(),
        y: z.number().optional(),
        width: z.number().optional(),
        height: z.number().optional(),
      })
      .optional(),
    children: z.array(nodeSchema).optional(),
  })
);
const treeSchema = z.object({ root: nodeSchema.nullable(), truncated: z.boolean() });

export type DesktopProcess = "xvfb" | "xfce4" | "x11vnc" | "novnc" | "view";

export type DesktopStarted = Partial<Record<DesktopProcess, boolean>> & {
  watch?: boolean;
  painted?: boolean;
  warning?: string;
  /** The screen size in pixels, from kumobad 0.19. */
  width?: number;
  height?: number;
};

export type DesktopStartOptions = CallOptions & {
  /**
   * Screen width in pixels, 320 to 4096, given together with `height`. Without them the
   * desktop starts at 1024x768. A desktop already running at another size throws status 409
   * with reason `desktop_size`; stop and start the sandbox to change it. kumobad 0.18 and
   * earlier throw code `upgrade_required`.
   */
  width?: number;
  /** Screen height in pixels, 240 to 4096. */
  height?: number;
};

export type DesktopAction = (
  | { kind: "click"; x: number; y: number; button?: MouseButton; double?: boolean }
  | { kind: "button"; button: MouseButton; down: boolean }
  | { kind: "hover" | "move"; x: number; y: number }
  | { kind: "drag"; fromX: number; fromY: number; toX: number; toY: number; button?: MouseButton }
  | { kind: "scroll"; x: number; y: number; direction: "up" | "down"; amount?: number }
  | { kind: "type"; text: string }
  | { kind: "key"; key: string }
) & { user?: string };
export type DesktopInputOptions = CallOptions & { stateId?: string };

type Daemon = {
  observe: (settle: boolean, signal: Signal) => Promise<{ bytes: Buffer; stateId: string }>;
  tree: (
    options: { limit?: number; maxDepth?: number },
    signal: Signal
  ) => ReturnType<import("./api.js").Api["uiTree"]>;
  action: (action: DesktopAction, stateId: string | undefined, signal: Signal) => Promise<void>;
  actions: (
    actions: readonly DesktopAction[],
    stateId: string | undefined,
    signal: Signal
  ) => ReturnType<import("./api.js").Api["actions"]>;
  start: (
    signal: Signal,
    size: { width: number; height: number } | undefined
  ) => Promise<{
    processes?: unknown;
    painted?: boolean | undefined;
    warning?: string | undefined;
    width?: number | undefined;
    height?: number | undefined;
  }>;
  settledScreenshot: (signal: Signal) => Promise<Buffer>;
  key: (key: string, signal: Signal) => Promise<void>;
  liveView: (options: LiveViewOptions) => Promise<LiveView>;
};

export type LiveView = Exposed & {
  /** The viewer the link opens. */
  viewer: "stream" | "vnc";
};

export type LiveViewOptions = ExposeOptions & {
  /** `stream` is kumoba's own viewer and the default; `vnc` is the noVNC bridge. */
  viewer?: "stream" | "vnc";
  /**
   * A link that shows the desktop and ignores keyboard, mouse and clipboard, even from a
   * changed page. Only the `stream` viewer has one; kumobad starts the desktop for it.
   */
  watchOnly?: boolean;
};

type Sh = (
  command: string,
  options?: Pick<RunOptions, "timeoutMs" | "signal">
) => Promise<RunResult>;

type Signal = AbortSignal | undefined;

async function newerDaemon<T>(what: string, call: () => Promise<T>): Promise<T> {
  try {
    return await call();
  } catch (error) {
    if (
      error instanceof KumobaError &&
      error.status === 404 &&
      error.reason !== "sandbox_not_found"
    ) {
      throw new KumobaError(`${what} needs kumobad 0.17 or later`, {
        status: 404,
        code: "upgrade_required",
        cause: error,
      });
    }
    throw error;
  }
}

function unexpectedOutput(args: readonly (string | number)[], cause: unknown): KumobaError {
  return new KumobaError(`desktop ${String(args[0])} printed unexpected output`, {
    status: 502,
    code: "protocol",
    cause,
  });
}

/**
 * Drive the Xvfb/xfce desktop in images built from `images/default`.
 * Input and stateful observations go through kumobad. Legacy helper calls use
 * `/usr/local/bin/kumoba-desktop` inside the guest.
 */
export class Desktop {
  constructor(
    private readonly sh: Sh,
    private readonly files: Files,
    private readonly daemon: Daemon
  ) {}

  private async helper(
    args: readonly (string | number)[],
    signal: Signal,
    timeoutMs = 30_000
  ): Promise<string> {
    const command = [HELPER, ...args.map((arg) => shellQuote(String(arg)))].join(" ");
    const result = await this.sh(command, { timeoutMs, ...(signal ? { signal } : {}) });
    if (!result.ok) {
      throw new KumobaError(
        result.stderr.trim() ||
          result.stdout.trim() ||
          `desktop ${String(args[0])} failed with exit ${String(result.exitCode)}`,
        { status: 502, code: "command_failed" }
      );
    }
    return result.stdout;
  }

  private async json<T>(
    schema: z.ZodType<T>,
    args: readonly (string | number)[],
    signal: Signal,
    timeoutMs?: number
  ): Promise<T> {
    const output = await this.helper(args, signal, timeoutMs);
    const line = output.trim().split("\n").at(-1) ?? "";
    let value: unknown;
    try {
      value = JSON.parse(line);
    } catch (cause) {
      throw unexpectedOutput(args, cause);
    }
    const parsed = schema.safeParse(value);
    if (!parsed.success) throw unexpectedOutput(args, parsed.error);
    return parsed.data;
  }

  private async scratch<T>(path: string, signal: Signal, use: () => Promise<T>): Promise<T> {
    let result: T;
    try {
      result = await use();
    } catch (error) {
      await this.files.remove(path, { timeoutMs: CLEANUP_TIMEOUT_MS }).catch(() => undefined);
      throw error;
    }
    await this.files.remove(path, { signal });
    return result;
  }

  private async command(args: readonly (string | number)[], options: CallOptions): Promise<void> {
    await withDeadline(options, (signal) => this.helper(args, signal));
  }

  /** Start Xvfb, the window manager and the live views if they are not running. */
  async start(options: DesktopStartOptions = {}): Promise<DesktopStarted> {
    const { width, height } = options;
    if ((width === undefined) !== (height === undefined)) {
      throw new KumobaError("give the desktop's width and height together", {
        code: "invalid_request",
      });
    }
    const size = width === undefined || height === undefined ? undefined : { width, height };
    const started = await withDeadline(options, async (signal) => {
      try {
        return await this.daemon.start(signal, size);
      } catch (error) {
        if (
          size !== undefined &&
          error instanceof KumobaError &&
          error.status === 400 &&
          /unknown field `(width|height)`/.test(error.message)
        ) {
          throw new KumobaError("desktop.start({ width, height }) needs kumobad 0.19 or later", {
            status: 400,
            code: "upgrade_required",
            cause: error,
          });
        }
        throw error;
      }
    });
    const processes = processesSchema.safeParse(started.processes);
    if (!processes.success) throw unexpectedOutput(["start"], processes.error);
    return {
      ...processes.data,
      ...(started.painted === undefined ? {} : { painted: started.painted }),
      ...(started.warning === undefined ? {} : { warning: started.warning }),
      ...(started.width === undefined ? {} : { width: started.width }),
      ...(started.height === undefined ? {} : { height: started.height }),
    };
  }

  async status(process: DesktopProcess, options: CallOptions = {}): Promise<boolean> {
    return withDeadline(options, (signal) => this.running(process, signal));
  }

  private async running(process: DesktopProcess, signal: Signal): Promise<boolean> {
    return (await this.json(runningSchema, ["status", process], signal)).running;
  }

  async restart(process: DesktopProcess, options: CallOptions = {}): Promise<boolean> {
    const result = await withDeadline(options, (signal) =>
      this.json(runningSchema, ["restart", process], signal, 60_000)
    );
    return result.running;
  }

  async display(options: CallOptions = {}): Promise<DisplayInfo> {
    const info = await withDeadline(options, (signal) =>
      this.json(displaySchema, ["display"], signal)
    );
    const active = info.displays.find((display) => display.isActive) ?? info.displays[0];
    if (!active)
      throw new KumobaError("no display reported", { status: 502, code: "command_failed" });
    return { width: active.width, height: active.height };
  }

  /** Capture the screen. Returns encoded image bytes. */
  async screenshot(options: ScreenshotOptions = {}): Promise<Buffer> {
    const format = options.format ?? "png";
    const compressed = format === "jpeg" || (options.scale !== undefined && options.scale !== 1);
    const path = `${SCRATCH}/${randomUUID()}.${format === "jpeg" ? "jpg" : "png"}`;
    return withDeadline(options, async (signal) => {
      if (options.settle === true) {
        const settled = await newerDaemon("screenshot({ settle: true })", () =>
          this.daemon.settledScreenshot(signal)
        );
        if (format === "png" && !compressed && options.cursor !== true) return settled;
      }
      await this.helper(
        [
          "screenshot",
          path,
          compressed ? "compressed" : "full",
          format,
          options.quality ?? 75,
          options.scale ?? 1,
          options.cursor ? 1 : 0,
        ],
        signal
      );
      return this.scratch(path, signal, () => this.files.read(path, { signal }));
    });
  }

  /** Capture a PNG and the stateId for the next input. */
  async screenshotWithState(options: CallOptions & { settle?: boolean } = {}) {
    return withDeadline(options, (signal) => this.daemon.observe(options.settle ?? false, signal));
  }

  /** List visible named elements and the stateId for the next input. */
  async uiTree(options: CallOptions & { limit?: number; maxDepth?: number } = {}) {
    return withDeadline(options, (signal) => this.daemon.tree(options, signal));
  }

  async action(action: DesktopAction, options: DesktopInputOptions = {}): Promise<void> {
    await withDeadline(options, (signal) => this.daemon.action(action, options.stateId, signal));
  }

  /** Stops at the first error. Check executed before continuing. */
  async actions(actions: readonly DesktopAction[], options: DesktopInputOptions = {}) {
    return withDeadline(options, (signal) => this.daemon.actions(actions, options.stateId, signal));
  }

  // Only fall back when an old daemon has no action route. Never retry guarded input.
  private async sendInput(action: DesktopAction, options: DesktopInputOptions): Promise<boolean> {
    try {
      await this.action(action, options);
      return true;
    } catch (error) {
      if (
        options.stateId === undefined &&
        error instanceof KumobaError &&
        error.status === 404 &&
        error.reason !== "sandbox_not_found" &&
        error.message === "route not found"
      )
        return false;
      throw error;
    }
  }

  async click(
    x: number,
    y: number,
    options: DesktopInputOptions & { button?: MouseButton; double?: boolean } = {}
  ): Promise<void> {
    if (
      await this.sendInput(
        { kind: "click", x, y, button: options.button ?? "left", double: options.double ?? false },
        options
      )
    )
      return;
    await this.command(["click", x, y, options.button ?? "left", options.double ? 1 : 0], options);
  }

  async move(x: number, y: number, options: DesktopInputOptions = {}): Promise<void> {
    if (await this.sendInput({ kind: "hover", x, y }, options)) return;
    await this.command(["move", x, y], options);
  }

  async drag(
    from: { x: number; y: number },
    to: { x: number; y: number },
    button: MouseButton = "left",
    options: DesktopInputOptions = {}
  ): Promise<void> {
    if (
      await this.sendInput(
        { kind: "drag", fromX: from.x, fromY: from.y, toX: to.x, toY: to.y, button },
        options
      )
    )
      return;
    await this.command(["drag", from.x, from.y, to.x, to.y, button], options);
  }

  async scroll(
    x: number,
    y: number,
    direction: "up" | "down",
    amount = 1,
    options: DesktopInputOptions = {}
  ): Promise<void> {
    if (await this.sendInput({ kind: "scroll", x, y, direction, amount }, options)) return;
    await this.command(["scroll", x, y, direction, amount], options);
  }

  async position(options: CallOptions = {}): Promise<{ x: number; y: number }> {
    return withDeadline(options, (signal) => this.json(positionSchema, ["position"], signal));
  }

  /** Type text with xdotool. Multi-line and non-ASCII text is fine. */
  async type(text: string, options: DesktopInputOptions = {}): Promise<void> {
    if (await this.sendInput({ kind: "type", text }, options)) return;
    const path = `${SCRATCH}/${randomUUID()}.txt`;
    await withDeadline(options, async (signal) => {
      await this.files.write(path, text, { signal });
      const result = await this.sh(
        `${HELPER} type < ${shellQuote(path)}; status=$?; rm -f ${shellQuote(path)}; exit $status`,
        { timeoutMs: 120_000, ...(signal ? { signal } : {}) }
      );
      if (!result.ok) {
        throw new KumobaError(result.stderr.trim() || "typing failed", {
          status: 502,
          code: "command_failed",
        });
      }
    });
  }

  /** Press one key with optional modifiers, for example `press("a", ["ctrl"])`. */
  async press(
    key: string,
    modifiers: string[] = [],
    options: DesktopInputOptions = {}
  ): Promise<void> {
    await this.hotkey([...modifiers, key].join("+"), options);
  }

  /** Press a combination written as `"ctrl+shift+t"`. */
  async hotkey(keys: string, options: DesktopInputOptions = {}): Promise<void> {
    if (options.stateId !== undefined) return this.action({ kind: "key", key: keys }, options);
    await withDeadline(options, (signal) =>
      newerDaemon("hotkey()", () => this.daemon.key(keys, signal))
    );
  }

  /** Dump the AT-SPI accessibility tree. */
  async accessibilityTree(
    options: CallOptions & { maxDepth?: number } = {}
  ): Promise<{ root: AccessibilityNode | null; truncated: boolean }> {
    const path = `${SCRATCH}/${randomUUID()}.json`;
    return withDeadline(options, async (signal) => {
      await this.helper(["a11y-file", options.maxDepth ?? 8, path], signal, 60_000);
      return this.scratch(path, signal, async () =>
        treeSchema.parse(JSON.parse(await this.files.readText(path, { signal })))
      );
    });
  }

  /**
   * A time-limited link to the live view, ready to open, and which viewer it opens. `stream`
   * is kumoba's own viewer. `vnc` is the noVNC bridge, and the link is its `vnc.html` page,
   * connected and sized to the desktop; an image without the stream viewer gets it, and so
   * does `viewer: "vnc"`. kumobad starts the desktop of a Linux sandbox when it isn't
   * running. A macOS sandbox has no desktop helper inside it: kumobad reads its screen on the
   * host, and the link is always the `stream` viewer. `watchOnly: true` asks kumobad for a link that can only watch,
   * and throws `upgrade_required` when the sandbox's image or kumobad has none, rather than
   * returning a link that controls the desktop.
   */
  async liveView(options: LiveViewOptions = {}): Promise<LiveView> {
    if (options.watchOnly === true && options.viewer === "vnc") {
      throw new KumobaError("a watch-only live view needs the stream viewer, not vnc", {
        code: "invalid_request",
      });
    }
    return withDeadline(options, async (signal) =>
      this.daemon.liveView({
        ...(options.ttlSeconds === undefined ? {} : { ttlSeconds: options.ttlSeconds }),
        ...(options.viewer === undefined ? {} : { viewer: options.viewer }),
        ...(options.watchOnly === true ? { watchOnly: true } : {}),
        signal,
      })
    );
  }
}
