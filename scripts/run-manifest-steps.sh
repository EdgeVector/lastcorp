#!/usr/bin/env bash
# Run the install steps of lastdb-app.json (prepare, probe) exactly as written:
# each argv, in order, from the repository root. The registry installer runs
# the same steps. CI runs this script under `lastdb dev exec --as-app lastcorp owner --`.
#
# Usage: run-manifest-steps.sh PHASE...   (for example: prepare probe)
set -euo pipefail
cd "$(dirname "$0")/.."

for phase in "$@"; do
  count="$(jq --arg phase "$phase" '.install[$phase] | length' lastdb-app.json)"
  index=0
  while [ "$index" -lt "$count" ]; do
    line="$(jq -r --arg phase "$phase" --argjson index "$index" '.install[$phase][$index].argv | @sh' lastdb-app.json)"
    echo "== $phase[$index]: $line"
    eval "set -- $line"
    "$@"
    index=$((index + 1))
  done
done
