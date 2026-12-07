---
name: kumoba
description: Runs code, tests and servers in kumoba sandboxes, real VMs with their own kernel that boot in under a second through the `kumoba` CLI. Use it to run untrusted or generated code safely, test a change on a clean machine, install packages without touching the host, give an agent its own isolated sandbox, limit network access to an allowlist, let code call an API with a secret it never sees, or see and drive a Linux desktop with Chromium (screenshots, clicks, typing, an accessibility tree) to browse and use apps while a person watches live.
---

# kumoba

kumoba runs sandboxes: each one is a hardware-isolated VM that boots in about half a second. The `kumoba` CLI talks to a `kumobad` daemon on this machine or on another one. Use a sandbox whenever code should not run on the host: code you or the user did not write, a package install, a test that needs a clean machine, a server, a browser.

The CLI builds its commands from the daemon, so the daemon is the source of truth for every flag:

```sh
kumoba commands               # every command with a one-line summary
kumoba exec --help            # one command: arguments, types, defaults
kumoba commands --json        # every command's JSON Schema
kumoba skill                  # this guide, for the installed CLI version
```

When this guide and `kumoba <command> --help` disagree, trust the help. A CLI older than this guide may have no `skill` command; its `kumoba commands` list is still right.

## Check the daemon first

```sh
kumoba version
```

It prints `kumoba <version>` and, when the daemon answers, `kumobad <version>`. With no `kumobad` line, run `kumoba images`: it fails with exit 3 and a hint.

- `unreachable`: nothing listens at `KUMOBA_URL` (default `~/.kumoba/kumobad.sock`). If kumoba is installed (`~/.kumoba/bin/kumobad` exists), start the daemon in the background with `nohup ~/.kumoba/bin/kumobad > ~/.kumoba/kumobad.log 2>&1 &` and wait until `kumoba version` shows it. If kumoba is not installed, ask the user before installing it: `curl -fsSL https://kumoba.dev/install.sh | bash`.
- `config_invalid` with `no_token`: the daemon never ran, so it never wrote its token. Start it once.
- A daemon on another machine needs `KUMOBA_URL=https://host:port` and a token. See `references/arguments.md` (`kumoba skill arguments`).

## Run code once

`kumoba run` boots a fresh sandbox, runs one command, streams its output and deletes the sandbox. Use it when you want an answer, not a machine.

```sh
kumoba run -- python3 -c 'import sys; print(sys.version)'
kumoba run -- sh -c 'cd /tmp && echo hi > a && cat a'
```

- Everything after `--` is the program and its arguments, run without a shell. Use `sh -c '...'` for pipes, `&&`, redirects and `$VARS`.
- The exit status is the command's own, 124 when it timed out. Branch on it.
- `--timeout-ms 30000`, `--cpu 1` and `--memory-mib 1024` bound the run.
- `--network.mode blocked` gives untrusted code no network at all.
- The `default` image is Debian with Python, Node, Chromium and a desktop; `kumoba images` lists the images this daemon has.

A run leaves nothing behind, even when it fails, times out or is interrupted.

## Work in a sandbox that stays

Create a sandbox when you need state between commands: installed packages, files, a running server.

1. Create and start it, with a label that says what it is for and an idle timer:

   ```sh
   id=$(kumoba create --image default --labels task=fix-tests --auto-stop-minutes 30 --start -q)
   ```

   `-q` prints only the id. Without `--start` a new sandbox stays stopped, and `kumoba start "$id"` boots it.

2. Run commands. Each `exec` streams stdout and stderr apart and exits with the command's status:

   ```sh
   kumoba exec "$id" -- pip install requests
   kumoba exec "$id" --cwd /workspace --env DEBUG=1 -- python3 app.py
   kumoba exec "$id" --user kumoba -- whoami
   ```

   Commands run as root unless you pass `--user`. The `default` image has a `kumoba` user, which owns the desktop and `/workspace`.

