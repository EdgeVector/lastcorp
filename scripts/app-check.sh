#!/usr/bin/env bash
# Capture actual installed-app operations on the workflow's generated LastDB
# session. CI artifacts are the review record; no fixed-output fixture suite.
# Run only through lastdb dev exec --as-app lastcorp owner --.
set -euo pipefail
cd "$(dirname "$0")/.."

if [ "${GITHUB_ACTIONS:-}" != "true" ] || [ "${LASTDB_APP:-}" != "lastcorp" ]; then
  echo "app operation capture requires CI and the native LastCorp app context" >&2
  exit 1
fi
bin="${LASTCORP_BIN:-target/release/lastcorp}"
evidence="${LASTCORP_OPERATION_CAPTURE:?workflow must provide an outside-Git capture directory}"
case "$evidence" in
  "$RUNNER_TEMP"/*) ;;
  *) echo "operation capture must stay under RUNNER_TEMP" >&2; exit 1 ;;
esac
mkdir -p "$evidence"

capture() {
  name="$1"
  shift
  "$@" >"$evidence/$name.stdout" 2>"$evidence/$name.stderr"
  echo "Completed operation: $name"
}

capture version "$bin" --version
capture papercuts-ping papercut ping
capture project-register-list shipyard list --json
capture agents-initial "$bin" agents
capture propose-first "$bin" propose --title "Review LastCorp CI work lifecycle" \
  --domain lastcorp --signal "Review the captured native app operations" \
  --summary "A work item created by the real installed CLI in the generated CI session."
capture inspect-ceo "$bin" inspect CEO
capture ledger-founder "$bin" ledger --actor FOUNDER --limit 5
capture ledger-global "$bin" ledger --limit 25
capture digest "$bin" digest --compile
capture status-first "$bin" status
capture agents-repeated "$bin" agents
capture status-repeated "$bin" status
capture propose-second "$bin" propose --title "Review LastCorp CI work lifecycle" \
  --domain lastcorp --signal "Review the second CLI creation and readback"
capture digest-repeated "$bin" digest --compile

# This is the real management transport in the native app context. It records
# scoped mutations and their retry/readback behavior without starting a model.
management_workspace="$RUNNER_TEMP/lastcorp-agent-workspace"
mkdir -p "$management_workspace"
capture agent-management "$bin" agent manage --agent ci-runtime-lead \
  --workspace "$management_workspace" --project ci-management --max-turns 6 <<'EOF'
{"request_id":"ci-create-work","operation":"create_work","arguments":{"goal":"Review the captured native management operations"}}
{"request_id":"ci-create-work","operation":"create_work","arguments":{"goal":"Review the captured native management operations"}}
{"request_id":"ci-spawn-child","operation":"spawn_agent","arguments":{"agent_id":"ci-runtime-child","goal":"Review the captured work membership without executing a provider","max_turns":3}}
{"request_id":"ci-spawn-child","operation":"spawn_agent","arguments":{"agent_id":"ci-runtime-child","goal":"Review the captured work membership without executing a provider","max_turns":3}}
{"request_id":"ci-inspect-child","operation":"inspect_agent","arguments":{"agent_id":"ci-runtime-child"}}
{"request_id":"ci-list-work","operation":"list_work","arguments":{"offset":0,"limit":3}}
{"request_id":"ci-checkpoint","operation":"checkpoint","arguments":{"summary":"Created scoped work and a ready child through the native management transport; repeated the same creation requests.","next_action":"Review the captured operation replies; a model has not executed.","references":[]}}
{"request_id":"ci-inspect-lead","operation":"inspect_agent","arguments":{}}
EOF
capture agent-management-persisted "$bin" agent inspect ci-runtime-lead

if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  {
    echo "### LastCorp native app operation capture"
    echo "Source: $GITHUB_SHA. The native manifest prepare/probe and declared Papercuts install ran before this capture."
    echo "Captured CLI creation, agent/document keyed reads, actor/global ledger reads, digest/node request metadata and repeated CLI status/read commands."
    echo "Captured scoped work creation, child creation, same-request-ID retries, live inspection/listing and a durable checkpoint through the authenticated native management transport. Child creation leaves the child ready; this capture starts no model/provider."
    echo "Management command completion and captured replies are not proof of Codex execution, delegated delivery, browser execution or shared Brain integration. Those require their actual authorized execution paths and observed results."
    echo "Read the lastcorp-operations artifact to assess behavior; successful command completion does not establish live-worker preservation or a 1.0 readiness verdict."
    echo "Raw output is runner-temporary, retained in the 14-day workflow artifact. The always-run workflow step deletes the generated node/session."
  } >> "$GITHUB_STEP_SUMMARY"
fi
