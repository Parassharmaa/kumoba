import { setTimeout as sleep } from "node:timers/promises";
import { SandboxProviderError } from "@openai/agents/sandbox";
import { KumobaError } from "kumoba";

const RETRIES = 3;
const MAX_RETRY_DELAY_MS = 5000;

export function isNotFound(error: unknown): boolean {
  return error instanceof KumobaError && error.reason === "sandbox_not_found";
}

export function providerError(operation: string, sandboxId: string, error: unknown): unknown {
  if (!(error instanceof KumobaError)) return error;
  return Object.assign(
    new SandboxProviderError(`kumoba failed to ${operation}: ${error.message}`, {
      provider: "kumoba",
      operation,
      sandboxId,
      status: error.status,
      kumobaCode: error.code,
      retryable: error.retryable,
      ...(error.reason === undefined ? {} : { reason: error.reason }),
      ...(error.retryAfterSeconds === undefined
        ? {}
        : { retryAfterSeconds: error.retryAfterSeconds }),
    }),
    { cause: error }
  );
}

export async function provider<T>(
  operation: string,
  sandboxId: string,
  call: () => Promise<T>
): Promise<T> {
  try {
    return await call();
  } catch (error) {
    throw providerError(operation, sandboxId, error);
  }
}

export async function retrying<T>(call: () => Promise<T>): Promise<T> {
  for (let attempt = 1; ; attempt++) {
    try {
      return await call();
    } catch (error) {
      if (!(error instanceof KumobaError && error.retryable) || attempt >= RETRIES) throw error;
      const delay = Math.min((error.retryAfterSeconds ?? 0.5) * 1000, MAX_RETRY_DELAY_MS);
      await sleep(delay);
    }
  }
}

export async function deleteSandbox(sandboxId: string, remove: () => Promise<void>): Promise<void> {
  await provider("delete the sandbox", sandboxId, () =>
    retrying(async () => {
      try {
        await remove();
      } catch (error) {
        if (!isNotFound(error)) throw error;
      }
    })
  );
}
