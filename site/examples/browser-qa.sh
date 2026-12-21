#!/usr/bin/env bash
(
  set -eu
  id=$(kumoba create --image default --cpu 2 --memory-mib 2048 \
    --network.mode blocked -q)
  trap 'kumoba delete "$id" >/dev/null' EXIT
  export KUMOBA_SANDBOX="$id"
  kumoba start "$id" >/dev/null
  kumoba desktop --user kumoba >/dev/null

  kumoba write-file --path /tmp/order.html <<'HTML'
<input id="order" aria-label="Order ID">
<button id="lookup">Look up</button>
<output tabindex="0" id="result">WAITING</output>
<script>
document.querySelector("#lookup").onclick = () => {
  const id = document.querySelector("#order").value.trim();
  document.querySelector("#result").textContent =
    !id ? "REQUIRED" : id === "QA-42" ? "READY" : "UNKNOWN";
};
</script>
HTML
  kumoba exec --user kumoba -- kumoba-browse file:///tmp/order.html

  result() {
    kumoba browser snapshot --json | python3 -c '
import json, sys
print(next(e["text"] for e in json.load(sys.stdin)["elements"]
           if e["tag"] == "output"))'
  }

  for _ in {1..30}; do
    if [ "$(result 2>/dev/null)" = WAITING ]; then break; fi
    sleep 1
  done
  test "$(result)" = WAITING
  check() {
    kumoba browser click --selector '#lookup' >/dev/null
    actual=$(result)
    printf 'Expected %s, got %s\n' "$1" "$actual"
    if [ "$actual" != "$1" ]; then
      kumoba screenshot --settle >&2 || true
      exit 1
    fi
  }
  check REQUIRED
  kumoba browser type --selector '#order' --text QA-42 --clear >/dev/null
  check READY
  kumoba browser type --selector '#order' --text QA-00 --clear >/dev/null
  check UNKNOWN
)
