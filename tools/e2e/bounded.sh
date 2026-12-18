# shellcheck shell=bash
# Sourced by cli-e2e.sh (and crates/lbx/tests/sync.rs): every lbx call bounded by `timeout`.

# Write an executable at $2 that runs $1 under `timeout -k 5 300`.
bounded_wrapper() {
  printf '#!/bin/sh\nexec timeout -k 5 300 "%s" "$@"\n' "$(cd "$(dirname "$1")" && pwd)/$(basename "$1")" >"$2"
  chmod +x "$2"
}

# Send signal $2 to the command a wrapper started as background job $1, so the job's status is
# the command's own. Signalling `timeout` itself is not the same: uutils timeout (Ubuntu 26.04)
# passes the signal on and then exits 124, whatever the command's status.
stop_bounded() {
  local child=""
  read -r child _ 2>/dev/null <"/proc/$1/task/$1/children"
  kill -"$2" "${child:-$1}"
}
