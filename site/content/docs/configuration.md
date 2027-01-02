---
title: Configuration
description: "Every environment variable for kumoba: kumobad daemon settings and log lines, CLI and SDK client settings, and installer options that override defaults."
---

kumoba works without configuration. Each setting below overrides one default.

## Daemon (`kumobad`)

Set these in kumobad's environment. `kumobad --help` prints the same list.

| Variable | Default | Meaning |
| --- | --- | --- |
| `KUMOBA_HOME` | `~/.kumoba` | Base directory for the defaults below |
| `KUMOBAD_IMAGES` | every `$KUMOBA_HOME/images/*.raw` | Images to serve, as `name=/path/to/image.raw,...` |
| `KUMOBAD_STATE_DIR` | `$KUMOBA_HOME/state` | Sandbox disks, metadata and keys |
| `KUMOBAD_TOKEN_FILE` | `$KUMOBA_HOME/token`, created on first start | Bearer token, 32 bytes or more |
| `KUMOBAD_TOKEN_FILE_NEXT` | none | A second bearer token, accepted beside the first while clients switch to it. A missing file means no second token |
| `KUMOBAD_WORKER` | next to `kumobad` | The `kumoba-worker` binary |
| `KUMOBAD_MACOS_AGENT` | `kumoba-guest-macos` next to `kumobad` | The guest agent `kumobad macos-image` installs into a macOS image |
| `KUMOBAD_VIEW` | `kumoba-view-host` next to `kumobad` | The live view engine `kumobad` starts for a macOS sandbox's desktop link |
| `KUMOBAD_SOCKET` | `$KUMOBA_HOME/kumobad.sock` unless `KUMOBAD_LISTEN` is set | Unix socket for the API, mode 0600 |
| `KUMOBAD_LISTEN` | `127.0.0.1:7788` when neither it nor `KUMOBAD_SOCKET` is set | `host:port` for the API. An address other than loopback needs TLS |
| `KUMOBAD_PREVIEW_LISTEN` | `127.0.0.1:7789` when nothing else is set | `host:port` that serves previews and the desktop to browsers. An address other than loopback needs TLS |
| `KUMOBAD_PREVIEW_URL` | `http://<preview listen address>`, `https://` with TLS | Base URL browsers reach that listener at, behind a reverse proxy or another host name. Required when the preview listener is on `0.0.0.0` or `[::]` |
| `KUMOBAD_TLS_CERT` | none | PEM certificate chain. With `KUMOBAD_TLS_KEY`, both TCP listeners speak TLS; the Unix socket stays plain. See [Run sandboxes on another machine](/guide/remote-daemon) |
| `KUMOBAD_TLS_KEY` | none | PEM private key of that certificate |
| `KUMOBAD_TLS_CLIENT_CA` | none | PEM CA certificates. The API listener then accepts only clients with a certificate one of them signed (mutual TLS). The token is still required, and previews take no client certificate |
| `KUMOBAD_MAX_RUNNING` | `4` | Sandboxes running or booting at once: a whole number from 1 to 8192, or `auto` to size it from memory and CPUs (below). Any other value stops kumobad at startup. A create with `start`, and `/v1/run`, take a slot before they copy the disk and answer 429 `capacity` at once when none is free; `GET /v1/capacity` reads the count |
| `KUMOBAD_RESERVED_MEMORY_MIB` | `2048` | Memory in MiB that `auto` and `KUMOBAD_ADMIT_BY_MEMORY` leave to the host and kumobad itself |
| `KUMOBAD_SANDBOX_MEMORY_MIB` | `4096`, what a create gets without `memoryMib` | Memory in MiB of the sandbox that `auto` sizes the limit for, 256 to 16384 like a create |
| `KUMOBAD_SANDBOX_CPUS` | `2`, what a create gets without `cpu` | vCPUs of the sandbox that `auto` sizes the limit for, 1 to 8 like a create. Any other value stops kumobad at startup |
| `KUMOBAD_MIN_FREE_DISK_MIB` | `1024` | Free disk in MiB, in the state directory's filesystem, that a create must leave (below). `0` refuses only a copy that cannot fit at all. Not a whole number stops kumobad at startup |
| `KUMOBAD_PRUNE_STOPPED_ON_DISK_PRESSURE_MS` | off | Milliseconds. A create that would cut into `KUMOBAD_MIN_FREE_DISK_MIB` first deletes stopped sandboxes that stopped at least this long ago, oldest first, until it fits (below). `0` takes any stopped sandbox. Not a whole number stops kumobad at startup |
| `KUMOBAD_ADMIT_BY_MEMORY` | `0` | `1` admits sandboxes by the memory they ask for as well as by count (below). Any other value stops kumobad at startup |
| `KUMOBAD_HOST_LABELS` | none | `key=value[,key2=value2]` labels `GET /v1/info` reports for this host, for clients that place sandboxes across hosts. A key follows the sandbox label rules (not empty, no `:`); a malformed entry or a key set twice stops kumobad at startup |
| `KUMOBAD_DISK_MODE` | `auto` | How a sandbox gets its disk. `auto` gives each sandbox a copy-on-write layer over a shared copy of the image on a Mac and on Linux filesystems that can't clone files, and a clone of that shared copy on XFS and Btrfs (see [Disks](/architecture#disks)). `copy` makes a full copy for every sandbox, as kumobad 0.10 did. Any other value stops kumobad at startup |
| `KUMOBAD_DRAIN_ON_START` | `0` | `1` starts kumobad [draining](/http-api#drain): it creates no sandboxes until `DELETE /v1/drain` (`kumoba undrain`). `strict` also refuses to start stopped sandboxes. Any other value stops kumobad at startup. Without it a restart ends a drain |
| `KUMOBAD_ALLOW_PRIVATE_HOSTS` | none | Intranet host names and IPv4 or IPv6 CIDRs sandboxes may reach, on ports 80 and 443 unless an entry adds `:port` or `:*` (`10.20.0.0/16:5432`, `[2600:1f18:abcd::/56]:*`). IPv6 entries always go in brackets. IPv6 destinations are reachable only through an entry here. A range does not bypass the upstream proxy |
| `KUMOBAD_UPSTREAM_PROXY` | none | `http://[user:pass@]host[:port]` proxy for outbound traffic |
| `KUMOBAD_NO_PROXY` | none | Host names, and IP addresses for connections to an address, reached directly instead of through the proxy |
| `KUMOBAD_UPSTREAM_PROXY_CONNECT` | `address` | Only `address` is accepted: the proxy `CONNECT` names the checked IP. `host` stops kumobad at startup because the proxy could resolve that name to a different address. Configure proxy rules for IP targets, use `KUMOBAD_NO_PROXY` for direct destinations, or opt into per-sandbox routes with `KUMOBAD_PROXY_ROUTES_FILE` |
| `KUMOBAD_PROXY_ROUTES_FILE` | none | JSON policy file listing trusted corporate proxies (`url`, `allowByName`, `allowWildcard`, optional `connectTimeoutMs` and `caFile`) that per-sandbox `egressRoutes` may use. Reloaded on `SIGHUP` without stopping sandboxes; removing or narrowing a proxy revokes open tunnels using it |
| `KUMOBAD_MAX_CONNECTIONS` | `clamp(RLIMIT_NOFILE / 8, 8, 32768)` | Maximum concurrent connections per listener (explicit override 1 to 65536). `KUMOBA_FLEET_MAX_CONNECTIONS` sets the same override for `kumobad fleet`. TCP/TLS API listeners also support HTTP/2 multiplexing (up to 8192 concurrent streams per connection) |
| `KUMOBAD_REAP_INTERVAL_MS` | `5000` | How often kumobad checks hard `maxLifetimeSeconds` TTLs, `leaseSeconds` deadlines, and idle timers, in milliseconds (100 to 300000) |
| `KUMOBAD_REAP_PARALLEL` | `32` | Maximum sandboxes reaped concurrently per pass (1 to 1024) |
| `KUMOBAD_LIBKRUNFW` | `../lib` next to `kumobad`, then the system | Path to the guest Linux kernel payload (`libkrunfw` ABI 6). |

### Automatic concurrency (`KUMOBAD_MAX_RUNNING=auto`)

When set to `auto`, kumobad computes the concurrency limit once at startup as:

```text
min(floor((host_memory - KUMOBAD_RESERVED_MEMORY_MIB) / KUMOBAD_SANDBOX_MEMORY_MIB),
    floor(host_cpus / KUMOBAD_SANDBOX_CPUS))
```

The result is clamped between `1` and `8192`. With defaults, an 8-CPU, 16 GiB host runs 3 sandboxes and a 4-CPU host runs 2.

- **CPUs and cgroups.** Logical CPUs within kumobad's CPU affinity count. On Linux with `/sys/fs/cgroup`, lower cgroup memory limits (such as systemd `MemoryMax=`) and CPU quotas (`CPUQuota=`) override host totals.
- **CPU oversubscription.** Set `KUMOBAD_SANDBOX_CPUS=1` (or a numeric `KUMOBAD_MAX_RUNNING`) to let sandboxes share host CPUs.
- **Startup warnings.** If remaining memory or CPUs are below one sandbox, the limit stays `1` and kumobad logs `max_running_short_of_memory` or `max_running_short_of_cpus`. macOS sandboxes keep their separate limit of `2`.

### Memory admission (`KUMOBAD_ADMIT_BY_MEMORY=1`)

With `KUMOBAD_ADMIT_BY_MEMORY=1`, kumobad checks requested memory against `host_memory (or cgroup limit) - KUMOBAD_RESERVED_MEMORY_MIB` (reported as `memoryMibInUse` and `memoryMibBudget` in `GET /v1/capacity`).

- Requests exceeding the remaining budget return `429 capacity` before copying disk (or wait in FIFO order when `waitMs` is set).
- Requests larger than the entire host budget return `422 exceeds_host_memory` immediately, even with `waitMs`.
- macOS sandboxes count the memory configured in `machine.json`. If the budget is smaller than `256` MiB, kumobad exits at startup.
- Waiting requests (`waitMs`) are served in strict FIFO order so large sandboxes are not starved by smaller ones. Waiting macOS sandboxes hold back only other macOS sandboxes.

### Free disk checks (`KUMOBAD_MIN_FREE_DISK_MIB`)

Before copying an image for `create` or `run`, kumobad verifies that free space in `KUMOBAD_STATE_DIR` (minus in-flight copies) stays above `KUMOBAD_MIN_FREE_DISK_MIB`; otherwise it returns `507 disk_full` without writing anything.

- Copy-on-write clones (Btrfs, XFS reflinks, APFS) require zero upfront space; full copies count allocated blocks on Linux and full image size on macOS.
- The default `1024` MiB protects daemon state writes from filling the disk. Raise it to a few GiB per concurrent sandbox on busy hosts; `0` still refuses copies that cannot fit at all.
- Inspect `disk` in `GET /v1/capacity` or `GET /v1/info`, and use [`POST /v1/sandboxes/prune-stopped`](/http-api#prune-stopped-sandboxes) to delete old stopped sandboxes.

### Automatic pruning on disk pressure

When `KUMOBAD_PRUNE_STOPPED_ON_DISK_PRESSURE_MS` is set, a create that would cross `KUMOBAD_MIN_FREE_DISK_MIB` deletes stopped sandboxes older than that threshold (oldest first, one at a time) until the create fits.

- Running, booting, busy, and in-flight sandboxes are never deleted. Never-started sandboxes count from creation; imported or moved sandboxes count from arrival.
- Each deletion emits a `deleted` event (`"reason": "disk_pressure"`) and logs `disk_pressure_pruned`.
- If a delete frees less than half the sandbox's size while space is still short (common with reflink/clone disks), pruning stops early and subsequent creates return `507` without pruning for 60 seconds or until free space increases.
- Because this deletes stopped sandbox data automatically, it is disabled unless explicitly set.

### Reloading, pairing, and connection limits

- **Live reload (`SIGHUP`).** Reloads TLS certificates, keys, client CAs, both token files, and `KUMOBAD_PROXY_ROUTES_FILE` without stopping sandboxes or open connections, logging `tls_reloaded`, `token_reloaded`, and `proxy_routes_reloaded`. Invalid files leave previous credentials and proxy policies active. See [Rotate certificates and tokens](/guide/remote-daemon#rotate-certificates-and-tokens).
- **Fleet pairing.** `kumobad host init [--address <name-or-ip>]... [--force]` writes `$KUMOBA_HOME/tls/` and prints a pairing code (`kumobad host pair-code` prints more). When explicit TLS env vars are unset and `host.json` exists, kumobad serves mutual TLS and accepts `POST /v1/pair`. See [Set up a host for a fleet](/guide/remote-daemon#set-up-a-host-for-a-fleet).
- **Listener limits and HTTP/2.** Each listener (Unix socket, API, preview) caps concurrent connections (including shells, live views, and WebSockets) at `clamp(open_file_limit / 8, 8, 32768)` unless overridden with `KUMOBAD_MAX_CONNECTIONS` (or `KUMOBA_FLEET_MAX_CONNECTIONS`, 1 to 65536) and logs `connections_full` when full. API listeners serve both HTTP/1.1 and HTTP/2 (`h2` over TLS ALPN and `h2c` prior knowledge, up to 8192 concurrent streams per connection). TCP connections send keepalives after 60 s (closing after 4 unanswered probes 15 s apart), require headers within 30 s, close idle connections after 30 s, and enforce a 10 s TLS handshake timeout. Raise the hard open-file limit (`ulimit -Hn` or systemd `LimitNOFILE=`) for higher concurrency.

### Log lines

kumobad and `kumobad fleet` log to stderr, one JSON object per line, such as `{"error":null,"event":"auto_stop","level":"info","sandboxId":"...","type":"kumobad"}`. Every line has `"type": "kumobad"`, an `event` and a `level`:

| `level` | Meaning | Events |
| --- | --- | --- |
| `error` | kumobad failed to do something | `fatal` (kumobad could not start), a failed reload, `pair_failed`, `fleet_hosts_unreadable`, and any other event that carries an `error`, such as `meta_persist_failed`, `meta_restore_failed` or a failed `auto_stop` |
| `warn` | kumobad carries on, but something needs a look, such as a client it refused | `tls_refused`, `network_reconciled` (a sandbox took the network its saved settings name at start), `listen_skipped`, `preview_listen_skipped`, `connections_full`, `pair_refused`, `token_file_readable`, `fleet_key_readable`, `max_running_short_of_memory`, `max_running_short_of_cpus`, `shutdown_deadline`, and `fleet_host` for a host that turned `unhealthy` or `refused` |
| `info` | Routine | `ready`, `fleet_ready`, `drain`, `paired`, a successful reload, `fleet_host` for a host that is `active` or `draining`, and sandbox events such as `auto_stop` or `disk_pressure_pruned` without an `error` |

A line with an `error` that is not null is never `info`: it is `error`, or `warn` when kumobad carries on and the cause is usually outside it, such as a client that failed the TLS handshake or a default port already in use. A supervisor can filter on `level` instead of reading every line from stderr as an error. When `kumobad` or `kumobad fleet` cannot start, the reason is a `fatal` line too, not plain text. Commands that print for a person, such as `kumobad host init` and `kumobad fleet add`, still write plain text.

## Clients (CLI and SDK)

| Variable | Default | Meaning |
| --- | --- | --- |
| `KUMOBA_URL` | `unix://$KUMOBA_HOME/kumobad.sock` | The daemon: `unix:///path`, `http://127.0.0.1:port` (loopback or `localhost` only), or `https://host:port` for one on another machine |
| `KUMOBA_TOKEN` | contents of `KUMOBA_TOKEN_FILE` | Bearer token |
| `KUMOBA_TOKEN_FILE` | `$KUMOBA_HOME/token` | File holding the token |
| `KUMOBA_CA_FILE` | the public CAs | PEM CA certificates to trust for an `https://` daemon instead of the public ones |
| `KUMOBA_CERT_FILE`, `KUMOBA_KEY_FILE` | none | PEM client certificate and key, for a daemon that requires mutual TLS. These three apply only to an `https://` URL; with another URL the client stops with an error |
| `KUMOBA_PUBLIC_URL` | none | SDK only: base URL browsers reach the preview listener at, used for `expose()` and `liveView()` links instead of the daemon's own |
| `KUMOBA_USER` | the image's default user | SDK only: guest user for commands and files |

## Installer (`install.sh`)

| Variable | Default | Meaning |
| --- | --- | --- |
| `KUMOBA_VERSION` | the latest release | Release to install, such as `@version@` |
| `KUMOBA_HOME` | `~/.kumoba` | Install directory |
| `KUMOBA_IMAGE` | `default` | `default`, `test` or `none` |
