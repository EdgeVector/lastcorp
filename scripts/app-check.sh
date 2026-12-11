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
# Exercise an explicit choice that also appeared in historical defaults. Only
# settings/readback run here; no model or authenticated provider is started.
capture router-models-before "$bin" router models codex
capture router-model-pinned "$bin" router model codex normal gpt-5.6-sol
capture router-models-pinned "$bin" router models codex
capture router-model-auto "$bin" router model codex normal auto
capture router-models-auto "$bin" router models codex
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
{"request_id":"ci-context-initial","operation":"get_context","arguments":{}}
{"request_id":"ci-context-write","operation":"update_project_brief","arguments":{"expected_revision":"","brief_markdown":"Native management capture for this generated CI project. The work record owns the assignment; this brief records shared handoff context. Retain the exact source, current work generation and full operation receipts when reporting an outcome. The inbox message below requests that the next actor read the saved brief and its remaining pages. No provider, authenticated release action or production account participates in this capture.","knowledge_refs":[]}}
{"request_id":"ci-message-handoff","operation":"message_agent","arguments":{"agent_id":"ci-runtime-lead","message":"Read the saved shared brief and full work record, then acknowledge this exact delivered message. This handoff records native management operations only; it does not claim a product delivery."}}
{"request_id":"ci-inbox-delivery","operation":"read_inbox","arguments":{"limit":16}}
{"request_id":"ci-context-first-page","operation":"get_context","arguments":{"limit":64}}
{"request_id":"ci-checkpoint","operation":"checkpoint","arguments":{"summary":"Created scoped work, repeated the creation requests and explicitly stopped the child before any provider execution.","next_action":"Review the captured operation replies; a model has not executed.","references":[]}}
{"request_id":"ci-inspect-lead","operation":"inspect_agent","arguments":{}}
EOF
capture agent-management-persisted "$bin" agent inspect ci-runtime-lead

# Reconcile the work that the real management command created. The child above
# never launched a provider and was explicitly stopped before owner action.
managed_work_id="$(jq -er 'first(.results[].result | select(.id? != null and .claim_generation? != null)) | .id' "$evidence/agent-management.stdout")"
managed_work_generation="$(jq -er 'first(.results[].result | select(.id? != null and .claim_generation? != null)) | .claim_generation' "$evidence/agent-management.stdout")"
context_page_digest="$(jq -er 'first(.results[].result | select(.content_digest? != null and .next_offset? != null)) | .content_digest' "$evidence/agent-management.stdout")"
context_next_offset="$(jq -er 'first(.results[].result | select(.content_digest? != null and .next_offset? != null)) | .next_offset' "$evidence/agent-management.stdout")"
inbox_ack="$(jq -cer 'first(.results[].result | select(.messages? != null)) | .messages | map({range_key, record_revision, message_id:.message.msg_id}) | select(length > 0)' "$evidence/agent-management.stdout")"

# Follow the actual returned context cursor/digest and acknowledge the actual
# delivered keys/revisions. These are native records, not fabricated replies.
jq -cn --arg digest "$context_page_digest" --argjson offset "$context_next_offset" \
  --argjson messages "$inbox_ack" --arg work "$managed_work_id" '
  {request_id:"ci-context-remaining-page",operation:"get_context",arguments:{offset:$offset,limit:12000,expected_digest:$digest}},
  {request_id:"ci-inbox-ack",operation:"ack_inbox",arguments:{messages:$messages}},
  {request_id:"ci-inbox-after-ack",operation:"read_inbox",arguments:{limit:16}},
  {request_id:"ci-work-first-page",operation:"get_work",arguments:{work_id:$work,limit:64}}
' > "$evidence/context-inbox-requests.jsonl"
capture agent-context-inbox-pages "$bin" agent manage --agent ci-runtime-lead \
  --workspace "$management_workspace" --project ci-management --max-turns 6 \
  < "$evidence/context-inbox-requests.jsonl"
work_page_digest="$(jq -er 'first(.results[].result | select((.record_revision? | type) == "object")) | .content_digest' "$evidence/agent-context-inbox-pages.stdout")"
work_next_offset="$(jq -er 'first(.results[].result | select((.record_revision? | type) == "object")) | .next_offset' "$evidence/agent-context-inbox-pages.stdout")"
jq -cn --arg work "$managed_work_id" --arg digest "$work_page_digest" --argjson offset "$work_next_offset" '
  {request_id:"ci-work-remaining-page",operation:"get_work",arguments:{work_id:$work,offset:$offset,limit:12000,expected_digest:$digest}}
' > "$evidence/work-page-request.jsonl"
capture agent-work-full-page "$bin" agent manage --agent ci-runtime-lead \
  --workspace "$management_workspace" --project ci-management --max-turns 6 \
  < "$evidence/work-page-request.jsonl"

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
    echo "Source: $GITHUB_SHA. The native manifest prepare/probe and declared dependency installs ran before this capture."
    echo "Captured CLI creation, agent/document keyed reads, actor/global ledger reads, digest/node request metadata and repeated CLI status/read commands."
    echo "Captured an explicit legacy-default model selection, fresh readback, and restoration to auto in this generated session; no provider executed."
    echo "Captured scoped work/child creation, same-request-ID retries, live inspection/listing, a shared brief with conditional creation, real context/work pagination from returned offsets/digests, inbox delivery/acknowledgement with actual keys/revisions, checkpoint and an explicit stop of the ready child. Owner reconciliation uses the actual created work ID/current generation with fresh readback. This capture starts no model/provider."
    echo "Management replies do not establish provider-timeout continuation, native release, helper isolation, owner-action wake-up, delegated feature delivery, browser behavior or native Brain publication. Those require their actual authorized execution paths and observed results."
    echo "Read the lastcorp-operations artifact to assess behavior; successful command completion does not establish live-worker preservation or a 1.0 readiness verdict."
    echo "Raw output is runner-temporary, retained in the 14-day workflow artifact. The always-run workflow step deletes the generated node/session."
  } >> "$GITHUB_STEP_SUMMARY"
fi
