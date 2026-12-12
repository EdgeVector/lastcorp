#!/usr/bin/env bash
# Capture real installed-app operations on the workflow's generated LastDB session.
# CI artifacts are the review record. Run only through lastdb dev exec --as-app lastcorp owner --.
# No model provider runs in CI: a message to the CEO starts a turn that the runtime refuses
# with "provider unavailable", and the CEO rests with a retry alarm. That path exercises the
# runtime, mail, alarms and the owner's page without a model.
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
export LASTCORP_WORKTREE_ROOT="$RUNNER_TEMP/lastcorp-desks"
port=3917

capture() {
  name="$1"
  shift
  "$@" >"$evidence/$name.stdout" 2>"$evidence/$name.stderr"
  echo "Completed operation: $name"
}

capture version "$bin" --version
capture router-status "$bin" router status

"$bin" serve --port "$port" >"$evidence/serve.stdout" 2>"$evidence/serve.stderr" &
serve_pid=$!
trap 'kill "$serve_pid" 2>/dev/null || true' EXIT
for _ in $(seq 1 60); do
  if curl -fsS "http://127.0.0.1:$port/api/company" >"$evidence/company-initial.json" 2>/dev/null; then
    break
  fi
  sleep 1
done
jq -e '.agents | map(.id) | index("ceo") != null' "$evidence/company-initial.json" >/dev/null

capture agents-initial "$bin" agents
capture charter-initial "$bin" charter
capture send-ceo "$bin" send ceo "CI check: say hello to the owner."
for _ in $(seq 1 30); do
  "$bin" inspect ceo >"$evidence/inspect-ceo.json"
  if jq -e '.agent.last_error != null' "$evidence/inspect-ceo.json" >/dev/null; then
    break
  fi
  sleep 1
done
jq -e '.agent.last_error != null and (.agent.alarms | map(.id) | index("retry") != null) and (.mail | length >= 1)' "$evidence/inspect-ceo.json" >/dev/null
curl -fsS "http://127.0.0.1:$port/" >"$evidence/page.html"
curl -fsS "http://127.0.0.1:$port/api/agents/ceo" >"$evidence/api-agent-ceo.json"
capture owner-mail "$bin" mail
capture stop-ceo "$bin" stop ceo
capture agents-final "$bin" agents
kill "$serve_pid"
wait "$serve_pid" 2>/dev/null || true
trap - EXIT
echo "app check PASSED"
