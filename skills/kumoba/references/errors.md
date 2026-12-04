# Recover from errors

Every failure has a stable `code`, sometimes a `reason`, and a hint naming the next command, with the sandbox id filled in. Pass `--json` to get them as one object on stderr:

```sh
kumoba get sbx-404 --json
```

```json
{"error":{"code":"not_found","reason":"sandbox_not_found","message":"sandbox sbx-404 not found","hint":"`kumoba list` shows the sandboxes on this daemon","status":404}}
```

Branch on `code` and `reason`, not on the message text. `kumoba help errors` lists every code for the installed version. Most hints can be run as they are; the cases below need judgement.

## The command itself failed

`run` and `exec` exit with the guest command's own status, so a failing test exits non-zero without any `kumoba:` line. Read the command's stderr, not a kumoba error. Exit 124 means the command ran past `--timeout-ms` and was killed.

`guest_error` means the guest refused a file operation or the image lacks what the call needs: a missing path, a missing user, a desktop on an image without one. The message is the guest's own.

## The sandbox is in the wrong state

| Code (reason) | Do this |
| --- | --- |
| `conflict` (`not_started`) | `kumoba start <id>`, then retry |
| `conflict` (`busy`) | Another call holds the disk, such as a start, stop or export. Retry shortly; `kumoba get <id>` shows `activeOperations` |
| `conflict` | `kumoba get <id>` shows its `state` |
| `not_found` (`sandbox_not_found`) | The id is wrong or the sandbox was deleted, perhaps by its `--auto-delete-minutes`. `kumoba list` shows what exists, and `kumoba events` what happened |

## The host is full

| Code | Do this |
| --- | --- |
| `capacity` | Every running slot is in use. Retry after the `Retry-After` seconds, or pass `--wait-ms 60000` to `run` (or to `create --start`) to wait for a slot. Stop sandboxes you no longer need. `kumoba capacity` shows the slots |
| `exceeds_host_memory` | Ask for less with `--memory-mib` |
| `disk_full` | Delete sandboxes you created and no longer need. `kumoba prune-stopped --older-than-ms 0 --dry-run` lists stopped ones; ask the user before deleting sandboxes that are not yours |
| `draining` | The operator stopped this host from creating sandboxes on purpose. Do not undrain it; tell the user |

## The outcome is unknown

`reason` `outcome_unknown` (with `protocol`, `internal` or `host_unavailable`) means kumobad took the request and then the connection or the worker broke, so the call may or may not have taken effect. Check before you repeat it: `kumoba get <id>` for a lifecycle call, `kumoba list-files` or `kumoba read-file` for a write, and the command's own side effects for an `exec`. `host_unavailable` with `may_exist` means a fleet may have created the sandbox: look for it by label with `kumoba list --label key:value` before creating another.

## The CLI cannot reach the daemon

| Code | Do this |
| --- | --- |
| `unreachable` (exit 3) | No daemon at `KUMOBA_URL`. Start `kumobad`, or point `KUMOBA_URL` at a running one |
| `config_invalid` (`no_token`, exit 3) | Start `kumobad` once so it writes its token file |
| `config_invalid` (exit 2) | Fix the setting the message names |
| `unauthorized` | The token does not match the daemon's; the hint says where it came from |
| `upgrade_required` | The CLI and daemon versions differ too far; `kumoba version` shows both |

## Usage errors

`usage` (exit 2) means the command line is wrong. The hint names the closest match: an unknown option such as `--memory` suggests `--memory-mib`, and a program given to `exec` without `--` suggests `kumoba exec <id> -- <program> ...`. Fix the command; `kumoba <command> --help` shows every argument. Errors never repeat a value that may hold a credential, so a value shows as `...`.
