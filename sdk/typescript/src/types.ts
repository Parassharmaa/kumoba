export type NetworkMode = "open" | "allowlist" | "blocked";

/** The network policy as the daemon stores it. */
export type Network = { mode: NetworkMode; hosts: string[] };

export type EgressRouteAction = "direct" | "proxy";

export type RouteAuthScheme = "basic" | (string & {});

/** Write-only proxy authentication input on sandbox create or update. */
export type RouteAuthInput = {
  type: RouteAuthScheme;
  username: string;
  password?: string | undefined;
};

/** Read-back proxy authentication metadata (never contains passwords). */
export type RouteAuthInfo = {
  type: RouteAuthScheme;
  username: string;
  passwordRequired?: boolean | undefined;
};

/** Input specification for one per-sandbox egress proxy route (first match wins). */
export type EgressRouteInput = {
  name?: string | undefined;
  hosts: string[];
  action: EgressRouteAction;
  proxy?: string | undefined;
  auth?: RouteAuthInput | undefined;
};

/** Read-back metadata for one per-sandbox egress proxy route (never contains passwords). */
export type EgressRouteInfo = {
  name?: string | undefined;
  hosts: string[];
  action: EgressRouteAction;
  proxy?: string | undefined;
  auth?: RouteAuthInfo | undefined;
};

export type RouteCredentialsStatus = "loaded" | "missing";

export type AllowedProxyInfo = {
  url: string;
  allowByName?: string[] | undefined;
  allowWildcard: boolean;
  connectTimeoutMs: number;
};

export type HostEgressInfo = {
  routes: boolean;
  maxRoutes: number;
  maxPatterns: number;
  authSchemes: string[];
  allowedProxies?: AllowedProxyInfo[] | undefined;
};

/**
 * How a new sandbox may reach the network.
 * - `"open"` lets it reach any public host (private and link-local ranges are always blocked).
 * - `"blocked"` gives it no network at all.
 * - `{ allow: [...] }` permits only the listed hosts: names, `*.example.com` subdomains,
 *   IP addresses and CIDR ranges, on ports 80 and 443 or the one given as `:port`
 *   (`git.example.com:7999`, `10.20.0.0/16`, `[2001:db8::/32]:443`).
 */
export type NetworkOption = "open" | "blocked" | { allow: string[] };

export type SandboxState = "started" | "stopped" | "destroyed";

export type SandboxInfo = {
  id: string;
  image: string;
  labels: Record<string, string>;
  cpu: number;
  memoryMib: number;
  autoStopMinutes: number;
  /** Idle minutes before hibernation. A positive value takes precedence over auto-stop. */
  autoHibernateMinutes?: number;
  autoDeleteMinutes: number | null;
  /** Hard wall-clock lifetime in seconds from creation/claim, if set. */
  maxLifetimeSeconds?: number;
  /** Renewable lease duration in seconds, if set. */
  leaseSeconds?: number;
  /** True when TTL or lease expiry also deletes the sandbox immediately. */
  deleteOnExpiry?: boolean;
  /** Wall-clock deadline when the sandbox will be unconditionally reaped, if set. */
  expiresAt?: Date;
  /** Current renewable lease deadline, if set. */
  leaseExpiresAt?: Date;
  network: Network;
  /** Ordered per-sandbox egress proxy routes, if configured (passwords are never returned). */
  egressRoutes?: EgressRouteInfo[];
  /** Runtime readiness of in-memory route credentials (`"loaded"` or `"missing"` after restart/move). */
  egressRouteCredentials?: RouteCredentialsStatus;
  state: SandboxState;
  createdAt: Date;
  /** When it last finished booting. Absent until its first start. */
  startedAt?: Date;
  /** When it last stopped, only while it is stopped. kumobad keeps it across restarts. */
  stoppedAt?: Date;
  /**
   * When its network policy last changed, the `at` of that change's `network_changed` event.
   * Absent until the first change, and from kumobad 0.12 and earlier.
   */
  networkChangedAt?: Date;
  lastActivityAt: Date;
  /**
   * Operations open in the sandbox now: commands, shells, file transfers and preview or
   * live view connections. An open operation prevents auto-stop and auto-hibernation. Absent from
   * kumobad 0.9 and earlier.
   */
  activeOperations?: number;
  /** How many of `activeOperations` are preview or live view connections. */
  openPreviews?: number;
  /** True while a started sandbox is paused: its vCPUs are frozen and its memory stays in RAM. */
  paused?: boolean;
  /** True while a stopped sandbox is hibernated: its memory is saved and `resume()` brings it back. */
  hibernated?: boolean;
  /** The sandbox this one was forked from. */
  forkedFrom?: string;
};

