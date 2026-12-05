import { SandboxProviderError } from "@openai/agents/sandbox";
import { KumobaError } from "kumoba";

export function isNotFound(error: unknown): boolean {
  return error instanceof KumobaError && error.notFound;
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
