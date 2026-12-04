# Network access and secrets

A sandbox has no network device of its own. Its traffic goes through a proxy in kumobad, which enforces the sandbox's policy, injects secrets and logs every connection.

## Modes

| Mode | The sandbox can reach |
| --- | --- |
| `open` (default) | The public internet |
| `allowlist` | Only the listed hosts, on ports 80 and 443 or the `:port` given |
| `blocked` | Nothing |

Private and IPv6 addresses are reachable only when the daemon's operator opens them with `KUMOBAD_ALLOW_PRIVATE_HOSTS`. Loopback, link-local, cloud metadata and the host's own addresses never are, whatever the mode. A sandbox cannot reach a server on the host through `localhost`.

## Allowlist entries

```sh
kumoba create --image default --network.mode allowlist --network.hosts pypi.org,files.pythonhosted.org -q
kumoba run --network.mode allowlist --network.hosts '*.github.com,10.20.0.0/16,git.example.com:7999' -- sh -c '...'
```

- `example.com` matches that name, `*.example.com` its subdomains.
- An IP address or CIDR range matches connections to an address. A host name is matched only by a name entry, even when it resolves into a listed range.
- `host:7999` allows that port instead of 80 and 443.
- Write IPv6 entries in brackets: `[2001:db8::7]`, `[2001:db8::/32]:443`. A list that starts with `[` is read as JSON, so pass a lone IPv6 entry as `'["[2001:db8::7]:8443"]'`.

Common sets for package installs:

| Tool | Hosts |
| --- | --- |
| pip | `pypi.org,files.pythonhosted.org` |
| npm | `registry.npmjs.org` |
| git clone from GitHub | `github.com` |

In `allowlist` mode only HTTPS and other tunnelled connections pass: a plain `http://` request gets `405 Method Not Allowed`, so use `https://` URLs. That includes apt, whose Debian sources are `http://`; install system packages while the mode is `open`. When something still fails, `kumoba access-log` shows the host that was `denied`.

## Change the policy of a sandbox

```sh
kumoba update "$id" --network.mode allowlist --network.hosts pypi.org
kumoba update "$id" --network.mode blocked
kumoba update "$id" --network.mode open
```

On a started sandbox the new policy applies without a restart: new connections follow it, and open connections it no longer allows are closed and logged as `revoked`. A common pattern is to install dependencies with the network open, then block it before running untrusted code.

## Secrets

A secret gives code an API credential it can use but never read. The guest gets a placeholder such as `kmb_secret_...` in the environment variables you name; kumobad swaps in the real value only in the headers of HTTPS requests to the secret's hosts. A request to any other host carries only the placeholder.

1. Write the secrets to a file, not the command line:

   ```json
   [{"name":"gh","value":"ghp_...","hosts":["api.github.com"],"envVars":["GITHUB_TOKEN"]}]
   ```

2. Set them on a sandbox whose mode is `open` or `allowlist`:

   ```sh
   kumoba set-secrets "$id" secrets=@secrets.json
   ```

3. Use the variable as a normal token:

   ```sh
   kumoba exec "$id" -- sh -c 'curl -sS -H "Authorization: Bearer $GITHUB_TOKEN" https://api.github.com/user'
   ```

- `set-secrets` replaces the sandbox's whole set; `secrets='[]'` removes them.
- `kumoba delete-secrets --names gh` removes a secret from every sandbox.
- A new network policy must still reach a host of each secret. To narrow the policy and drop the secrets it no longer reaches in one step, add `--drop-unreachable-secrets` to `update`; the answer lists them in `droppedSecrets`.
- A stopped sandbox with secrets cannot switch to `blocked`. Remove its secrets first.
- The placeholder is replaced only in request headers, such as `Authorization`, not in a URL or body. A value must be at least 8 bytes.
- Secrets live in the daemon's memory. After kumobad restarts, run `set-secrets` again.

Never print, log or write a secret's value into the sandbox yourself; that defeats the placeholder. https://kumoba.dev/secrets explains the guarantees and limits.

## Access log

```sh
kumoba access-log
kumoba access-log --json | jq '.entries[] | select(.decision == "denied") | .host'
```

Each entry has the sandbox and its labels, the host and port, the `decision` (`allowed`, `denied`, `failed` or `revoked`) and the bytes each way. By default it covers the last two hours; `--since-ms` and `--until-ms`, in epoch milliseconds, choose another window, and passing `nextCursor` as `--cursor` reads the next page.
