#!/usr/bin/env bash
set -euo pipefail
cli=("$@")
scratch=$(mktemp -d "${TMPDIR:-/tmp}/kumoba-desktop.XXXXXX")
id=""
trap '[[ -n "$id" ]] && "${cli[@]}" delete "$id" >/dev/null 2>&1; rm -rf "$scratch"' EXIT
check() { if [[ "$2" != *"$3"* ]]; then printf 'FAIL %s: expected [%s] in [%s]\n' "$1" "$3" "$2" >&2; exit 1; fi; printf 'ok   desktop %s\n' "$1"; }
exact() { if [[ "$2" != "$3" ]]; then printf 'FAIL %s: expected [%s], got [%s]\n' "$1" "$3" "$2" >&2; exit 1; fi; printf 'ok   desktop %s\n' "$1"; }
status() { set +e; "$@" > "$scratch/out" 2> "$scratch/err"; local code=$?; set -e; echo "$code"; }
png() { python3 -c 'import struct,sys; d=open(sys.argv[1],"rb").read(24); print("%dx%d" % struct.unpack(">II", d[16:24]) if d[:8]==b"\x89PNG\r\n\x1a\n" else "not-png")' "$1"; }
until_ok() {
  local what=$1; shift
  for _ in $(seq 60); do "$@" > /dev/null 2>&1 && return 0; sleep 0.5; done
  printf 'FAIL %s: timed out\n' "$what" >&2; exit 1
}
typed() { [[ "$("${cli[@]}" exec "$id" -- cat /tmp/desktop-smoke.txt 2>/dev/null)" == "$marker" ]]; }
homed() { [[ "$("${cli[@]}" exec "$id" -- cat /tmp/desktop-smoke-home.txt 2>/dev/null)" == "$marker" ]]; }
arrowed() { [[ "$("${cli[@]}" exec "$id" -- cat /tmp/desktop-smoke-arrow12 2>/dev/null)" == "$marker" ]]; }
browser_link() { "${cli[@]}" ui-tree --limit 500 2> /dev/null | grep -q 'link "kumoba smoke link"'; }
terminal_centre() {
  "${cli[@]}" ui-tree --json | python3 -c '
import json, sys
for element in json.load(sys.stdin)["elements"]:
    if element["role"] == "frame" and element["name"].startswith("Terminal"):
        print(element["center"]["x"], element["center"]["y"])
        break
else:
    sys.exit(1)'
}

