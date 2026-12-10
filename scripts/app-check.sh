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
{"request_id":"ci-create-work","operation":"create_work","arguments":{"goal":"Capture the installed scoped management operations and their persisted readback"}}
{"request_id":"ci-create-work","operation":"create_work","arguments":{"goal":"Capture the installed scoped management operations and their persisted readback"}}
{"request_id":"ci-spawn-child","operation":"spawn_agent","arguments":{"agent_id":"ci-runtime-child","goal":"Review the captured work membership without executing a provider","max_turns":3}}
{"request_id":"ci-spawn-child","operation":"spawn_agent","arguments":{"agent_id":"ci-runtime-child","goal":"Review the captured work membership without executing a provider","max_turns":3}}
{"request_id":"ci-inspect-child","operation":"inspect_agent","arguments":{"agent_id":"ci-runtime-child"}}
{"request_id":"ci-stop-child","operation":"stop_agent","arguments":{"agent_id":"ci-runtime-child"}}
{"request_id":"ci-list-work","operation":"list_work","arguments":{"offset":0,"limit":3}}
{"request_id":"ci-checkpoint","operation":"checkpoint","arguments":{"summary":"Created scoped work, repeated the creation requests and explicitly stopped the child before any provider execution.","next_action":"Review the captured operation replies; a model has not executed.","references":[]}}
{"request_id":"ci-inspect-lead","operation":"inspect_agent","arguments":{}}
EOF
capture agent-management-persisted "$bin" agent inspect ci-runtime-lead

# Reconcile the work that the real management command created. The child above
# never launched a provider and was explicitly stopped before owner action.
managed_work_id="$(jq -er 'first(.results[].result | select(.id? != null and .claim_generation? != null)) | .id' "$evidence/agent-management.stdout")"
managed_work_generation="$(jq -er 'first(.results[].result | select(.id? != null and .claim_generation? != null)) | .claim_generation' "$evidence/agent-management.stdout")"
management_references="$(jq -cn --arg management "$evidence/agent-management.stdout" --arg persisted "$evidence/agent-management-persisted.stdout" '[$management, $persisted]')"
capture agent-owner-reconcile "$bin" agent reconcile --agent ci-runtime-lead \
  --expected-run none --work "$managed_work_id" \
  --claim-generation "$managed_work_generation" --request-id ci-reconcile-work \
  --confirm-stopped --reason "The management-only session ended and its never-launched child was explicitly stopped" \
  --evidence "Native creation, repeated receipts and persisted reads are retained in this capture; no model/provider was started" \
  --result "Captured native scoped creation, repeated receipts, membership and checkpoint; explicitly stopped the never-launched child before closing the capture work" \
  --disposition completed --references-json "$management_references"
capture agent-management-reconciled "$bin" agent manage --agent ci-runtime-lead \
  --workspace "$management_workspace" --project ci-management --max-turns 6 <<'EOF'
{"request_id":"ci-read-reconciled-work","operation":"list_work","arguments":{}}
{"request_id":"ci-read-stopped-child","operation":"inspect_agent","arguments":{"agent_id":"ci-runtime-child"}}
EOF

if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  {
    echo "### LastCorp native app operation capture"
    echo "Source: $GITHUB_SHA. The native manifest prepare/probe and declared Papercuts install ran before this capture."
    echo "Captured CLI creation, agent/document keyed reads, actor/global ledger reads, digest/node request metadata and repeated CLI status/read commands."
    echo "Captured scoped work/child creation, same-request-ID retries, live inspection/listing, checkpoint, an explicit stop of the ready child, then owner reconciliation of the actual created work ID/current generation and fresh readback. This capture starts no model/provider."
    echo "Management command completion and captured replies are not proof of real provider-timeout continuation, external waits, owner-action wake-up, delegated delivery, browser execution or shared Brain integration. Those require their actual authorized execution paths and observed results."
    echo "Read the lastcorp-operations artifact to assess behavior; successful command completion does not establish live-worker preservation or a 1.0 readiness verdict."
    echo "Raw output is runner-temporary, retained in the 14-day workflow artifact. The always-run workflow step deletes the generated node/session."
  } >> "$GITHUB_STEP_SUMMARY"
fi