/**
 * Cancellation and a time limit for one SDK call. Neither is set by default, so a call
 * waits as long as the daemon takes, which for `create()` includes a full boot.
 */
export type CallOptions = {
  /** Abort the call; it throws a `KumobaError` with code `aborted` and `cause` set to `signal.reason`. */
  signal?: AbortSignal | undefined;
  /**
   * Give up after this many milliseconds with a `KumobaError` with code `timeout` and
   * `retryable: true`. It bounds the whole call, every request it makes included, until
   * its promise settles.
   */
  timeoutMs?: number | undefined;
};

export type CreateOptions = CallOptions & {
  /** Image name as registered with kumobad (`KUMOBAD_IMAGES`). Defaults to `"default"`. */
  image?: string;
  /** Virtual CPUs. Defaults to 2. */
  cpu?: number;
  /** Guest memory in MiB. Defaults to 4096. */
  memoryMib?: number;
  /** Free-form labels; `list({ labels })` filters on them. */
  labels?: Record<string, string>;
  /** Minutes of inactivity before kumobad stops the VM. 0 disables auto-stop. Defaults to 15. */
  autoStopMinutes?: number;
  /** Hibernate after this many idle minutes on x86_64 Linux. Overrides auto-stop until set to 0. */
  autoHibernateMinutes?: number;
  /** Minutes a stopped sandbox is kept before kumobad deletes it. `null` keeps it forever. */
  autoDeleteMinutes?: number | null;
  /** Hard wall-clock lifetime in seconds; unconditionally reaps even with active operations or previews. */
  maxLifetimeSeconds?: number;
  /** Renewable lease duration in seconds; renew via `renewLeases()` or the sandbox is reaped on expiry. */
  leaseSeconds?: number;
  /** Delete the sandbox immediately when `maxLifetimeSeconds` or `leaseSeconds` expires. */
  deleteOnExpiry?: boolean;
  network?: NetworkOption;
  /** Ordered per-sandbox upstream proxy routes (first match wins). */
  egressRoutes?: EgressRouteInput[];
  /** Guest user that `run` and `files` act as unless a call overrides it. Defaults to root. */
  user?: string;
  /** Boot the VM right away. Defaults to true. */
  start?: boolean;
  waitMs?: number;
};

export type MaxRunningSource =
  | { mode: "fixed" }
  | {
      mode: "auto";
      hostMemoryMib: number;
      memoryFrom: "host" | "cgroup";
      reservedMib: number;
      sandboxMib: number;
      hostCpus?: number | undefined;
      cpusFrom?: "host" | "cgroup" | undefined;
      sandboxCpus?: number | undefined;
    };

export type DiskUsage = {
  freeBytes: number;
  totalBytes: number;
  stoppedSandboxBytes: number;
  minFreeBytes: number;
};

export type Capacity = {
  running: number;
  maxRunning: number;
  maxRunningSource?: MaxRunningSource | undefined;
  macosRunning?: number | undefined;
  macosMaxRunning?: number | undefined;
  memoryMibInUse?: number | undefined;
  memoryMibBudget?: number | undefined;
  disk?: DiskUsage | undefined;
  draining?: boolean | undefined;
  drainStrict?: boolean | undefined;
};

export type DrainOptions = CallOptions & { strict?: boolean };

export type ImportOptions = CallOptions & { host?: string | undefined; user?: string | undefined };

export type SandboxShape = { cpu: number; memoryMib: number };

export type HostInfo = {
  hostId: string;
  hostname: string;
  version: string;
  guestProtocolVersion: number;
  diskMode?: "reflink" | "layer" | "copy" | undefined;
  /** `digest` is `sha256:<hex>` of the image's content, or `null` while it is being hashed. */
  images: {
    name: string;
    kind?: "linux" | "macos" | undefined;
    digest: string | null;
    baseReady?: boolean | undefined;
  }[];
  platform: {
    os: string;
    arch: string;
    hypervisor: string;
    hypervisorAvailable: boolean;
    cpus: number;
    memoryMib: number;
  };
  limits: {
    maxRunning: number;
    macosMaxRunning?: number | undefined;
    defaults: SandboxShape;
    max: SandboxShape;
  };
  labels: Record<string, string>;
  draining?: boolean | undefined;
  drainStrict?: boolean | undefined;
  egress?: HostEgressInfo | undefined;
  disk?: DiskUsage | undefined;
};

