import {
  type Manifest,
  normalizeSandboxClientCreateArgs,
  type SandboxClient,
  type SandboxClientCreateArgs,
  SandboxProviderError,
} from "@openai/agents/sandbox";
import {
  deserializeManifest,
  isStringRecord,
  readOptionalNumber,
  readOptionalString,
  readString,
  rehydratePersistedEnvironmentForRuntime,
  serializeManifestRecord,
  serializeRuntimeEnvironmentForPersistence,
} from "@openai/agents-core/sandbox/internal";
import { type CreateOptions, type GetOptions, Kumoba, type NetworkOption } from "kumoba";
import { isNotFound, provider, providerError } from "./errors.ts";
import { assertManifestSupported, unsupported } from "./manifest.ts";
import {
  type KumobaSandboxHandle,
  KumobaSandboxSession,
  type KumobaSandboxSessionState,
} from "./session.ts";

export type KumobaSandboxClientOptions = {
  image?: string;
  cpu?: number;
  memoryMib?: number;
  network?: NetworkOption;
  labels?: Record<string, string>;
  autoStopMinutes?: number;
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
    const options = { ...this.#options, ...createArgs.options };
    const environment = { ...options.env, ...(await manifest.resolveEnvironment()) };
    const sandbox = await provider("create a sandbox", "", () =>
      this.#client().create({
        ...(options.image === undefined ? {} : { image: options.image }),
        ...(options.cpu === undefined ? {} : { cpu: options.cpu }),
        ...(options.memoryMib === undefined ? {} : { memoryMib: options.memoryMib }),
        ...(options.network === undefined ? {} : { network: options.network }),
        ...(options.labels === undefined ? {} : { labels: options.labels }),
        ...(options.autoStopMinutes === undefined
          ? {}
          : { autoStopMinutes: options.autoStopMinutes }),
        ...(options.user === undefined ? {} : { user: options.user }),
      })
    );
    const session = new KumobaSandboxSession({
      sandbox,
      state: {
        manifest,
        sandboxId: sandbox.id,
        environment,
        ...(options.user === undefined ? {} : { user: options.user }),
        ...(options.commandTimeoutMs === undefined
          ? {}
          : { commandTimeoutMs: options.commandTimeoutMs }),
        ...(options.previewTtlSeconds === undefined
          ? {}
          : { previewTtlSeconds: options.previewTtlSeconds }),
      },
      ...(createArgs.concurrencyLimits?.localDirFiles === undefined
        ? {}
        : { localDirFiles: createArgs.concurrencyLimits.localDirFiles }),
      ...(createArgs.archiveLimits === undefined
        ? {}
        : { archiveLimits: createArgs.archiveLimits }),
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

  async delete(state: KumobaSandboxSessionState): Promise<void> {
    await provider("delete a sandbox", state.sandboxId, async () => {
      try {
        await (await this.#client().get(state.sandboxId)).delete();
      } catch (error) {
        if (!isNotFound(error)) throw error;
      }
    });
  }

  async serializeSessionState(state: KumobaSandboxSessionState): Promise<Record<string, unknown>> {
    return {
      sandboxId: state.sandboxId,
      ...(state.user === undefined ? {} : { user: state.user }),
      ...(state.commandTimeoutMs === undefined ? {} : { commandTimeoutMs: state.commandTimeoutMs }),
      ...(state.previewTtlSeconds === undefined
        ? {}
        : { previewTtlSeconds: state.previewTtlSeconds }),
      manifest: serializeManifestRecord(state.manifest),
      environment: serializeRuntimeEnvironmentForPersistence(state.manifest, state.environment),
    };
  }

  async deserializeSessionState(
    state: Record<string, unknown>
  ): Promise<KumobaSandboxSessionState> {
    const manifest = deserializeManifest(
      typeof state.manifest === "object" && state.manifest !== null
        ? (state.manifest as Record<string, unknown>)
        : undefined
    );
    const environment = await rehydratePersistedEnvironmentForRuntime(
      manifest,
      isStringRecord(state.environment) ? state.environment : undefined,
      this.#options.env
    );
    const user = readOptionalString(state, "user");
    const commandTimeoutMs = readOptionalNumber(state, "commandTimeoutMs");
    const previewTtlSeconds = readOptionalNumber(state, "previewTtlSeconds");
    return {
      ...state,
      manifest,
      environment,
      sandboxId: readString(state, "sandboxId"),
      ...(user === undefined ? {} : { user }),
      ...(commandTimeoutMs === undefined ? {} : { commandTimeoutMs }),
      ...(previewTtlSeconds === undefined ? {} : { previewTtlSeconds }),
    };
  }

  resolveTrustedEnvironmentForResume(
    environment: Readonly<Record<string, string>>,
    options?: KumobaSandboxClientOptions
  ): Record<string, string> {
    return { ...this.#options.env, ...options?.env, ...environment };
  }

  async resume(state: KumobaSandboxSessionState): Promise<KumobaSandboxSession> {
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
      const session = await this.create(state.manifest, {
        ...(state.user === undefined ? {} : { user: state.user }),
        ...(state.commandTimeoutMs === undefined
          ? {}
          : { commandTimeoutMs: state.commandTimeoutMs }),
        ...(state.previewTtlSeconds === undefined
          ? {}
          : { previewTtlSeconds: state.previewTtlSeconds }),
        env: state.environment,
      });
      session.state.manifest = state.manifest;
      return session;
    }
    const attached = sandbox;
    if (attached.state !== "started") {
      await provider("start a sandbox", state.sandboxId, () => attached.start());
    }
    return new KumobaSandboxSession({ state, sandbox: attached });
  }

  #client(): KumobaLike {
    this.#kumoba ??= Kumoba.fromEnv();
    return this.#kumoba;
  }
}
