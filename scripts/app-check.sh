#!/usr/bin/env bash
# The real check of the app: the built `lastcorp` binary runs as the installed app against a
# real node. It writes (the first bootstrap seeds the company, `propose` creates a work item,
# every write goes through the LastDB client crate) and reads back (a whole-schema read, a key
# read, an alternate-key read, a range read, the changes list, the node status and request
# counts). Each output is reduced to stable fields and compared.
#
# It runs under `lastdb dev exec --as-app lastcorp owner -- bash scripts/app-check.sh`, which
# gives the command the app socket, LASTDB_APP and the app's grants. Company data uses
# `lastcorp`; its declared Papercuts dependency uses its own native launcher.
# LASTCORP_BIN names the binary (default target/release/lastcorp).
set -euo pipefail
cd "$(dirname "$0")/.."

bin="${LASTCORP_BIN:-target/release/lastcorp}"
failures=0

expect() { # name actual expected
  if [ "$2" = "$3" ]; then
    echo "ok   $1"
  else
    echo "FAIL $1" >&2
    echo "  want: $3" >&2
    echo "  got:  $2" >&2
    failures=$((failures + 1))
  fi
}

lc() { "$bin" "$@"; }

echo "== declared Papercuts dependency reaches its node =="
papercut ping >/dev/null

echo "== first run: bootstrap writes the company, agents reads it back =="
expect "agents lists the seven seeded teammates" \
  "$(lc agents | awk 'NR > 1 { print $1 "/" $2 }' | sort | paste -sd, -)" \
  "AppEcosystemGuardian/guardian,CEO/executive,COO/executive,CTO/executive,LastCorpDogfooder/guardian,LastCorpGuardian/guardian,LastDBGuardian/guardian"

echo "== propose writes a WorkItem =="
proposed="$(lc propose --title "CI check item" --domain lastcorp --signal "ci signal" --summary "ci summary")"
expect "propose: the stored work item" \
  "$(printf '%s' "$proposed" | jq -c '[.title, .domain, .work_status, .cto_verdict, .finished, .finished_at, .requested_by]')" \
  '["CI check item","lastcorp","cto_review","pending",false,null,"FOUNDER"]'
item_id="$(printf '%s' "$proposed" | jq -r .item_id)"
expect "propose: the item id comes from the title" "${item_id%-*}" "wi-ci-check-item"

echo "== reads through each key kind =="
expect "inspect: a key read and a range read of the documents" \
  "$(lc inspect CEO | sed -n '1p;2p;/^--- Documents/p;/^\[/p' | sed 's/ (updated .*$//')" \
  "$(printf '%s\n' '=== CEO (Chief Executive Officer) ===' 'Mission : Drive Founder intents to verified delivery, staff domains with dedicated Teammates, and escalate only true human-gated calls.' '--- Documents (3) ---' '[goals] CEO — Goals & Charter' '[runbook] CEO — Autonomous Runbook' '[working-memory] CEO — Live Working Memory')"
expect "ledger: the written item, through the actor_id alternate key" \
  "$(lc ledger --actor FOUNDER --limit 5 | awk '{ print $2 " " $3 }')" \
  "FOUNDER WORK_CREATED"
expect "ledger: the global range holds the same entry" \
  "$(lc ledger --limit 25 | awk '$3 == "WORK_CREATED" { print $2 " " $3 }')" \
  "FOUNDER WORK_CREATED"
expect "digest: the open item, found through the finished alternate key" \
  "$(lc digest --compile | grep -c -F -- '- **CI check item** (`cto_review`, owner `')" \
  "1"
expect "status: the changes list, the agents and the config" \
  "$(lc status | sed -n '/Credit mode/p;/Agents/p;/Active work/p' | sed 's/^ *//')" \
  "$(printf '%s\n' 'Credit mode   : lean' 'Agents        : 7' 'Active work   : 0 (0 waiting on Founder)')"
expect "status: the changes list has moved" \
  "$(lc status | sed -n 's/.*Change seq *: #\([0-9]*\).*/\1/p' | awk '{ print ($1 > 50) ? "moved" : "idle" }')" \
  "moved"

echo "== node status and request counts, through the lastdb command =="
node_line="$(lc digest --compile | grep -F 'Primary LastDB Node')"
expect "digest: the node is serving" \
  "$(printf '%s' "$node_line" | grep -c -F ': serving `')" "1"
expect "digest: request counts come from lastdb ops" \
  "$(printf '%s' "$node_line" | sed -n 's/.*· `\([0-9]*\)` completed socket ops.*/\1/p' | awk '{ print ($1 > 0) ? "counted" : "zero" }')" \
  "counted"

echo "== a second run reads what the first wrote =="
expect "agents: the same seven after a second bootstrap" \
  "$(lc agents | awk 'NR > 1' | wc -l | tr -d ' ')" "7"
expect "propose: a second item has its own id" \
  "$(lc propose --title "CI check item" --domain lastcorp --signal "ci signal" | jq -r '.item_id | test("^wi-ci-check-item-")')" \
  "true"

if [ "$failures" -ne 0 ]; then
  echo "$failures check(s) failed" >&2
  exit 1
fi
echo "app-check PASSED"
