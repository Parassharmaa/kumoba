#!/usr/bin/env bash
(
  set -eu
  kumoba run --image default --network.mode blocked -- python3 -c 'print(6 * 7)'
  kumoba capacity
)
