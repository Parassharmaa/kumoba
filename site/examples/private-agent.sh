#!/usr/bin/env bash
(
  set -eu
  id=$(kumoba create --image default --network.mode blocked -q)
  trap 'kumoba delete "$id" >/dev/null' EXIT
  kumoba start "$id" >/dev/null
  kumoba update "$id" --network.mode allowlist --network.hosts api.github.com
  kumoba get "$id" --json
)
