#!/usr/bin/env bash
# Product proof on the LastDB channel under test.
set -euo pipefail
cd "$(dirname "$0")/.."
test -n "${LASTDB_BIN:-}"
export PATH="$LASTDB_BIN:$PATH"
mkdir -p "$HOME/.local/bin"
cp "$LASTDB_BIN/lastdb" "$HOME/.local/bin/lastdb"
cp "$LASTDB_BIN/lastdbd" "$HOME/.local/bin/lastdbd"
export PATH="$HOME/.local/bin:$PATH"

if [ -f rust-toolchain.toml ]; then
  rustup toolchain install --profile minimal
fi

lastdb dev up --json
trap 'lastdb dev down --delete || exit 1' EXIT
export GH_TOKEN="${GITHUB_TOKEN:?}"
python3 scripts/install-ci-baseline.py
lastdb dev install owner "$PWD"
lastdb dev exec --as-app lastcorp owner -- bash ci/gates_prepare.sh

export LASTCORP_BIN="${GITHUB_WORKSPACE}/dist/lastcorp"
export LASTCORP_OPERATION_CAPTURE="${RUNNER_TEMP}/lastcorp-operations"
mkdir -p "$LASTCORP_OPERATION_CAPTURE"
export LASTDB_CHANNEL="${LASTDB_CHANNEL:-}"

lastdb dev exec --as-app lastcorp owner -- bash scripts/app-check.sh
