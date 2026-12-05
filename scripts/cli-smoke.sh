#!/usr/bin/env bash
# Called by scripts/smoke-daemon.sh with the Rust CLI and by scripts/ci-sdk.sh with the npm
# CLI, against a running kumobad that KUMOBA_URL and KUMOBA_TOKEN point at. Both CLIs build
# their commands from the daemon's catalog and must behave the same on a real VM.
#   scripts/cli-smoke.sh <cli command...>      e.g. scripts/cli-smoke.sh .local/bin/kumoba
set -euo pipefail
cli=("$@")
image=${KUMOBA_SMOKE_IMAGE:-test}
scratch=$(mktemp -d "${TMPDIR:-/tmp}/kumoba-cli.XXXXXX")
id=""
trap '[[ -n "$id" ]] && "${cli[@]}" delete "$id" >/dev/null 2>&1; rm -rf "$scratch"' EXIT
check() { if [[ "$2" != "$3" ]]; then printf 'FAIL %s: expected [%s], got [%s]\n' "$1" "$3" "$2" >&2; exit 1; fi; printf 'ok   cli %s\n' "$1"; }
status() { set +e; "$@" > "$scratch/out" 2> "$scratch/err"; local code=$?; set -e; echo "$code"; }

skill=$(dirname "$0")/../skills/kumoba
check skill "$("${cli[@]}" skill | cmp -s - "$skill/SKILL.md" && echo same)" same
check skill-reference "$("${cli[@]}" skill network | cmp -s - "$skill/references/network.md" && echo same)" same
check catalog "$("${cli[@]}" commands | grep -c '^exec ')" 1
id=$("${cli[@]}" create --image "$image" --memory-mib 512 -q)
check create "$("${cli[@]}" get "$id" --json | grep -c '"state":"stopped"')" 1
"${cli[@]}" start "$id" -q > /dev/null
check exec-exit "$(status "${cli[@]}" exec "$id" --user kumoba -- sh -c 'echo out; echo err >&2; exit 7')" 7
check exec-stdout "$(cat "$scratch/out")" out
check exec-stderr "$(cat "$scratch/err")" err
check exec-env "$("${cli[@]}" exec "$id" env=GREETING=hi -- sh -c 'echo $GREETING')" hi
printf 'payload' | "${cli[@]}" write-file "$id" --path /tmp/cli.txt > /dev/null
check file-roundtrip "$("${cli[@]}" read-file "$id" path=/tmp/cli.txt)" payload
check list-files "$("${cli[@]}" list-files "$id" --path /tmp --json | grep -c '"cli.txt"')" 1
printf 'nested' | "${cli[@]}" write-file "$id" --path /home/kumoba/cli/a/b.txt --user kumoba > /dev/null
check write-parents "$("${cli[@]}" exec "$id" -- stat -c %U:%a /home/kumoba/cli /home/kumoba/cli/a | tr '\n' ' ')" "kumoba:755 kumoba:755 "
"${cli[@]}" exec "$id" -- sh -c 'for n in $(seq 1 40); do echo "g$n:x:$((4600 + n)):kumoba"; done >> /etc/group && mkdir /shared && echo secret > /shared/secret.txt && chown root:4640 /shared /shared/secret.txt && chmod 770 /shared && chmod 640 /shared/secret.txt' > /dev/null
check exec-group "$("${cli[@]}" exec "$id" --user kumoba -- cat /shared/secret.txt)" secret
printf 'team' | "${cli[@]}" write-file "$id" --path /shared/team/a.txt --user kumoba > /dev/null
check write-group "$("${cli[@]}" read-file "$id" path=/shared/team/a.txt user=kumoba)" team
check read-group "$("${cli[@]}" read-file "$id" path=/shared/secret.txt user=kumoba)" secret
check list-group "$("${cli[@]}" list-files "$id" --path /shared --user kumoba --json | grep -c '"secret.txt"')" 1
check write-group-refused "$(status "${cli[@]}" write-file "$id" --path /shared/b.txt --user nobody content=no)" 1
check read-group-refused "$(status "${cli[@]}" read-file "$id" path=/shared/secret.txt user=nobody)" 1
check list-group-refused "$(status "${cli[@]}" list-files "$id" --path /shared --user nobody)" 1
marker="cli-smoke-$$"
check run "$("${cli[@]}" run --image "$image" --labels "smoke=$marker" -- echo one-shot)" one-shot
check run-cleans-up "$("${cli[@]}" list --label "smoke:$marker" -q | wc -l | tr -d ' ')" 0
check usage-error "$(status "${cli[@]}" exec)" 2
check daemon-error "$(status "${cli[@]}" get no-such-sandbox)" 1
check no-desktop "$(status "${cli[@]}" screenshot "$id")" 1
check no-desktop-hint "$(grep -c 'kumoba create --image default' "$scratch/err")" 1
check unreachable "$(KUMOBA_URL=unix:///nonexistent/kumobad.sock status "${cli[@]}" images)" 3
check shell-pipe "$(printf 'echo shell-ok\nexit 3\n' | "${cli[@]}" shell "$id" 2>&1 | grep -c '^shell-ok')" 1
check shell-status "$(set +e; printf 'exit 3\n' | "${cli[@]}" shell "$id" > /dev/null 2>&1; echo $?)" 3
python3 "$(dirname "$0")/shell-pty-test.py" "$id" "${cli[@]}"
piped=0
for _ in $(seq 20); do
  (set -o pipefail; "${cli[@]}" | head -1 > /dev/null) || piped=$((piped + 1))
done
check piped-help "$piped" 0
check piped-exec "$(set +e; set -o pipefail; "${cli[@]}" exec "$id" -- sh -c 'yes | head -100000' | head -1 > /dev/null; echo $?)" 141
check delete "$("${cli[@]}" delete "$id" --json)" '{"deleted":true}'
id=""
python3 -I "$(dirname "$0")/mcp-smoke.py" "${cli[@]}"
echo CLI_SMOKE_PASS
