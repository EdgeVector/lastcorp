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
# A second, read-only process sees the same files through LastDB even though it
# has no access to an original pathname. Include a multi-batch binary and a retry.
base="http://127.0.0.1:$port"
printf '# Delivery\n\nShared through LastDB.\n' | "$bin" publish-file 'Progress report.md' >"$evidence/report.json"
report=$(jq -er '.id' "$evidence/report.json")
curl -fsS -D "$evidence/report.headers" "$base/files/$report" >"$evidence/report.md"
grep -iq '^content-type: text/plain' "$evidence/report.headers"
grep -iq '^content-disposition: inline' "$evidence/report.headers"
printf '# Delivery\n\nShared through LastDB.\n' | cmp - "$evidence/report.md"
dd if=/dev/urandom of="$evidence/input.bin" bs=1024 count=540 2>/dev/null
"$bin" publish-file sample.bin <"$evidence/input.bin" >"$evidence/file.json"
file_id=$(jq -er '.id' "$evidence/file.json")
"$bin" publish-file sample.bin <"$evidence/input.bin" | jq -e --arg id "$file_id" '.id == $id' >/dev/null
digest=$(shasum -a 256 "$evidence/input.bin" | cut -d ' ' -f1)
rm "$evidence/input.bin"
"$bin" files --port 3918 >"$evidence/reader.stdout" 2>"$evidence/reader.stderr" &
reader=$!
trap 'kill "$reader" "$serve_pid" 2>/dev/null || true' EXIT
curl -fsS --retry 10 --retry-delay 1 --retry-connrefused http://127.0.0.1:3918/api/files >"$evidence/files.json"
jq -e --arg id "$file_id" '[.files[] | select(.id==$id)] | length==1' "$evidence/files.json" >/dev/null
curl -fsS -D "$evidence/file.headers" "http://127.0.0.1:3918/files/$file_id/download" >"$evidence/download.bin"
grep -iq '^content-disposition: attachment' "$evidence/file.headers"
test "$(shasum -a 256 "$evidence/download.bin" | cut -d ' ' -f1)" = "$digest"
test "$(curl -sS -o /dev/null -w '%{http_code}' http://127.0.0.1:3918/api/agents/ceo)" = 404
test "$(curl -sS -o /dev/null -w '%{http_code}' "$base/files/invalid")" = 404
kill "$reader"
wait "$reader" 2>/dev/null || true
trap 'kill "$serve_pid" 2>/dev/null || true' EXIT
echo "Verified inline preview, file listing and independent read-only download after source removal."
capture stop-ceo "$bin" stop ceo
capture agents-final "$bin" agents
kill "$serve_pid"
wait "$serve_pid" 2>/dev/null || true
trap - EXIT
echo "app check PASSED"
