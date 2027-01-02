---
title: Security model
description: "kumoba's security model for untrusted code: hardware VM isolation, network blocks, secrets, signed preview links, daemon access and vulnerability reports."
---

## VM isolation

Each sandbox runs in a hardware-isolated VM with its own kernel on kumoba's built-in Rust VMM (`kumoba-vmm`). A guest has no network card; its only channels to the host are the guest agent over vsock and the egress proxy.

## Formal verification

Core host-guest safety boundaries are proved with [Verus](/verification) (976 obligations checked in CI on every commit): guest memory and IRQ layout, virtio queue and block bounds, vsock credit accounting, host-folder FUSE path confinement, snapshot manifest validation, always-blocked network ranges, and streaming secret redaction. See [Formal verification](/verification) for exact coverage and the Trusted Computing Base.

## Network and corporate proxies

- **Always-blocked destinations.** Loopback, link-local, AWS/GCP/Azure/Alibaba metadata and service addresses, IPv4-embedded IPv6 addresses, and the host's own addresses are never reachable regardless of sandbox policy. See [Always blocked](/http-api#always-blocked).
- **Private ranges and IPv6.** Private and IPv6 addresses are blocked by default. An operator can open specific intranet hosts and ranges with `KUMOBAD_ALLOW_PRIVATE_HOSTS` (ports 80 and 443 unless an entry specifies others). IPv6 destinations require an explicit entry because global IPv6 addresses can belong to your own network.
- **Sandbox allowlists.** A sandbox allowlist can only narrow these rules (`0.0.0.0/0` reaches public IPv4 addresses only). IP and CIDR entries match connections to IP addresses directly, never hostnames that resolve into the range, so kumobad resolves only listed hostnames.
- **Corporate proxies.** With `KUMOBAD_UPSTREAM_PROXY`, kumobad resolves and validates each destination before tunnelling through the proxy, and the guest's TLS session runs inside the tunnel. An opened private range still goes through the upstream proxy unless `KUMOBAD_NO_PROXY` lists the exact address (or the entry is a hostname).
- **Per-sandbox proxy routes.** With `KUMOBAD_PROXY_ROUTES_FILE`, an operator can explicitly allow listed proxies to resolve scoped host patterns (`allowByName`, or catch-all `*` only with `allowWildcard: true`) by name per sandbox via `egressRoutes`. Sandbox `network` policies still decide first, IP literals / `localhost` / cloud metadata hosts are never routed by name, route passwords stay in zeroized host memory only (never persisted to disk or exposed to the guest), and a single-flight auth latch stops after the first `407` rejection. Removing or narrowing a proxy on `SIGHUP` revokes open tunnels using it.

## Secrets

Secret values stay in daemon memory on the host. The guest holds only a placeholder, and the egress proxy injects the real value solely into HTTPS requests addressed to that secret's allowed hosts. See [How secrets work](/secrets).

## Previews and live view

- **Signed links.** Preview links are signed, bound to one sandbox and port, and expire. Browsers load them from a separate listener (`127.0.0.1:7789`) that serves nothing else, keeping sandbox pages isolated from the API origin. Redirects stay inside the preview.
- **Desktop links.** Anyone with a desktop preview link can view the screen and send input until it expires, so treat it like a password. A `watchUrl` link restricts access cryptographically: kumobad connects to the engine with a separate watch token that never reaches the browser, and the engine ignores all input on watch streams.
- **Viewer isolation.** On Linux sandboxes, the live view engine runs inside the VM on guest loopback. On macOS sandboxes, it runs on the host as your user, reads frames copied by the worker, and listens on a private per-sandbox socket that only `kumobad` connects to.
- **Clipboard boundaries.** Text leaves a sandbox only within two seconds of a copy shortcut in the live view or when you click **Copy from desktop**. On macOS sandboxes, the worker accesses the signed-in user's clipboard through the guest agent only during paste, copy, **Copy from desktop**, or non-US character entry.
- **Known limit.** All previews currently share one browser origin, so `localStorage` and other origin-scoped storage are shared across sandboxes. Avoid opening untrusted previews in a browser profile where preview storage matters. Per-sandbox origins are planned.

## Daemon access

- **Local and TLS listeners.** The Unix socket uses mode `0600`. TCP listeners bind only to loopback unless TLS (`KUMOBAD_TLS_CERT` and `KUMOBAD_TLS_KEY`) is configured; kumobad refuses to start on non-loopback addresses without TLS.
- **Authentication and mTLS.** Every API request requires the bearer token. With `KUMOBAD_TLS_CLIENT_CA`, clients must also present a certificate signed by a listed CA or fail during the TLS handshake. The preview listener does not request client certificates (so browsers can open signed links); restrict both ports with a firewall.
- **Fleet pairing.** After `kumobad host init`, the API listener accepts unauthenticated TLS handshakes solely for `POST /v1/pair` with a hashed, single-use pairing token that expires after one hour (5 wrong tokens in a minute trigger `429` for that address while valid tokens still pair). Every other route, including `/healthz` and previews, returns `403`. Certificates signed by an untrusted CA still fail the handshake. Because pairing issues a signed client certificate and the bearer token, treat unused pairing codes like the token itself.
- **Live reload (`SIGHUP`) and rotation.** Sending `SIGHUP` reloads TLS certificates, keys, client CAs, and tokens. Existing TLS sessions remain open (so revoking a client CA blocks only new connections), while every request re-checks the bearer token immediately. Open shells, live views, and previously issued preview links stay valid until they close or expire (at most one hour); restart kumobad to terminate everything immediately. Set `KUMOBAD_TOKEN_FILE_NEXT` for zero-downtime token rotation, then remove it and send `SIGHUP`.
- **Connection caps.** Each listener caps open connections (including shells, live views, and WebSockets) at one-eighth of kumobad's open-file limit and closes idle connections that send no request within 30 seconds, preventing a flood on one TCP listener from stalling the Unix socket or running sandboxes.

See [Run sandboxes on another machine](/guide/remote-daemon) for setup steps.

<!--@include: ../../../SECURITY.md{3,}-->
