# Arguments, output and connection

Every `kumoba` command reads its arguments the same way, checked against the command's schema. `kumoba <command> --help` shows one command's arguments, and `kumoba commands --json` prints every command's JSON Schema.

## Arguments

```sh
kumoba exec "$id" --timeout-ms 5000 -- python3 -c 'print(1)'    # positional, flag, trailing list
kumoba exec "$id" timeoutMs=5000 -- python3 -c 'print(1)'       # key=value works too
kumoba create --image default --memory-mib 2048 --network.mode allowlist --network.hosts pypi.org,files.pythonhosted.org
kumoba create --args '{"image":"default","labels":{"team":"qa"}}'
```

- **Positional values** fill the command's path arguments in order, such as the sandbox id.
- **`--kebab-case value`**, `--kebab-case=value` and `camelCase=value` set any argument. A boolean flag needs no value.
- **Everything after `--`** is the trailing list: the program and its arguments for `run`, `exec` and `shell`. There is no shell unless you run one, as in `sh -c '...'`.
- **Lists** take `a,b`, a repeated flag, or a JSON array.
- **Maps** such as `env` and `labels` take repeated `key=value`: `--env A=1 --env B=2`. A label filter on `list` is `key:value` instead.
- **Nested objects** take dotted names (`--network.mode`) or JSON.
- **`@file`** reads a value from a file and **`@-`** from stdin: `content=@./app.py`, `secrets=@secrets.json`, `env=TOKEN=@token.txt`. Start a value with `@@` for a literal `@`.
- **`--args '{...}'`** passes all arguments as one JSON object, which is the easiest form when you build the call from a schema.

## Output

| Kind | Commands | What you get |
| --- | --- | --- |
| JSON | most | Pretty JSON on a terminal, one line when piped or with `--json` |
| Stream | `run`, `exec` | The guest's stdout and stderr on yours, as they arrive |
| Terminal | `shell` | An interactive terminal, until the shell exits |
| Bytes | `read-file` | The file on stdout, or into `-o FILE` |

- `-q` prints only the ids, one per line. It says on stderr when a `list` was cut short at `--limit` (1000 by default).
- `--json`, `-q`, `-o FILE` and `--open` also work before the command name.
- `--open` opens a returned `url` in the browser, for `desktop` and `expose`.

`kumoba shell "$id"` is an interactive terminal for a person. From a script or an agent, use `exec`: it keeps stdout and stderr apart and does not echo input.

## Timers and labels

- `--labels key=value` on `create` and `run` tags a sandbox; `kumoba list --label key:value` finds it.
- `--auto-stop-minutes N` stops a sandbox after N idle minutes; 0 never stops it. Without it, a sandbox created with the CLI runs until you stop it.
- `--auto-delete-minutes N` deletes a sandbox N minutes after it stops.
- `kumoba update "$id"` changes labels, timers and the network policy of an existing sandbox.

## History

`kumoba events` lists sandboxes being created, started, stopped and deleted, with why each stopped, for 72 hours. Pass the `nextCursor` it prints as `--cursor` to read only what happened since.

## Reach a daemon on another machine

The CLI uses the daemon in `~/.kumoba` unless these are set:

| Variable | Default |
| --- | --- |
| `KUMOBA_URL` | `unix://$KUMOBA_HOME/kumobad.sock`; `https://host:port` reaches a daemon on another machine |
| `KUMOBA_TOKEN` or `KUMOBA_TOKEN_FILE` | `$KUMOBA_HOME/token` |
| `KUMOBA_CA_FILE` | the public CAs; a PEM file to trust a private CA |
| `KUMOBA_CERT_FILE` and `KUMOBA_KEY_FILE` | none; a client certificate for a daemon that requires one |
| `KUMOBA_HOME` | `~/.kumoba` |

Links from `desktop` and `expose` point at the daemon's preview listener, so on a remote daemon open them through a forwarded port or the daemon's public preview URL. See https://kumoba.dev/guide/remote-daemon.
