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
# Show the first status before serve starts. Keep paths and sign-in details in the capture.
jq -r '"Router status before serve: \(.operational.status), \(.providers | length) providers (\([.providers[].provider_id] | join(", ")))"' \
  "$evidence/router-status.stdout"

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
# A card that the owner asks for: on the board, on the page's list, and as mail to the employee.
"$bin" card ceo "CI check: write the plan" >"$evidence/card.json"
card=$(jq -er '.card | select(.state == "next" and .asked_by == "owner") | .card_id' "$evidence/card.json")
"$bin" board ceo --json | jq -e --arg id "$card" '[.cards[] | select(.card_id == $id)] | length == 1' >/dev/null
curl -fsS "http://127.0.0.1:$port/api/boards" | jq -e --arg id "$card" '.cards | map(.card_id) | index($id) != null' >/dev/null
"$bin" inspect ceo | jq -e --arg id "$card" '[.mail[] | select(.body | contains($id))] | length == 1' >/dev/null
# The project list reads through each of its keys, and is empty in a new company.
"$bin" projects --json | jq -e '.projects == []' >/dev/null
"$bin" projects ceo --json | jq -e '.projects == []' >/dev/null
curl -fsS "http://127.0.0.1:$port/api/boards" | jq -e '.projects == [] and .owner_reviews == []' >/dev/null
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

# `lastcorp open` on a Mac that does not have the Mac app. It runs inside the app sandbox, as
# every installed command does: it downloads the published bundle, checks it, puts it in
# ~/Applications and asks the system to open it.
if [ "$(uname -s)" = "Darwin" ]; then
  mac_app="$HOME/Applications/LastCorp.app"
  if [ -e "$mac_app" ] || [ -e /Applications/LastCorp.app ]; then
    echo "this runner already has LastCorp.app" >&2
    exit 1
  fi
  stop_mac_app() {
    # This runner is not a person's Mac. Stop the app before it sets up a database of its own.
    pkill -x lastcorp-desktop 2>/dev/null || true
    pkill -f 'lastdb setup --app lastcorp' 2>/dev/null || true
  }
  trap 'stop_mac_app; rm -rf "$mac_app"' EXIT
  # An installed command starts through the LastDB launcher, inside its sandbox. This gate does
  # not start through the launcher, so `open` runs here under a stand-in with the launcher's
  # rules that this command can meet: no launchd jobs, no writes to command folders, settings
  # or login items, no reads of the keychains. The installed command is the real proof.
  open_cmd=("$bin")
  sandbox="inside the app sandbox"
  if [ "${LASTDB_IN_APP_SANDBOX:-}" != "1" ]; then
    profile='(version 1)(allow default)(deny job-creation)'
    for rel in .local/bin .bun/bin .cargo/bin Library/LaunchAgents "Library/Application Support" Library/Preferences; do
      profile="$profile(deny file-write* (subpath \"$HOME/$rel\"))"
    done
    profile="$profile(deny file-read* (subpath \"$HOME/Library/Keychains\"))"
    mkdir -p "$HOME/.local/bin"
    if /usr/bin/sandbox-exec -p "$profile" /usr/bin/touch "$HOME/.local/bin/.lastcorp-open-probe" 2>/dev/null; then
      echo "the stand-in sandbox is not in force" >&2
      exit 1
    fi
    open_cmd=(/usr/bin/sandbox-exec -p "$profile" "$bin")
    sandbox="under a stand-in for the app sandbox"
  fi
  capture open-help "$bin" open --help
  grep -q '^usage: lastcorp open' "$evidence/open-help.stdout"
  capture open-first "${open_cmd[@]}" open
  grep -qx "Installed and opened $mac_app" "$evidence/open-first.stdout"
  started=""
  for _ in $(seq 1 100); do
    if pgrep -x lastcorp-desktop >/dev/null; then
      started=yes
      break
    fi
    sleep 0.2
  done
  stop_mac_app
  test -n "$started"
  codesign --verify --deep --strict "$mac_app"
  xcrun stapler validate "$mac_app" >"$evidence/open-stapler.stdout" 2>&1
  spctl -a -vv "$mac_app" >"$evidence/open-gatekeeper.stdout" 2>&1
  grep -q 'source=Notarized Developer ID' "$evidence/open-gatekeeper.stdout"
  # The second time the app is there: no download, the same bundle is opened.
  identity_before="$(codesign -dvvv "$mac_app" 2>&1 | sed -n 's/^CDHash=//p')"
  capture open-second "${open_cmd[@]}" open
  grep -qx "Opened $mac_app" "$evidence/open-second.stdout"
  started=""
  for _ in $(seq 1 100); do
    if pgrep -x lastcorp-desktop >/dev/null; then
      started=yes
      break
    fi
    sleep 0.2
  done
  stop_mac_app
  test -n "$started"
  test "$(codesign -dvvv "$mac_app" 2>&1 | sed -n 's/^CDHash=//p')" = "$identity_before"
  sleep 1
  stop_mac_app
  rm -rf "$mac_app"
  trap - EXIT
  echo "Verified lastcorp open ($sandbox): fetched, checked, placed and opened the Mac app; a second call opened the same bundle."
fi
echo "app check PASSED"