export type PruneOptions = CallOptions & { olderThanMs: number; dryRun?: boolean; host?: string };

export type PrunedSandbox = {
  id: string;
  createdAt: Date;
  stoppedAt?: Date;
  bytes: number;
};

export type PrunedHost = { hostId: string; freedBytes: number };

export type PruneFailedHost = {
  hostId: string;
  message: string;
  status?: number;
  mayHavePruned?: boolean;
};

export type PruneResult = {
  dryRun: boolean;
  sandboxes: PrunedSandbox[];
  freedBytes: number;
  hosts?: PrunedHost[];
  failedHosts?: PruneFailedHost[];
};

export type ForkOptions = CallOptions & {
  /** Fleet host ID, or "auto" to choose another compatible host. Defaults to the parent host. */
  host?: string;
  /** How many sandboxes to make, 1 to 16. Defaults to 1. */
  count?: number;
  /** Labels to add to the new sandboxes, on top of the ones they copy. */
  labels?: Record<string, string>;
};

export type HibernateOptions = CallOptions & {
  /** Require no open operations and at least this many idle milliseconds, or throw `not_idle`. */
  ifIdleForMs?: number;
};

export type StopOptions = CallOptions & {
  /**
   * Stop only if the sandbox has no open operation and no activity for this many
   * milliseconds when kumobad takes it, the test `list({ idle: true })` uses. Otherwise
   * the call throws a `KumobaError` with code `not_idle`, which is not retryable, and the
   * sandbox keeps running. kumobad 0.10 and earlier refuse it with `invalid_request`.
   */
  ifIdleForMs?: number;
};

export type ListOptions = CallOptions & {
  labels?: Record<string, string>;
  limit?: number;
  /**
   * Only started sandboxes with no open operation, the test auto-stop uses. kumobad 0.9 and
   * earlier refuse it with `invalid_request`.
   */
  idle?: boolean;
  /** With `idle`, only those with no activity for at least this many milliseconds. */
  idleForMs?: number;
};

export type UpdateOptions = CallOptions & {
  labels?: Record<string, string>;
  autoStopMinutes?: number;
  /** Hibernate after this many idle minutes on x86_64 Linux. Overrides auto-stop until set to 0. */
  autoHibernateMinutes?: number;
  /** Minutes to retain the stopped sandbox, including saved memory. Pass null to clear the timer. */
  autoDeleteMinutes?: number | null;
  /** Set or clear hard wall-clock lifetime in seconds from now. Pass null to clear or omit to keep it. */
  maxLifetimeSeconds?: number | null;
  /** Set or clear renewable lease duration in seconds from now. Pass null to clear or omit to keep it. */
  leaseSeconds?: number | null;
  /** Set whether TTL or lease expiry also deletes the sandbox immediately. */
  deleteOnExpiry?: boolean;
  /**
   * New network policy. On a started sandbox it applies at once, whatever mode it started with:
   * new connections follow it and open connections it no longer allows are closed.
   */
  network?: NetworkOption;
  /**
   * With `network`, remove in the same call every secret the new policy no longer reaches,
   * so a client can narrow the network without first removing those secrets. The result lists
   * them in `droppedSecrets`. Without it such a change throws `invalid_request` and nothing
   * changes. kumobad 0.12 and earlier refuse it with `invalid_request`.
   */
  dropUnreachableSecrets?: boolean;
  /**
   * Replace per-sandbox egress proxy routes. Omit to keep existing routes unchanged;
   * pass `[]` or `null` to clear them.
   */
  egressRoutes?: EgressRouteInput[] | null;
};

export type UpdateResult = SandboxInfo & {
  /** Only with `dropUnreachableSecrets`: the names of the secrets the update removed. */
  droppedSecrets?: string[];
};

export type RunOptions = {
  /** Working directory inside the guest. */
  cwd?: string;
  env?: Record<string, string>;
  /** Kill the command after this long. Defaults to 10 minutes. */
  timeoutMs?: number;
  /** Guest user to run as. Overrides the sandbox default. */
  user?: string;
  /** Called with decoded text as stdout arrives. */
  onStdout?: (text: string) => void;
  /** Called with decoded text as stderr arrives. */
  onStderr?: (text: string) => void;
  /** Abort the request; the daemon kills the guest process group and `run` throws a `KumobaError` with code `aborted`. */
  signal?: AbortSignal;
  /** Bytes of stdout and of stderr to keep in the result. Defaults to 1 MiB each. */
  maxOutputBytes?: number;
};