3. Move files in and out:

   ```sh
   kumoba write-file "$id" --path /workspace/app.py content=@./app.py
   printf 'print(6*7)\n' | kumoba write-file "$id" --path /workspace/hi.py
   kumoba list-files "$id" --path /workspace
   kumoba read-file "$id" --path /workspace/out.txt
   kumoba read-file "$id" --path /workspace/out.png -o out.png
   ```

   `content=@file` reads a local file, and without it `write-file` reads stdin. Paths inside the guest are absolute, and missing parent directories are created. For a whole project, pack it: `tar czf - . | kumoba write-file "$id" --path /workspace/src.tgz`, then `kumoba exec "$id" --cwd /workspace -- tar xzf src.tgz`.

4. Stop or delete it when you are done:

   ```sh
   kumoba stop "$id"      # the VM shuts down, the disk stays
   kumoba start "$id"     # boots again with the same disk
   kumoba delete "$id"    # removes the sandbox and its disk
   ```

Find a sandbox again by its label. A filter is written `key:value`, not `key=value` as on create:

```sh
kumoba list --label task:fix-tests -q
kumoba get "$id"
```

### Keep a server running

`exec` stops every process the command started when the command ends. Start a server with `setsid` so it outlives the call, then give the user a link to it:

```sh
kumoba exec "$id" --user kumoba -- sh -c 'cd /workspace && setsid python3 -m http.server 8000 > /tmp/server.log 2>&1 < /dev/null &'
kumoba expose "$id" --port 8000 --ttl-seconds 600
```

`expose` prints a signed `url` that lasts `--ttl-seconds`, up to an hour. `--open` opens it in your browser.

## Control the network

A sandbox reaches the public internet by default. Its traffic goes through kumobad's proxy, which enforces a policy and logs every connection.

```sh
kumoba run --network.mode blocked -- python3 untrusted.py
kumoba create --image default --network.mode allowlist --network.hosts pypi.org,files.pythonhosted.org -q
kumoba update "$id" --network.mode allowlist --network.hosts api.github.com
kumoba access-log
```

- `open` reaches the internet, `allowlist` only the listed hosts, `blocked` nothing. In `allowlist` mode use `https://` URLs: a plain `http://` request gets `405 Method Not Allowed`.
- An entry can be `*.example.com`, an address, a CIDR range or `host:port`.
- `update` applies to a started sandbox at once and closes connections the new policy no longer allows.
- `access-log` shows each connection as `allowed`, `denied` or `failed`. When a download fails in an allowlisted sandbox, read it to see which host to add.

Private addresses are reachable only when the daemon's operator opens them, and loopback and cloud metadata never are. Details are in `references/network.md` (`kumoba skill network`).

## Give code a secret it never sees

A secret puts a placeholder in an environment variable. kumobad swaps in the real value only in the headers of HTTPS requests to the hosts you name, so code in the sandbox can call the API but cannot read or leak the credential:

```sh
kumoba set-secrets "$id" secrets=@secrets.json
kumoba exec "$id" -- sh -c 'curl -sS -H "Authorization: Bearer $GITHUB_TOKEN" https://api.github.com/user'
```

`secrets.json` holds `[{"name":"gh","value":"...","hosts":["api.github.com"],"envVars":["GITHUB_TOKEN"]}]`. Read the value from a file or stdin (`secrets=@-`), never inline, so it stays out of shell history and logs. `set-secrets` replaces the whole set, and `secrets='[]'` removes them. The sandbox's network mode must be `open` or `allowlist`, and the policy must reach a host of each secret. See `references/network.md`.

## Drive the desktop

The `default` image has an xfce desktop (1024x768 unless `kumoba desktop` gets `--width` and `--height`, up to 4096x4096) with Chromium. You can see it and use it with one CLI command per step, while the user watches live in their browser.

1. Tell the CLI which sandbox to use, and start the desktop:

   ```sh
   export KUMOBA_SANDBOX="$id"
   kumoba desktop --user kumoba
   ```

   With `KUMOBA_SANDBOX` set, the desktop commands, `exec`, `shell`, `read-file`, `write-file`, `list-files` and `get` take that sandbox when you leave the id out. If your shell does not keep variables between commands, put the id first instead: `kumoba click "$id" 300 200`.

   `desktop` returns once the screen has drawn, with `"painted": true`; after 20 s it returns anyway, with `"painted": false` and a `warning`. Its `url` is the live view for the user (`--open` opens it) and `watchUrl` a link that can only watch. Both expire after an hour.