id=$("${cli[@]}" create --image default --cpu 2 --memory-mib 2048 -q)
"${cli[@]}" start "$id" -q > /dev/null
export KUMOBA_SANDBOX=$id
node_version=$(sed -n 's/^ARG NODE_VERSION=//p' "$(dirname "$0")/../images/default/Dockerfile")
exact node-root "$("${cli[@]}" exec "$id" -- node --version)" "v$node_version"
exact node-user "$("${cli[@]}" exec "$id" --user kumoba -- node --version)" "v$node_version"
check npm "$("${cli[@]}" exec "$id" --user kumoba -- npm --version)" .
check npx "$("${cli[@]}" exec "$id" --user kumoba -- npx --version)" .
exact not-started-exit "$(status "${cli[@]}" screenshot)" 1
check not-started-hint "$(cat "$scratch/err")" "kumoba desktop $id"
check painted "$("${cli[@]}" desktop --user kumoba --json)" '"painted":true'
check painted-screen "$("${cli[@]}" screenshot -o "$scratch/first.png")" "1024x768"
"${cli[@]}" exec "$id" --user kumoba env=DISPLAY=:0 -- sh -c 'setsid xfce4-terminal > /dev/null 2>&1 &'
until_ok ui-tree terminal_centre
read -r x y < <(terminal_centre)
check click "$("${cli[@]}" click "$x" "$y" --json)" "\"x\":$x"
marker="typed-by-desktop-smoke-$$"
check type "$("${cli[@]}" type "echo $marker > /tmp/desktop-smoke.txt" --json)" '"typed":'
check key "$("${cli[@]}" key Return --json)" '"key":"Return"'
until_ok typed-command typed
check typed-effect "$("${cli[@]}" exec "$id" -- cat /tmp/desktop-smoke.txt)" "$marker"
"${cli[@]}" type "cho $marker > /tmp/desktop-smoke-home.txt" > /dev/null
check key-letter-any-case "$("${cli[@]}" key ctrl+A --json)" '"key":"ctrl+A"'
"${cli[@]}" type e > /dev/null
check key-name-any-case "$("${cli[@]}" key ENTER --json)" '"key":"ENTER"'
until_ok key-letter-effect homed
"${cli[@]}" type "echo $marker > /tmp/desktop-smoke-arrowx12" > /dev/null
check key-arrow "$("${cli[@]}" key ArrowLeft --json)" '"key":"ArrowLeft"'
"${cli[@]}" key ARROWLEFT > /dev/null
"${cli[@]}" key BACKSPACE > /dev/null
"${cli[@]}" key Enter > /dev/null
until_ok key-arrow-effect arrowed
check hotkey "$("${cli[@]}" key ctrl+shift+t --json)" '"key":"ctrl+shift+t"'
check scroll "$("${cli[@]}" scroll "$x" "$y" up --amount 2 --json)" '"amount":2'
check hover "$("${cli[@]}" hover 10 10 --json)" '"x":10'
check drag "$("${cli[@]}" drag "$x" "$y" "$((x + 40))" "$((y + 20))" --json)" "\"toX\":$((x + 40))"
home="$scratch/home"
saved=$(KUMOBA_HOME="$home" "${cli[@]}" screenshot)
check default-path "$saved" "$home/screenshots/$id-"
exact default-dir-mode "$(python3 -c 'import os,stat,sys; print(oct(stat.S_IMODE(os.lstat(sys.argv[1]).st_mode)))' "$home/screenshots")" 0o700
exact default-file-mode "$(python3 -c 'import os,stat,sys; print(oct(stat.S_IMODE(os.lstat(sys.argv[1]).st_mode)))' "${saved% *}")" 0o600
shown=$("${cli[@]}" screenshot --settle -o "$scratch/shot.png")
check screenshot-line "$shown" "$scratch/shot.png 1024x768"
check screenshot-png "$(png "$scratch/shot.png")" 1024x768
shown=$("${cli[@]}" screenshot "$id" -o "$scratch/again.png" --json)
check screenshot-json-width "$shown" '"width":1024'
check screenshot-json-height "$shown" '"height":768'
check ui-tree-text "$("${cli[@]}" ui-tree)" 'frame "Terminal'
exact browse-as-root-exit "$(status "${cli[@]}" exec "$id" -- kumoba-browse about:blank)" 1
check browse-as-root-hint "$(cat "$scratch/err")" "--user kumoba -- kumoba-browse"
printf '<title>kumoba smoke</title><a href="#">kumoba smoke link</a><input><button onclick="this.remove()">remove me</button>\n' | "${cli[@]}" write-file "$id" --path /tmp/desktop-smoke.html > /dev/null
exact browse "$(status "${cli[@]}" exec "$id" --user kumoba -- kumoba-browse file:///tmp/desktop-smoke.html)" 0
for _ in $(seq 90); do browser_link && break; sleep 1; done
check browser-page-link "$("${cli[@]}" ui-tree --limit 500)" 'link "kumoba smoke link"'
check browser-tabs "$("${cli[@]}" browser tabs --json)" 'desktop-smoke.html'
check browser-snapshot "$("${cli[@]}" browser snapshot --json)" 'remove me'
"${cli[@]}" browser type 2 "$marker" --clear > /dev/null
"${cli[@]}" browser click 3 > /dev/null
exact stale-index "$(status "${cli[@]}" browser click 3)" 1
check browser-field "$("${cli[@]}" browser snapshot --json)" "$marker"
check browser-control "$("${cli[@]}" ui-tree --limit 500)" 'entry "Address and search bar"'
python3 -I "$(dirname "$0")/mcp-smoke.py" --desktop "${cli[@]}"
if [[ "$(uname -s)-$(uname -m)" == Linux-x86_64 ]]; then
  echo "desktop snapshot timings (2048 MiB, 2 vCPUs, browser open, ${cli[0]})"
  timed() { local started; started=$(date +%s%N); "$@"; echo "$(( ($(date +%s%N) - started) / 1000000 ))" > "$scratch/ms"; }
  restore_cycle() {
    # Change a RAM-only value each time to catch a stale private mapping.
    memory_marker="memory-$$-$1"
    "${cli[@]}" exec "$id" --user kumoba -- sh -c "echo $memory_marker > /dev/shm/desktop-memory"
    timed "${cli[@]}" hibernate "$id" > "$scratch/hibernated"
    check "hibernate-$1" "$(cat "$scratch/hibernated")" '"hibernated":true'
    saved=""
    [[ -n "${KUMOBA_SMOKE_STATE:-}" ]] && saved=", saved $(du -sm "$KUMOBA_SMOKE_STATE/runtime/sandboxes/$id/memory" | cut -f1) MiB"
    echo "desktop hibernate $1 took $(cat "$scratch/ms") ms$saved"
    timed "${cli[@]}" resume "$id" > "$scratch/resumed"
    check "resume-$1" "$(cat "$scratch/resumed")" '"state":"started"'
    echo "desktop restore $1 took $(cat "$scratch/ms") ms"
    if [[ "$("${cli[@]}" exec "$id" -- cat /dev/shm/desktop-memory)" != "$memory_marker" && -n "${KUMOBA_SMOKE_STATE:-}" ]]; then
      grep -h restore_failed "$KUMOBA_SMOKE_STATE/../kumobad.log" >&2 || true
      tail -n 60 "$KUMOBA_SMOKE_STATE/runtime/sandboxes/$id/worker-restore.log" >&2 || true
    fi
    exact "resume-memory-$1" "$("${cli[@]}" exec "$id" -- cat /dev/shm/desktop-memory)" "$memory_marker"
  }
  for cycle in 1 2 3 4; do restore_cycle "$cycle"; done
  check resume-browser "$("${cli[@]}" ui-tree --limit 500)" 'link "kumoba smoke link"'
  check resume-browser-field "$("${cli[@]}" browser snapshot --json)" "$marker"
  check resume-screenshot "$("${cli[@]}" screenshot --settle -o "$scratch/resumed.png")" "1024x768"
  check resume-click "$("${cli[@]}" click "$x" "$y" --json)" "\"x\":$x"
  check resume-live-view "$("${cli[@]}" desktop --user kumoba --json)" '"painted":true'
  timed "${cli[@]}" fork "$id" > "$scratch/forked"
  check fork "$(cat "$scratch/forked")" "\"forkedFrom\":\"$id\""
  echo "desktop fork took $(cat "$scratch/ms") ms"
  child=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["sandboxes"][0]["id"])' "$scratch/forked")
  exact fork-memory "$("${cli[@]}" exec "$child" -- cat /dev/shm/desktop-memory)" "$memory_marker"
  "${cli[@]}" exec "$child" --user kumoba -- sh -c 'echo child > /dev/shm/desktop-memory'
  exact fork-child-write "$("${cli[@]}" exec "$child" -- cat /dev/shm/desktop-memory)" child
  exact fork-parent-memory "$("${cli[@]}" exec "$id" -- cat /dev/shm/desktop-memory)" "$memory_marker"
  check fork-browser "$(KUMOBA_SANDBOX=$child "${cli[@]}" ui-tree --limit 500)" 'link "kumoba smoke link"'
  check fork-screenshot "$(KUMOBA_SANDBOX=$child "${cli[@]}" screenshot --settle -o "$scratch/child.png")" "1024x768"
  check fork-live-view "$(KUMOBA_SANDBOX=$child "${cli[@]}" desktop --user kumoba --json)" '"painted":true'
  "${cli[@]}" delete "$child" > /dev/null