export type RunResult = {
  /** Process exit code, or `null` when it timed out or was killed by the daemon. */
  exitCode: number | null;
  stdout: string;
  stderr: string;
  timedOut: boolean;
  /** Signal number when the process died from a signal. */
  signal?: number;
  /** True when `exitCode === 0`. */
  ok: boolean;
  /** True when stdout or stderr exceeded `maxOutputBytes` and was cut. */
  truncated: boolean;
};

export type FileEntry = {
  name: string;
  kind: "file" | "directory" | "other";
  size: number;
};

export type FileOptions = CallOptions & {
  /** Guest user to act as. Overrides the sandbox default. */
  user?: string;
};

export type ReadOptions = FileOptions & {
  /** Refuse files larger than this. Defaults to 64 MiB. */
  maxBytes?: number;
};

export type Secret = {
  name: string;
  value: string;
  /** Hosts whose HTTPS requests receive the real value. */
  hosts: string[];
  /** Environment variables that carry the placeholder inside the guest. */
  envVars: string[];
};

export type ExposeOptions = CallOptions & {
  /** Seconds the link stays valid (1 to 3600). Defaults to 600. */
  ttlSeconds?: number;
};

export type Exposed = {
  /** Path on the daemon, `/v1/preview/<token>/` (`/v1/preview/<hostId>/<token>/` from a fleet). */
  path: string;
  /** Full URL for a browser: under `publicUrl` when set, otherwise kumobad's link, or `null` when it has none. */
  url: string | null;
  expiresAt: Date;
};

export type ScreenshotOptions = CallOptions & {
  format?: "png" | "jpeg";
  /** JPEG quality, 1 to 100. Defaults to 75. */
  quality?: number;
  /** Resize factor, for example 0.5. Defaults to 1. */
  scale?: number;
  /** Draw the mouse cursor. Defaults to false. */
  cursor?: boolean;
  settle?: boolean;
};

export type MouseButton = "left" | "middle" | "right";

export type AccessibilityNode = {
  role?: string | undefined;
  name?: string | undefined;
  states?: string[] | undefined;
  bounds?:
    | {
        x?: number | undefined;
        y?: number | undefined;
        width?: number | undefined;
        height?: number | undefined;
      }
    | undefined;
  children?: AccessibilityNode[] | undefined;
};

export type DisplayInfo = { width: number; height: number };

/**
 * What happened to a proxied connection. Newer daemons may report values this SDK does
 * not know yet; those come through as plain strings.
 */
export type AccessDecision =
  "allowed" | "denied" | "failed" | "revoked" | "reset" | "dropped" | (string & {});

/** One proxied connection attempt, as recorded by kumobad's egress broker. */
export type AccessEntry = {
  sandboxId: string;
  /** Labels the sandbox carried when the connection was made. */
  labels: Record<string, string>;
  host: string;
  port: number;
  /**
   * `denied` covers allowlist misses and attempts at private or metadata addresses.
   * `failed` means the destination was allowed but could not be reached: the DNS lookup
   * failed or timed out, or the connection or the upstream proxy failed.
   * `revoked` means it was allowed, then closed because the sandbox's network changed.
   * `reset` means hibernation cut off an established connection.
   * `dropped` is a marker, not a connection: `dropped` says how many records from this
   * sandbox were not kept because it exceeded 10000 per hour or the daemon fell behind.
   */
  decision: AccessDecision;
  /** Bytes sent to the guest. */
  bytesIn: number;
  /** Bytes sent by the guest. */
  bytesOut: number;
  startedAt: Date;
  completedAt: Date;
  /** Records not kept, only on `dropped` markers. */
  dropped?: number;
  /** Route name when matched by a named per-sandbox egress route. */
  route?: string;
  /** Structured failure reason for routed proxy errors (e.g. `proxy_auth_rejected`). */
  reason?: string;
};

/**
 * Why a sandbox stopped. Newer daemons may report values this SDK does not know yet;
 * those come through as plain strings.
 */
export type StopReason =
  | "api"
  | "auto_stop"
  | "guest_exit"
  | "crash"
  | "shutdown"
  | "hibernated"
  | "max_lifetime"
  | "lease_expired"
  | (string & {});

