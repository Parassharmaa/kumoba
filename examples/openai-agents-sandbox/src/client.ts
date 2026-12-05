import { UserError } from "@openai/agents";
import {
  type Manifest,
  normalizeSandboxClientCreateArgs,
  type SandboxClient,
  type SandboxClientCreateArgs,
  type SandboxClientResumeOptions,
  SandboxProviderError,
} from "@openai/agents/sandbox";
import {
  deserializeManifest,
  isRecord,
  isStringRecord,
  readOptionalNumber,
  readOptionalString,
  readString,
  rehydratePersistedEnvironmentForRuntime,
  serializeManifestRecord,
  serializeRuntimeEnvironmentForPersistence,
} from "@openai/agents-core/sandbox/internal";
import { type CreateOptions, type GetOptions, Kumoba, type NetworkOption } from "kumoba";
import { deleteSandbox, isNotFound, provider, providerError } from "./errors.ts";
import { assertManifestSupported, unsupported } from "./manifest.ts";
import {
  type KumobaSandboxHandle,
  KumobaSandboxSession,
  type KumobaSandboxSessionState,
  type KumobaSandboxSettings,
} from "./session.ts";

const MAX_COMMAND_TIMEOUT_MS = 60 * 60 * 1000;

export type KumobaSandboxClientOptions = KumobaSandboxSettings & {
  user?: string;
  env?: Record<string, string>;
  commandTimeoutMs?: number;
  previewTtlSeconds?: number;
};

export type KumobaLike = {
  create(options: CreateOptions): Promise<KumobaSandboxHandle>;
  get(id: string, options?: GetOptions): Promise<KumobaSandboxHandle & { readonly state: string }>;
};

export type KumobaSandboxClientInit = KumobaSandboxClientOptions & {
  kumoba?: KumobaLike;
};

function defined<T extends Record<string, unknown>>(record: T): Partial<T> {
  return Object.fromEntries(
    Object.entries(record).filter(([, value]) => value !== undefined)
  ) as Partial<T>;
}

function readNetwork(value: unknown): NetworkOption | undefined {
  if (value === "open" || value === "blocked") return value;
  if (isRecord(value) && Array.isArray(value.allow)) {
    return { allow: value.allow.filter((host): host is string => typeof host === "string") };
  }
  return undefined;
}

function readSettings(value: unknown): KumobaSandboxSettings {
  if (!isRecord(value)) return {};
  const network = readNetwork(value.network);
  return defined({
    image: readOptionalString(value, "image"),
    cpu: readOptionalNumber(value, "cpu"),
    memoryMib: readOptionalNumber(value, "memoryMib"),
    autoStopMinutes: readOptionalNumber(value, "autoStopMinutes"),
    labels: isStringRecord(value.labels) ? value.labels : undefined,
    network,
  });
}

type StartArgs = {
  settings: KumobaSandboxSettings;
  environment: Record<string, string>;
  user: string | undefined;
  commandTimeoutMs: number | undefined;
  previewTtlSeconds: number | undefined;
  localDirFiles: number | undefined;
  archiveLimits: SandboxClientResumeOptions["archiveLimits"];
};

