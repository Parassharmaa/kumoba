import type { AccessLogPage, PruneFailedHost } from "./types.js";

export type KumobaErrorCode =
  | "config_invalid"
  | "unauthorized"
  | "not_found"
  | "invalid_request"
  | "forbidden"
  | "request_timeout"
  | "request_too_large"
  | "conflict"
  | "stale_state"
  | "upgrade_required"
  | "capacity"
  | "exceeds_host_memory"
  | "proxy_not_allowed"
  | "disk_full"
  | "host_unavailable"
  | "draining"
  | "not_idle"
  | "guest_error"
  | "internal"
  | "browser_unavailable"
  | "bad_gateway"
  | "gateway_timeout"
  | "protocol"
  | "response_too_large"
  | "list_truncated"
  | "access_log_incomplete"
  | "command_failed"
  | "daemon_error"
  | "unreachable"
  | "aborted"
  | "timeout"
  | string;

/**
 * Every failure the SDK raises. `status` mirrors the daemon's HTTP status when
 * the error came from kumobad, and `code` is a stable machine-readable tag.
 * An error kumobad reports inside a `run()` stream, after it answered the
 * request with 200, has `status` 502 and the stream event's `code` and `reason`.
 */
export class KumobaError extends Error {
  readonly status: number;
  readonly code: KumobaErrorCode;
  readonly retryable: boolean;
  /**
   * A finer, stable tag for the case behind `code` when one code covers
   * several, such as `not_started` or `busy` for `conflict`, `unknown_image`
   * or `invalid_cursor` for `invalid_request`, `sandbox_not_found` for
   * `not_found`, and `may_exist` for a fleet's `host_unavailable` when the
   * sandbox may exist on the host. Undefined when the daemon sent none, as
   * older daemons do.
   */
  readonly reason?: string;
  /** Seconds the daemon asked to wait before retrying, from its `Retry-After` header. */
  readonly retryAfterSeconds?: number;
  readonly unavailableHosts?: string[];
  readonly diskFullHosts?: string[];
  readonly mayHavePruned?: boolean;
  readonly failedHosts?: PruneFailedHost[];

  constructor(
    message: string,
    options: {
      status?: number;
      code?: KumobaErrorCode;
      retryable?: boolean;
      reason?: string;
      retryAfterSeconds?: number;
      cause?: unknown;
      unavailableHosts?: string[];
      diskFullHosts?: string[];
      mayHavePruned?: boolean;
      failedHosts?: PruneFailedHost[];
    } = {}
  ) {
    super(message, options.cause === undefined ? undefined : { cause: options.cause });
    this.name = "KumobaError";
    this.status = options.status ?? 0;
    this.code = options.code ?? "daemon_error";
    this.retryable = options.retryable ?? false;
    if (options.reason !== undefined) {
      this.reason = options.reason;
    }
    if (options.retryAfterSeconds !== undefined) {
      this.retryAfterSeconds = options.retryAfterSeconds;
    }
    if (options.unavailableHosts !== undefined) {
      this.unavailableHosts = options.unavailableHosts;
    }
    if (options.diskFullHosts !== undefined) {
      this.diskFullHosts = options.diskFullHosts;
    }
    if (options.mayHavePruned !== undefined) {
      this.mayHavePruned = options.mayHavePruned;
    }
    if (options.failedHosts !== undefined) {
      this.failedHosts = options.failedHosts;
    }
  }

  /** True when the daemon reported that the sandbox does not exist. */
  get notFound(): boolean {
    return this.status === 404;
  }
}

/** accessLog() yielded this page's entries but could not finish the fleet read. */
export class AccessLogIncompleteError extends KumobaError {
  declare readonly unavailableHosts: string[];
  readonly removedHosts: string[];
  readonly nextCursor: string | null;
  readonly since: Date;
  readonly until: Date;

  constructor(page: AccessLogPage) {
    super("Incomplete fleet access log. Check unavailableHosts and removedHosts before resuming.", {
      code: "access_log_incomplete",
      unavailableHosts: page.unavailableHosts ?? [],
    });
    this.name = "AccessLogIncompleteError";
    this.removedHosts = page.removedHosts ?? [];
    this.nextCursor = page.nextCursor;
    this.since = page.since;
    this.until = page.until;
  }
}
