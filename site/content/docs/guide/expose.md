---
title: Open a web app from a sandbox
description: Open a web app running inside a kumoba sandbox from your browser with kumoba expose, which gives the sandbox port a signed link that expires.
---

`kumoba expose` gives a port inside a sandbox a signed link that your browser can open. The link expires, and it works only for that sandbox and port.

Before you begin, [install kumoba and start `kumobad`](/getting-started), and have a started sandbox in `$id`.

1. Start a server in the sandbox. Use `setsid` so it keeps running after the command returns:

   ```sh
   kumoba exec "$id" --user kumoba -- sh -c 'cd /workspace && setsid python3 -m http.server 8000 > /dev/null 2>&1 < /dev/null &'
   ```

2. Open it:

   ```sh
   kumoba expose "$id" --port 8000 --ttl-seconds 600 --open
   ```

The link lasts `--ttl-seconds`, up to an hour. Links are served on kumobad's preview listener, `127.0.0.1:7789` by default, which is a separate origin from the API so a page from the sandbox can't call it. Redirects from the app stay inside the link.

## Programmatic port proxy (no token in URL)

For RL harnesses, sidecar HTTP/RPC servers, or full-stack web apps that rely on root-relative paths (`/api/...`, `/assets/...`), cookies, `Authorization`, or custom `X-*` headers — even when the sandbox has `network.mode = "blocked"` — call the header-authenticated port proxy directly on the API listener (or `kumobad fleet` with `<hostId>.<sandboxId>`):

```sh
# With the daemon bearer token (optionally forwarding a guest Authorization header):
curl -H "Authorization: Bearer $(cat ~/.kumoba/token)" \
     -H "X-Kumoba-Forwarded-Authorization: Bearer guest-secret" \
     -H "X-CSRF-Token: token123" \
     "http://127.0.0.1:7788/v1/sandboxes/$id/ports/8000/proxy/api/status"

# Or with the signed preview token from `kumoba expose` (guest Authorization passes untouched):
curl -H "X-Kumoba-Preview-Token: $preview_token" \
     -H "Authorization: Bearer guest-secret" \
     "http://127.0.0.1:7788/v1/sandboxes/$id/ports/8000/proxy/api/status"
```

Request and response bodies stream over HTTP/1.1 (configurable up to `KUMOBAD_PROXY_MAX_BODY_BYTES`, 256 MiB by default; post-upload response head timeout configurable via `KUMOBAD_PROXY_HEAD_TIMEOUT_SECONDS`, 60 s by default) and WebSocket upgrades work bidirectionally.

On a `kumobad fleet` preview listener, direct header-authenticated root requests (without a wildcard subdomain) pass `X-Kumoba-Preview-Token: <hostId>/<token>` so the fleet can route to the owning host.

## Wildcard subdomain and cookie mode for root-relative SPAs

To run full-stack SPAs (such as Penpot, GitLab, or Next.js) at `/` on the preview listener without tokens in URLs:

1. Point `*.preview.example.com` at the preview listener and set `KUMOBAD_PREVIEW_WILDCARD_DOMAIN=preview.example.com` (or `KUMOBA_FLEET_PREVIEW_WILDCARD_DOMAIN` on a fleet). For full browser site-isolation between sibling sandboxes, register the wildcard domain on the [Public Suffix List](https://publicsuffix.org/); kumobad also strips `Domain=` attributes from guest `Set-Cookie` headers, uses `__Host-kumoba_preview` over HTTPS, and enforces same-origin checks on cookie-authenticated WebSockets and unsafe HTTP methods.
2. Call `POST /v1/sandboxes/$id/preview` (`kumoba expose`), which returns `token`, `wildcardUrl` (`https://8000-$id.preview.example.com/`), and `bootstrapUrl`.
3. For browsers and Playwright/CDP automation, open `bootstrapUrl` once (avoid setting `X-Kumoba-Preview-Token` via global `extraHTTPHeaders`, which browsers also send to third-party origins). `bootstrapUrl` sets a strictly host-only `HttpOnly; SameSite=Lax` cookie (`__Host-kumoba_preview` + `Secure` over HTTPS, never scoped to `.preview.example.com`) and redirects cleanly to `/`, stripping the token from the URL.

To share links beyond your machine, put a reverse proxy in front of the preview listener and set `KUMOBAD_PREVIEW_URL` to its public address. See [Running as a service](/service).
