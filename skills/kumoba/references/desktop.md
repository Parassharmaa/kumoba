# Drive the desktop

The `default` image runs an xfce desktop, at 1024x768 unless `kumoba desktop` got `--width` and `--height`, with Chromium, a terminal and a file manager. You see it through `screenshot` and `ui-tree`, and act with `click`, `type`, `key` and the other input commands. Each is one shell command, and `kumoba <command> --help` shows its arguments.

Run `kumoba dashboard --open` to see active watch-capable desktops on one daemon. To share a grid, use `kumoba dashboard --watch-only --json`. Its `url` shows all eligible desktops, including new ones, until expiry.

## Start

```sh
id=$(kumoba create --image default --labels task=browse --auto-stop-minutes 30 --start -q)
export KUMOBA_SANDBOX="$id"
kumoba desktop --user kumoba
```

- `KUMOBA_SANDBOX` lets the desktop commands, `exec`, `shell`, `read-file`, `write-file`, `list-files` and `get` leave the id out. Without it, the id comes first: `kumoba click "$id" 300 200`. It never applies to `create`, `start`, `stop`, `delete`, `update` or `export`.
- `desktop` returns once the screen has drawn, with `"painted": true`. After 20 s it returns anyway, with `"painted": false` and a `warning`; take a screenshot to see what is there.
- Before `kumoba desktop`, the other desktop commands fail with `conflict` and a hint to run it.
- The commands act as the user who started the desktop, so pass `--user kumoba` to `desktop`.

## Commands

| Command | Example | What it does |
| --- | --- | --- |
| `screenshot` | `kumoba screenshot --settle` | Saves a PNG and prints `<path> <width>x<height>`; open that path exactly as printed (`~/.kumoba/screenshots` is only the default folder). `--settle` waits up to 3 s for the screen to stop changing. `-o FILE` picks the file, `-o -` writes the PNG to stdout, `--json` prints `path`, `width`, `height` and `bytes` |
| `ui-tree` | `kumoba ui-tree` | One line per visible named element, indented by nesting: `push button "Send" at 812,440`. `--limit` (default 200) and `--max-depth` bound it, and `--json` adds each element's `bounds` |
| `click` | `kumoba click 812 440` | Clicks at a point. `--button right` or `middle`, `--double` for a double-click |
| `hover` | `kumoba hover 812 440` | Moves the pointer without clicking |
| `drag` | `kumoba drag 100 200 400 200` | Presses at the first point, moves to the second and releases |
| `scroll` | `kumoba scroll 500 400 down --amount 5` | Turns the wheel `up` or `down` at a point, 3 steps unless `--amount` says otherwise |
| `type` | `kumoba type "hello world"` | Types at the focused field, up to 10000 characters. A newline presses Return |
| `key` | `kumoba key ctrl+l` | Presses a key such as `Return`, `Tab`, `Escape` or `F5`, or keys joined with `+`. `Enter`, `ArrowLeft`, `PageUp` and the other common names work in any case, and `ctrl+A` is `ctrl+a` |

Coordinates are pixels from the top left of the screen, the same as in the screenshot.

## Work reliably

- **Look before and after each action.** Take a screenshot with `--settle`, act, then take another to check what changed. Read the PNG with your image tool.
- **Click points from `ui-tree`.** Its `X,Y` is the center of the element, which beats estimating from pixels. It also lists elements outside the screen, such as a link below the fold: a point past the screen's edge needs a `scroll` first. An app shows up in it only when it talks to the session's accessibility bus; Chromium and the desktop's own apps do.
- **Focus, then type.** Click the field first. A browser's address bar takes `kumoba key ctrl+l`.
- **Quote the text.** Text that starts with `-`, or looks like `name=value`, goes as `--text=...`, as in `kumoba type --text=user=alice`. A leading `@` is written `@@`, since `@file` reads a file.
- **Give each value once.** Passing `--text` or any other single value twice is a usage error, and an extra positional value is read as the sandbox id.
- **Use commands for setup.** Start programs, write files and install packages with `exec`, not by typing into a terminal on the desktop. To open a page:

  ```sh
  kumoba exec --user kumoba -- kumoba-browse https://example.com
  ```

  `kumoba-browse` starts Chromium inside the desktop session and returns, so it must run as the desktop's user; otherwise it exits 1 and says which command to run. The dock's browser icon works too. Either way `ui-tree` lists Chromium's address bar, buttons and the page's links. A plain `exec` of another graphical program needs `DISPLAY=:0` and `setsid`, as in `kumoba exec --user kumoba env=DISPLAY=:0 -- sh -c 'setsid xfce4-terminal > /dev/null 2>&1 &'`.
- **Limit the network** as for any sandbox: a browsing task with `--network.mode allowlist` reaches only the listed hosts. See `references/network.md`.

## Let the user watch

```sh
kumoba desktop --user kumoba --open
kumoba desktop --user kumoba --json | jq -r .watchUrl
```

`url` is the live view with keyboard and mouse, and `watchUrl` a link that can only watch. Both expire after `--ttl-seconds`, an hour at most; run `desktop` again for new links. They point at the daemon's preview listener, `127.0.0.1:7789` by default, so a person on another machine needs that port forwarded or the daemon's public preview URL.

A macOS sandbox has the live view but none of the input commands.

## Check the screen before sending input

With `KUMOBA_SANDBOX` set and the desktop running, read the latest `stateId` from `screenshot --json` or `ui-tree --json`. Pass it to an input command such as `kumoba click 300 200 --state-id "$state"`. To send several inputs after one check, use a JSON array. This example uses jq.

```sh
state=$(kumoba screenshot --settle --json | jq -er .stateId)
kumoba actions '[{"kind":"key","key":"Tab"},{"kind":"key","key":"Return"}]' --state-id "$state"
```

Only the latest observation works, for up to 30 seconds and one input request. On `stale_state`, look again before deciding what to do. A batch stops on the first failure. Check `executed` against `total` before continuing. In MCP, pass `stateId` alongside the `actions` array. In TypeScript, use `desktop.uiTree()` or `desktop.screenshotWithState()` to get a token.

```ts
const { stateId } = await sandbox.desktop.uiTree();
const result = await sandbox.desktop.actions(
  [{ kind: "key", key: "Tab" }, { kind: "key", key: "Return" }],
  { stateId }
);
if (result.error) console.log(result.executed, result.error.message);
```

## Chromium

After launching with `kumoba-browse`, run `kumoba browser tabs`, then `kumoba browser snapshot`. Use the latest one-based indexes with `kumoba browser click 1` or `kumoba browser type 2 hello --clear`. Refresh after the page changes. Add `--tab-id ID` to target a specific page. Use `kumoba browser navigate https://example.com` to wait for load. If CDP is unavailable on an older image, use the desktop actions above.