fi
exact size-conflict-exit "$(status "${cli[@]}" desktop --user kumoba --width 1920 --height 1080)" 1
check size-conflict "$(cat "$scratch/err")" "running at 1024x768"
exact size-half-exit "$(status "${cli[@]}" desktop --user kumoba --width 1920)" 1
check size-half "$(cat "$scratch/err")" "together"
exact size-range-exit "$(status "${cli[@]}" desktop --user kumoba --width 8192 --height 2160)" 1
check size-range "$(cat "$scratch/err")" "320 to 4096"
"${cli[@]}" stop "$id" > /dev/null
"${cli[@]}" start "$id" > /dev/null
check size-start "$("${cli[@]}" desktop --user kumoba --width 1920 --height 1080 --json)" '"width":1920'
check size-screenshot "$("${cli[@]}" screenshot --settle -o "$scratch/wide.png")" "$scratch/wide.png 1920x1080"
check size-png "$(png "$scratch/wide.png")" 1920x1080
check size-click "$("${cli[@]}" click 1900 1060 --json)" '"x":1900'
check size-pointer "$("${cli[@]}" exec "$id" --user kumoba env=DISPLAY=:0 -- xdotool getmouselocation)" "x:1900 y:1060"
check size-same-again "$("${cli[@]}" desktop --user kumoba --width 1920 --height 1080 --json)" '"height":1080'
"${cli[@]}" stop "$id" > /dev/null
"${cli[@]}" start "$id" > /dev/null
check large-start "$("${cli[@]}" desktop --user kumoba --width 2560 --height 1600 --json)" '"width":2560'
cat > "$scratch/grain.html" <<'HTML'
<title>grain</title><style>html,body{margin:0;overflow:hidden}canvas{display:block}</style><canvas id="c"></canvas>
<script>
function paint() {
  const c = document.getElementById("c");
  c.width = innerWidth;
  c.height = innerHeight;
  const context = c.getContext("2d");
  const image = context.createImageData(c.width, c.height);
  for (let i = 0; i < image.data.length; i += 4) {
    const p = i / 4;
    image.data[i] = (200 * (p % c.width)) / c.width + Math.random() * 50;
    image.data[i + 1] = (200 * Math.floor(p / c.width)) / c.height + Math.random() * 50;
    image.data[i + 2] = 120 + Math.random() * 50;
    image.data[i + 3] = 255;
  }
  context.putImageData(image, 0, 0);
}
paint();
addEventListener("resize", paint);
</script>
HTML
"${cli[@]}" write-file "$id" --path /tmp/grain.html < "$scratch/grain.html" > /dev/null
exact large-browse "$(status "${cli[@]}" exec "$id" --user kumoba -- kumoba-browse --kiosk file:///tmp/grain.html)" 0
grainy() { "${cli[@]}" screenshot --settle -o "$scratch/large.png" > /dev/null && (( $(wc -c < "$scratch/large.png") > 3145728 )); }
until_ok large-png-over-limit grainy
check large-png "$(png "$scratch/large.png")" 2560x1600
printf 'large png is %s bytes\n' "$(wc -c < "$scratch/large.png")"
check large-cli-jpeg "$("${cli[@]}" screenshot --format jpeg --quality 60 -o "$scratch/large.jpg" --json)" '"format":"jpeg"'
check large-cli-jpeg-size "$("${cli[@]}" screenshot --format jpeg -o "$scratch/large.jpg")" "2560x1600"
python3 -I "$(dirname "$0")/mcp-smoke.py" --large "${cli[@]}"
for extreme in 4096x4096 320x240; do
  width=${extreme%x*}
  height=${extreme#*x}
  "${cli[@]}" stop "$id" > /dev/null
  "${cli[@]}" start "$id" > /dev/null
  check "extreme-$extreme-start" "$("${cli[@]}" desktop --user kumoba --width "$width" --height "$height" --json)" "\"width\":$width"
  check "extreme-$extreme-screenshot" "$("${cli[@]}" screenshot --settle -o "$scratch/extreme.png")" "$scratch/extreme.png $extreme"
  check "extreme-$extreme-png" "$(png "$scratch/extreme.png")" "$extreme"
  "${cli[@]}" click $((width - 5)) $((height - 5)) > /dev/null
  check "extreme-$extreme-pointer" "$("${cli[@]}" exec "$id" --user kumoba env=DISPLAY=:0 -- xdotool getmouselocation)" "x:$((width - 5)) y:$((height - 5))"
done
"${cli[@]}" delete "$id" > /dev/null
id=""
echo DESKTOP_SMOKE_PASS