/**
 * Why kumobad deleted a sandbox by itself. Newer daemons may report values this SDK does
 * not know yet; those come through as plain strings.
 */
export type DeleteReason = "disk_pressure" | "max_lifetime" | "lease_expired" | (string & {});

/** Why kumobad resumed a paused or hibernated sandbox. */
export type ResumeReason = "preview" | (string & {});

/**
 * What happened to a sandbox. Newer daemons may report values this SDK does not know
 * yet; those come through as plain strings.
 */
export type SandboxEventType =
  | "created"
  | "started"
  | "stopped"
  | "deleted"
  | "dropped"
  | "secrets_dropped"
  | "network_changed"
  | "paused"
  | "resumed"
  | (string & {});

/** One change in a sandbox's life, as kumobad recorded it. */
export type SandboxEvent = {
  /**
   * `created`, `started` (finished booting), `stopped` or `deleted`, `network_changed` when
   * its network policy changed, or `secrets_dropped` when an update with
   * `dropUnreachableSecrets` removed secrets, named in `secrets`.
   * `resumed` marks a pause ending or a successful restore from hibernation.
   * `dropped` is a marker, not a change: `dropped` says how many events for this sandbox
   * kumobad could not write.
   */
  type: SandboxEventType;
  sandboxId: string;
  /** Labels the sandbox carried at the time. */
  labels: Record<string, string>;
  /** When it happened. */
  at: Date;
  /**
   * On `stopped`: `api` (a stop or delete call), `auto_stop`, `guest_exit` (the guest
   * shut down cleanly), `crash` (the VM ended any other way, including while kumobad was
   * down) or `shutdown` (kumobad was stopping). On `deleted`: `disk_pressure` when kumobad
   * deleted an old stopped sandbox to make room for a create
   * (`KUMOBAD_PRUNE_STOPPED_ON_DISK_PRESSURE_MS`); absent for a delete call, a prune or
   * `autoDeleteMinutes`. On `resumed`: `preview` when a preview link request woke a paused
   * or hibernated sandbox; absent for an explicit resume or command.
   */
  reason?: StopReason | DeleteReason | ResumeReason;
  /** Events not kept, only on `dropped` markers. */
  dropped?: number;
  /** Names of the secrets removed, only on `secrets_dropped`. */
  secrets?: string[];
  /** The network mode before the change, only on `network_changed`. */
  previousMode?: NetworkMode | (string & {});
  /** The network mode after the change, only on `network_changed`; it can equal `previousMode`. */
  mode?: NetworkMode | (string & {});
  /**
   * Only on `network_changed`: true when the change closed established connections the new
   * policy no longer allows, each with a `revoked` access log entry. Always false for a
   * stopped sandbox.
   */
  revoked?: boolean;
};

export type EventsOptions = CallOptions & {
  /** `nextCursor` from the previous page. Leave it out to start from the oldest kept event. */
  cursor?: string;
  /** Maximum events per host in this page, up to 10000. Defaults to 1000. */
  limit?: number;
};

type FleetLogStatus = {
  /** Fleet hosts that did not answer. The cursor keeps their positions. */
  unavailableHosts?: string[] | undefined;
  /** Fleet hosts dropped from the cursor on this page. */
  removedHosts?: string[] | undefined;
};

export type EventsPage = FleetLogStatus & {
  /** Fleet hosts whose event logs started over. */
  resetHosts?: string[] | undefined;
  /** Fleet hosts where events expired before you read them. */
  gapHosts?: string[] | undefined;
  /**
   * In recorded order within each host. That is not always `at` order: a
   * stop is stamped when the VM exited and can be recorded after a later event.
   */
  events: SandboxEvent[];
  /** More events are waiting past this page. */
  truncated: boolean;
  /**
   * Pass it back as `cursor` to read on. A single host keeps its cursor on an empty page.
   * A fleet can drop removed hosts even on an empty page. Null when no position remains.
   */
  nextCursor: string | null;
  /**
   * The cursor came from another event log, another host's or one whose state directory
   * was recreated, so this page starts from the oldest kept event instead.
   */
  reset: boolean;
  /**
   * Events after the cursor were deleted after 72 hours, so some were missed. Reported once:
   * `nextCursor` moves past them.
   */
  gap: boolean;
};