export class KumobaSandboxClient
  implements SandboxClient<KumobaSandboxClientOptions, KumobaSandboxSessionState>
{
  readonly backendId = "kumoba";
  readonly #options: KumobaSandboxClientOptions;
  #kumoba: KumobaLike | undefined;

  constructor(init: KumobaSandboxClientInit = {}) {
    const { kumoba, ...options } = init;
    this.#kumoba = kumoba;
    this.#options = options;
  }

  async create(
    args?: SandboxClientCreateArgs<KumobaSandboxClientOptions> | Manifest,
    manifestOptions?: KumobaSandboxClientOptions
  ): Promise<KumobaSandboxSession> {
    const createArgs = normalizeSandboxClientCreateArgs(args, manifestOptions);
    if (createArgs.snapshot !== undefined && createArgs.snapshot.type !== "noop") {
      throw unsupported(
        "snapshot",
        "does not support SDK snapshots. Keep the sandbox, or use persistWorkspace() and hydrateWorkspace()."
      );
    }
    const manifest = createArgs.manifest;
    assertManifestSupported(manifest);
    const runOptions = createArgs.options ?? {};
    const options = { ...this.#options, ...runOptions };
    if (
      options.commandTimeoutMs !== undefined &&
      options.commandTimeoutMs > MAX_COMMAND_TIMEOUT_MS
    ) {
      throw new UserError(
        `commandTimeoutMs is ${options.commandTimeoutMs}; kumobad runs a command for at most ${MAX_COMMAND_TIMEOUT_MS} ms (1 hour).`
      );
    }
    const labels =
      this.#options.labels === undefined && runOptions.labels === undefined
        ? undefined
        : { ...this.#options.labels, ...runOptions.labels };
    const settings: KumobaSandboxSettings = defined({
      image: options.image,
      cpu: options.cpu,
      memoryMib: options.memoryMib,
      network: options.network,
      labels,
      autoStopMinutes: options.autoStopMinutes,
    });
    return this.#start(manifest, {
      settings,
      environment: { ...options.env, ...(await manifest.resolveEnvironment()) },
      user: options.user,
      commandTimeoutMs: options.commandTimeoutMs,
      previewTtlSeconds: options.previewTtlSeconds,
      localDirFiles: createArgs.concurrencyLimits?.localDirFiles,
      archiveLimits: createArgs.archiveLimits,
    });
  }

  async delete(state: KumobaSandboxSessionState): Promise<void> {
    await deleteSandbox(state.sandboxId, async () => {
      await (await this.#client().get(state.sandboxId)).delete();
    });
  }

  async serializeSessionState(state: KumobaSandboxSessionState): Promise<Record<string, unknown>> {
    return {
      ...defined({
        sandboxId: state.sandboxId,
        settings: state.settings,
        user: state.user,
        commandTimeoutMs: state.commandTimeoutMs,
        previewTtlSeconds: state.previewTtlSeconds,
        localDirFiles: state.localDirFiles,
      }),
      manifest: serializeManifestRecord(state.manifest),
      environment: serializeRuntimeEnvironmentForPersistence(state.manifest, state.environment),
    };
  }

  async deserializeSessionState(
    state: Record<string, unknown>
  ): Promise<KumobaSandboxSessionState> {
    const manifest = deserializeManifest(isRecord(state.manifest) ? state.manifest : undefined);
    const environment = await rehydratePersistedEnvironmentForRuntime(
      manifest,
      isStringRecord(state.environment) ? state.environment : undefined,
      this.#options.env
    );
    return {
      ...state,
      manifest,
      environment,
      sandboxId: readString(state, "sandboxId"),
      settings: readSettings(state.settings),
      ...defined({
        user: readOptionalString(state, "user"),
        commandTimeoutMs: readOptionalNumber(state, "commandTimeoutMs"),
        previewTtlSeconds: readOptionalNumber(state, "previewTtlSeconds"),
        localDirFiles: readOptionalNumber(state, "localDirFiles"),
      }),
    };
  }

  resolveTrustedEnvironmentForResume(
    environment: Readonly<Record<string, string>>,
    options?: KumobaSandboxClientOptions
  ): Record<string, string> {
    return { ...this.#options.env, ...options?.env, ...environment };
  }

  async resume(
    state: KumobaSandboxSessionState,
    options: SandboxClientResumeOptions<KumobaSandboxClientOptions> = {}
  ): Promise<KumobaSandboxSession> {
    let sandbox: (KumobaSandboxHandle & { readonly state: string }) | undefined;
    try {
      sandbox = await this.#client().get(
        state.sandboxId,
        state.user === undefined ? {} : { user: state.user }
      );
    } catch (error) {
      if (!isNotFound(error)) {
        throw providerError("reconnect to a sandbox", state.sandboxId, error);
      }
    }
    if (sandbox === undefined) {
      const session = await this.#start(state.manifest, {
        settings: state.settings,
        environment: state.environment,
        user: state.user,
        commandTimeoutMs: state.commandTimeoutMs,
        previewTtlSeconds: state.previewTtlSeconds,
        localDirFiles: state.localDirFiles,
        archiveLimits: options.archiveLimits,
      });
      session.state.manifest = state.manifest;
      return session;
    }
    const attached = sandbox;
    if (attached.state !== "started") {
      await provider("start a sandbox", state.sandboxId, () => attached.start());
    }
    return new KumobaSandboxSession({
      state,
      sandbox: attached,
      ...(options.archiveLimits === undefined ? {} : { archiveLimits: options.archiveLimits }),
    });
  }

  async #start(manifest: Manifest, args: StartArgs): Promise<KumobaSandboxSession> {
    const { archiveLimits, ...state } = args;
    const sandbox = await provider("create a sandbox", "", () =>
      this.#client().create(defined({ ...state.settings, user: state.user }))
    );
    const session = new KumobaSandboxSession({
      sandbox,
      state: {
        ...defined(state),
        settings: state.settings,
        environment: state.environment,
        manifest,
        sandboxId: sandbox.id,
      },
      ...(archiveLimits === undefined ? {} : { archiveLimits }),
    });
    try {
      await session.applyManifest(manifest);
    } catch (error) {
      try {
        await session.delete();
      } catch (cleanupError) {
        throw new SandboxProviderError(
          `kumoba could not apply the manifest and then could not delete sandbox ${sandbox.id}: ${String(error)}; ${String(cleanupError)}`,
          { provider: "kumoba", sandboxId: sandbox.id }
        );
      }
      throw error;
    }
    return session;
  }

  #client(): KumobaLike {
    this.#kumoba ??= Kumoba.fromEnv();
    return this.#kumoba;
  }
}