2. Look, act, then look again:

   ```sh
   kumoba screenshot --settle
   kumoba ui-tree
   kumoba click 536 744
   kumoba scroll 512 400 down --amount 5
   kumoba type "hello world"
   kumoba key Return
   ```

   - `screenshot` saves a PNG and prints its path and size. Open the path exactly as printed rather than constructing it; `~/.kumoba/screenshots` is only the default folder. `--settle` waits up to 3 s for the screen to stop changing.
   - `ui-tree` lists visible buttons, fields and windows as `role "name" at X,Y`. Click those points rather than guessing from the image. It also lists elements below the fold; a point past the screen's edge needs a `scroll` first.
   - Click a field before you type. Write text that starts with `-` or looks like `name=value` as `--text=...`, and a leading `@` as `@@`.

3. To open a web page, start Chromium from a command instead of clicking through menus:

   ```sh
   kumoba exec --user kumoba -- kumoba-browse https://example.com
   ```

   `kumoba-browse` opens Chromium inside the desktop session and returns. The browser icon in the dock works too. Either way `ui-tree` lists Chromium's address bar, buttons and the page's links. An image without `kumoba-browse` is older than this guide; create the sandbox from a newer `default` image.

`hover`, `drag` and `scroll` cover the rest of the mouse, and `references/desktop.md` (`kumoba skill desktop`) lists every command. Shell work is faster with `exec` than by typing into a terminal on the desktop. A macOS sandbox has the live view, but not these commands.

## Read errors and follow the hint

A failure prints its message with a stable code, and a `hint:` line with the next command to run:

```text
$ kumoba exec sbx-1 -- ls
kumoba: sandbox sbx-1 is not started [conflict]
hint: start it with `kumoba start sbx-1`
```

With `--json` anywhere before `--`, the error is one JSON object on stderr instead, so you can branch on `code` and `reason` and run the hint:

```json
{"error":{"code":"conflict","reason":"not_started","message":"sandbox sbx-1 is not started","hint":"start it with `kumoba start sbx-1`","status":409}}
```

| Exit | Meaning |
| --- | --- |
| The command's own | `run` and `exec` pass the guest command's status through, 124 on timeout |
| 1 | kumobad refused the request: unknown sandbox, wrong state, bad value, full host |
| 2 | Usage error: unknown command or option, missing argument. The hint names the closest match |
| 3 | kumobad is unreachable, has no token yet, or is too old for this CLI |

A usage error suggests the fix, such as `did you mean --memory-mib?` or `` did you mean `kumoba exec sbx-1 -- ls ...`? `` when the `--` is missing. `kumoba help errors` lists every code with what to do next, and `references/errors.md` (`kumoba skill errors`) covers the ones that need care, such as `capacity` and `outcome_unknown`.

## Clean up

The daemon may be shared with the user and other agents.

- Label every sandbox you create, and delete only the ids you created: `kumoba delete "$id"`. Never delete by listing everything.
- Prefer `kumoba run` for one-off work, since it deletes its sandbox itself.
- Pass `--auto-stop-minutes` on create so a forgotten sandbox stops, and `--auto-delete-minutes 60` to have kumobad delete it an hour after it stops.
- Before you finish, check what is left: `kumoba list --label task:fix-tests -q`.
- A stopped sandbox keeps its disk. On `disk_full`, `kumoba prune-stopped --older-than-ms 0 --dry-run` lists stopped sandboxes; ask the user before pruning ones you did not create.

## References

- `references/arguments.md` (`kumoba skill arguments`): argument syntax, `@file` values, output formats, and reaching a daemon on another machine.
- `references/network.md` (`kumoba skill network`): allowlist entries, changing the policy of a started sandbox, secrets and the access log.
- `references/desktop.md` (`kumoba skill desktop`): every desktop command, and how to look and act reliably.
- `references/errors.md` (`kumoba skill errors`): recovering from the error codes that need care.
- [kumoba.dev](https://kumoba.dev) has every guide; each page is also served as Markdown at its URL plus `.md`.