export type AccessLogOptions = CallOptions & {
  /** Start of the window. Defaults to two hours ago. */
  since?: Date;
  /** End of the window, exclusive. Defaults to now. */
  until?: Date;
  /** Resume with the previous page's `nextCursor`, `since` and `until`. */
  cursor?: string;
  /** Maximum entries per host per page, up to 50000. Defaults to 10000. */
  limit?: number;
};

export type AccessLogPage = FleetLogStatus & {
  /** In recorded order within each host. */
  entries: AccessEntry[];
  /** An answering host has more entries. An unavailable host may still owe a page when false. */
  truncated: boolean;
  /** Resume with this cursor and the same time window. Null when no pages remain. */
  nextCursor: string | null;
  /** The time window used, including any defaults. */
  since: Date;
  until: Date;
};

export type RenewLeasesOptions = CallOptions & {
  ids: readonly string[];
  leaseSeconds?: number;
};

export type RenewedLease = {
  id: string;
  leaseExpiresAt: Date;
};

export type LeaseFailure = {
  id: string;
  status: number;
  error: string;
  message: string;
};

export type RenewLeasesResult = {
  renewed: RenewedLease[];
  failed: LeaseFailure[];
};

export type BatchAction = "create" | "start" | "stop" | "hibernate" | "pause" | "resume" | "delete";

export type BatchCreateItem = {
  labels?: Record<string, string>;
  maxLifetimeSeconds?: number;
  leaseSeconds?: number;
  deleteOnExpiry?: boolean;
  placement?: Record<string, string>;
};

export type BatchCreateOptions = CallOptions &
  Omit<CreateOptions, "start"> & {
    count?: number;
    items?: BatchCreateItem[];
    start?: boolean;
    placement?: Record<string, string>;
  };

export type BatchActionOptions = CallOptions & {
  ids: readonly string[];
  ifIdleForMs?: number;
};

export type BatchFailure = {
  index?: number | undefined;
  id?: string | undefined;
  status: number;
  error: string;
  message: string;
  mayExist?: boolean | undefined;
};

export type BatchDeleteResult = {
  deleted: string[];
  failed: BatchFailure[];
};

export type BulkDeleteOptions = CallOptions & {
  labels: Record<string, string>;
  dryRun?: boolean;
};

export type BulkDeleteResult = {
  deleted: string[];
  failed: BatchFailure[];
  dryRun: boolean;
  unavailableHosts?: string[] | undefined;
};

export type WarmState = "running" | "paused";

export type CreatePoolOptions = CallOptions & {
  name: string;
  image?: string;
  cpu?: number;
  memoryMib?: number;
  network?: NetworkOption;
  egressRoutes?: EgressRouteInput[];
  labels?: Record<string, string>;
  autoStopMinutes?: number;
  autoHibernateMinutes?: number;
  autoDeleteMinutes?: number | null;
  maxLifetimeSeconds?: number;
  leaseSeconds?: number;
  deleteOnExpiry?: boolean;
  minWarm: number;
  maxWarm?: number;
  warmState?: WarmState;
  placement?: Record<string, string>;
};

export type PoolHostStatus = {
  hostId: string;
  minWarm: number;
  maxWarm: number;
  ready: number;
  warming: number;
};

export type PoolStatus = {
  name: string;
  image: string;
  cpu: number;
  memoryMib: number;
  network: Network;
  egressRoutes?: EgressRouteInfo[] | undefined;
  egressRouteCredentials?: "loaded" | "missing" | undefined;
  labels: Record<string, string>;
  autoStopMinutes: number;
  autoHibernateMinutes?: number | undefined;
  autoDeleteMinutes: number | null;
  maxLifetimeSeconds?: number | undefined;
  leaseSeconds?: number | undefined;
  deleteOnExpiry?: boolean | undefined;
  minWarm: number;
  maxWarm: number;
  warmState: WarmState;
  ready: number;
  warming: number;
  revision?: number | undefined;
  hosts?: PoolHostStatus[] | undefined;
  failedHosts?: Array<{ hostId: string; status: number; message: string }> | undefined;
};

export type ClaimPoolOptions = CallOptions & {
  labels?: Record<string, string>;
  maxLifetimeSeconds?: number;
  leaseSeconds?: number;
  deleteOnExpiry?: boolean;
  autoStopMinutes?: number;
  autoDeleteMinutes?: number;
  fallbackCreate?: boolean;
  waitMs?: number;
  user?: string;
};

export type PoolDeleted = {
  deleted: boolean;
  name: string;
  removedWarm: number;
  unavailableHosts?: string[] | undefined;
};
