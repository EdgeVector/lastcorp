#!/usr/bin/env bash
# Prove the desktop app's first run on a Mac that has no LastDB.
#
# Usage: desktop-first-run-proof.sh <LastCorp.dmg or LastCorp.app.zip> <output directory> [<LastCorp.app.zip>]
#
# With a disk image it does what a person does: open the image and copy LastCorp to a folder.
# A zip given as the third argument must hold the same bundle as the image.
#
# It starts the built app the way a double-click does (LaunchServices, no terminal
# environment), lets the app press its own Install and Continue buttons
# (LASTCORP_DESKTOP_AUTORUN=1 runs the same functions as the buttons), and then checks the
# result from outside the app. It refuses to run outside GitHub Actions and on a machine that
# already has LastDB, so it cannot touch a person's database.
set -euo pipefail

source="$1"
out="$2"
same_zip="${3:-}"
mkdir -p "$out"
summary="${GITHUB_STEP_SUMMARY:-/dev/stdout}"
cli="$HOME/.local/bin/lastdb"
status="$out/status.json"
wait_seconds="${DESKTOP_PROOF_WAIT_SECONDS:-1200}"

collect() {
  # Small files that explain a failure. They stay in the runner's temporary directory and
  # the workflow uploads them as an artifact.
  cp "$HOME/Library/Logs/com.edgevector.lastcorp.desktop/company.log" "$out/company.log" 2>/dev/null || true
  for log in "$HOME"/.local/share/lastdb-apps/*/last-steps.log; do
    [ -f "$log" ] && cp "$log" "$out/$(basename "$(dirname "$log")").last-steps.log"
  done
  screencapture -x "$out/screen.png" 2>/dev/null || true
}

fail() {
  echo "FAILED: $*" >&2
  collect
  {
    echo "### Desktop first run: failed"
    echo
    echo '```'
    echo "$*"
    [ -f "$status" ] && jq -c '{state, message, error, steps}' "$status" 2>/dev/null
    echo '```'
  } >> "$summary"
  exit 1
}

[ "${GITHUB_ACTIONS:-}" = "true" ] || { echo "this proof runs only on a GitHub Actions runner" >&2; exit 2; }
[ "$(uname -s)-$(uname -m)" = "Darwin-arm64" ] || fail "the runner is not an Apple Silicon Mac"

echo "== the Mac has no LastDB =="
if command -v lastdb >/dev/null 2>&1 || [ -e "$HOME/.lastdb" ] || [ -e "$cli" ] ||
  [ -e /opt/homebrew/bin/lastdb ] || [ -e /usr/local/bin/lastdb ]; then
  fail "LastDB is already on this machine, so this would not be a first run"
fi
for tool in bun git curl; do
  command -v "$tool" >/dev/null 2>&1 || fail "$tool is missing; the install steps of the registry apps need it"
done

echo "== unpack the built app =="
mkdir -p "$out/app"
packaging="zip"
case "$source" in
  *.dmg)
    volume="$out/volume"
    mkdir -p "$volume"
    hdiutil attach "$source" -nobrowse -readonly -mountpoint "$volume" >/dev/null || fail "the disk image does not open"
    [ "$(readlink "$volume/Applications")" = "/Applications" ] || fail "the disk image has no link to /Applications"
    [ -d "$volume/LastCorp.app" ] || fail "the disk image holds no LastCorp.app"
    # The drag to Applications, into a folder of this proof.
    ditto "$volume/LastCorp.app" "$out/app/LastCorp.app"
    hdiutil detach "$volume" >/dev/null 2>&1 || true
    packaging="disk image with a link to /Applications"
    ;;
  *) ditto -x -k "$source" "$out/app" ;;
esac
app="$out/app/LastCorp.app"
codesign --verify --deep --strict "$app" || fail "the app's code signature does not verify"
# The code hash names the signed bundle. The zip must hold the bundle that the image holds.
cdhash() { codesign -dvvv "$1" 2>&1 | sed -n 's/^CDHash=//p'; }
if [ -n "$same_zip" ]; then
  ditto -x -k "$same_zip" "$out/app-from-zip"
  codesign --verify --deep --strict "$out/app-from-zip/LastCorp.app" || fail "the zip's code signature does not verify"
  [ -n "$(cdhash "$app")" ] && [ "$(cdhash "$app")" = "$(cdhash "$out/app-from-zip/LastCorp.app")" ] ||
    fail "the zip and the disk image hold different bundles"
  packaging="$packaging; the zip holds the same bundle"
fi
if codesign -dv "$app" 2>&1 | grep -q '^Signature=adhoc'; then
  signing="ad hoc"
else
  # A Developer ID bundle must pass Gatekeeper on this second machine, from its stapled ticket.
  xcrun stapler validate "$app" || fail "the bundle carries no valid notarization ticket"
  gatekeeper="$(spctl -a -vv "$app" 2>&1)" || fail "Gatekeeper does not accept the bundle: $gatekeeper"
  echo "$gatekeeper" | grep -q 'source=Notarized Developer ID' || fail "Gatekeeper does not report a notarized Developer ID bundle"
  signing="Developer ID, hardened runtime, notarized and stapled; Gatekeeper accepts it"
  case "$source" in
    *.dmg)
      xcrun stapler validate "$source" || fail "the disk image carries no valid notarization ticket"
      image="$(spctl -a -t open --context context:primary-signature -vv "$source" 2>&1)" || fail "Gatekeeper does not accept the disk image: $image"
      echo "$image" | grep -q 'source=Notarized Developer ID' || fail "Gatekeeper does not report a notarized Developer ID disk image"
      packaging="$packaging; the image is signed, notarized and stapled"
      ;;
  esac
fi

echo "== start it as a double-click does =="
started="$(date +%s)"
open -n "$app" --env LASTCORP_DESKTOP_AUTORUN=1 --env "LASTCORP_DESKTOP_STATUS_FILE=$status"

seen=""
while :; do
  now="$(date +%s)"
  state="$(jq -r '.state // "none"' "$status" 2>/dev/null || echo none)"
  line="$state: $(jq -r '.message // ""' "$status" 2>/dev/null || true)"
  if [ "$line" != "$seen" ]; then
    echo "  +$((now - started))s $line"
    seen="$line"
  fi
  case "$state" in
    ready) break ;;
    failed) fail "the app reported: $(jq -r '.error // "no detail"' "$status")" ;;
  esac
  [ $((now - started)) -lt "$wait_seconds" ] || fail "the app was not ready after ${wait_seconds}s (last state: $line)"
  sleep 2
done
took="$(( $(date +%s) - started ))"

echo "== check the result from outside the app =="
for step in lastdb_installed app_set_up notices_acknowledged company_serving; do
  jq -e --arg step "$step" '.steps | index($step) != null' "$status" >/dev/null || fail "the app did not record the step $step"
done
jq -e '.lastdb_installed_by_app == true' "$status" >/dev/null || fail "the app did not install LastDB itself"
installed_version="$(jq -r '.lastdb_version' "$status")"

[ -x "$cli" ] || fail "setup did not link the lastdb command"
"$cli" status --json > "$out/lastdb-status.json" || fail "lastdb status failed"
jq -e '.running == true' "$out/lastdb-status.json" >/dev/null || fail "lastdb status does not report a running database"
build="$(jq -r '.daemon_build // .cli_build // "unknown"' "$out/lastdb-status.json")"
[ "$installed_version" = "$build" ] || fail "the app reports LastDB $installed_version but $build is running"
# The app runs the installer from lastdb.com with the system PATH, so the installer must have
# downloaded LastDB itself and left this runner's Homebrew alone.
if command -v brew >/dev/null 2>&1 && brew list --formula 2>/dev/null | grep -qx lastdb; then
  fail "the Homebrew formula is installed; the installer was expected to download LastDB itself"
fi

"$cli" app status lastcorp --json > "$out/app-status.json" || fail "lastdb app status lastcorp failed"
jq -e '.items | any(.app == "lastcorp" and (.installed_release | type == "string") and (.receipt.inactive != true))' \
  "$out/app-status.json" >/dev/null || fail "the lastcorp listing is not installed"
listing="$(jq -r '.items[] | select(.app == "lastcorp") | "\(.receipt.app_version) from \(.receipt.channel), publisher \(.receipt.publisher)"' "$out/app-status.json")"

url="$(jq -r '.url' "$status")"
curl -fsS -m 20 "$url" -o "$out/page.html" || fail "the LastCorp page does not answer on $url"
grep -qi "lastcorp" "$out/page.html" || fail "the page on $url is not the LastCorp page"

"$cli" ops --json > "$out/ops.json" || fail "lastdb ops failed"
jq -e '.calls | any(.caller == "lastcorp")' "$out/ops.json" >/dev/null || fail "lastdb ops has no caller row for lastcorp"
calls="$(jq -r '[.calls[] | select(.caller == "lastcorp") | .count] | add' "$out/ops.json")"

echo "== around the page: the menu bar item and the Dock badge =="
# Wait until the app reports a value of .native that satisfies the jq filter.
wait_native() {
  local file="$1" filter="$2" what="$3"
  for _ in $(seq 1 45); do
    jq -e ".native | $filter" "$file" >/dev/null 2>&1 && return 0
    sleep 2
  done
  fail "$what: $(jq -c '{state, url, native}' "$file" 2>/dev/null)"
}
# The Dock badge as the system holds it, or nothing when the icon has no badge.
dock_badge() {
  lsappinfo info -only StatusLabel -app com.edgevector.lastcorp.desktop 2>/dev/null |
    sed -n 's/.*"label"="\([^"]*\)".*/\1/p'
}
wait_native "$status" '.connected == true' "the app did not read the company from its page"
jq -e '.native | (.working | tostring) as $working | .menu_bar != "--" and (.menu_bar | startswith($working))' "$status" >/dev/null ||
  fail "the menu bar text does not show the working count: $(jq -c '.native' "$status")"
[ "$(dock_badge)" = "$(jq -r '.native.dock_badge' "$status")" ] ||
  fail "the Dock badge is '$(dock_badge)' but the app reports '$(jq -r '.native.dock_badge' "$status")'"
around="menu bar text \"$(jq -r '.native.menu_bar' "$status")\" for $(jq -r '.native.employees' "$status") employees, $(jq -r '.native.unread' "$status") unread; the Dock badge matches"
screencapture -x "$out/window.png" 2>/dev/null || true

echo "== close the window: the app stays in the menu bar =="
# Ask the system's accessibility interface about the app, as a person's click does. A window
# that is put away is not in its list of windows.
ui() {
  osascript -e "tell application \"System Events\" to tell (first application process whose bundle identifier is \"com.edgevector.lastcorp.desktop\") to $1" 2>&1
}
[ "$(ui 'count windows')" = "1" ] || fail "the app does not show one window before the close: $(ui 'count windows')"
clicked="$(ui 'click (first button of window 1 whose subrole is "AXCloseButton")')" ||
  fail "could not click the window's close button: $clicked"
wait_native "$status" '.window_closed == true' "the app did not report that its window was closed"
[ "$(ui 'count windows')" = "0" ] || fail "the window is still on screen after the close: $(ui 'count windows')"
pgrep -x lastcorp-desktop >/dev/null || fail "the app quit when its window was closed"
curl -fsS -m 20 "$url" -o /dev/null || fail "the LastCorp page stopped answering when the window was closed"
screencapture -x "$out/window-closed.png" 2>/dev/null || true

echo "== the server that the app started stops: the app starts it again, with its window closed =="
reloads="$(jq -r '.native.reloads' "$status")"
pkill -f "lastcorp serve --port $(jq -r '.port' "$status")" || fail "found no lastcorp serve process of the app to stop"
for _ in $(seq 1 90); do
  jq -e --arg old "$url" '.state == "ready" and .url != $old and ([.steps[] | select(. == "company_serving")] | length) == 2' \
    "$status" >/dev/null 2>&1 && break
  jq -e '.state == "failed"' "$status" >/dev/null 2>&1 && fail "after its server stopped the app reported: $(jq -r '.error // "no detail"' "$status")"
  sleep 2
done
jq -e --arg old "$url" '.state == "ready" and .url != $old' "$status" >/dev/null ||
  fail "the app did not start LastCorp again after its server stopped: $(jq -c '{state, url, steps, native}' "$status")"
url="$(jq -r '.url' "$status")"
curl -fsS -m 20 "$url" -o /dev/null || fail "the restarted LastCorp page does not answer on $url"
wait_native "$status" ".connected == true and .reloads > $reloads" "the app did not report the restart"
jq -e '.native.window_closed == true' "$status" >/dev/null || fail "the restart opened the window by itself"
restart="the app started it again while its window was closed"

echo "== open the app again: the same app shows its window =="
# What a second double-click or a click on the Dock icon does: no new copy, the window returns.
open "$app"
wait_native "$status" '.window_closed == false' "the app did not report that its window was opened again"
[ "$(pgrep -x lastcorp-desktop | wc -l | tr -d ' ')" = "1" ] || fail "opening the app again started a second copy"
[ "$(ui 'count windows')" = "1" ] || fail "the window did not come back: $(ui 'count windows')"
jq -e --arg url "$url" '.state == "ready" and .url == $url' "$status" >/dev/null ||
  fail "the reopened window is not on the running page: $(jq -c '{state, url}' "$status")"
screencapture -x "$out/window-reopened.png" 2>/dev/null || true
closed="the app kept running with no window, and opening it again showed the window"

echo "== quit the app; its server stops, LastDB stays =="
quit="quit not shown"
if osascript -e 'tell application id "com.edgevector.lastcorp.desktop" to quit' >/dev/null 2>&1; then
  for _ in $(seq 1 20); do
    if ! curl -fsS -m 2 "$url" -o /dev/null 2>/dev/null; then
      quit="the server stopped with the app"
      break
    fi
    sleep 1
  done
  [ "$quit" = "the server stopped with the app" ] || fail "the LastCorp server still answers after the app quit"
else
  pkill -x lastcorp-desktop || true
fi
"$cli" status --json | jq -e '.running == true' >/dev/null || fail "LastDB stopped when the app quit"

echo "== LastCorp already runs: the app shows that server and leaves it running =="
attach="attach not shown"
# Give the server that the app started a moment to leave before the owner starts one.
sleep 5
"$cli" app run lastcorp lastcorp serve --port 3111 > "$out/owner-serve.log" 2>&1 &
owner_pid=$!
for _ in $(seq 1 60); do
  curl -fsS -m 2 http://127.0.0.1:3111/ -o /dev/null 2>/dev/null && break
  sleep 1
done
curl -fsS -m 5 http://127.0.0.1:3111/ -o /dev/null || fail "the owner's own lastcorp serve did not start on port 3111"
status2="$out/status-attached.json"
open -n "$app" --env "LASTCORP_DESKTOP_STATUS_FILE=$status2"
for _ in $(seq 1 90); do
  state="$(jq -r '.state // "none"' "$status2" 2>/dev/null || echo none)"
  case "$state" in
    ready) break ;;
    failed) fail "with LastCorp already running the app reported: $(jq -r '.error // "no detail"' "$status2")" ;;
  esac
  sleep 2
done
jq -e '.state == "ready" and .attached == true and .url == "http://127.0.0.1:3111/"' "$status2" >/dev/null ||
  fail "the app did not show the LastCorp that was already running: $(jq -c '{state, url, attached, error}' "$status2" 2>/dev/null)"

echo "== that server restarts: the app waits, then loads the page again =="
wait_native "$status2" '.connected == true' "the app did not read the company from the running server"
kill "$owner_pid" 2>/dev/null || true
pkill -f 'lastcorp serve --port 3111' 2>/dev/null || true
wait_native "$status2" '.connected == false and .menu_bar == "--"' "the app did not notice that the server stopped"
pgrep -f 'lastcorp serve' >/dev/null && fail "the app started a server while the owner's server was down"
"$cli" app run lastcorp lastcorp serve --port 3111 > "$out/owner-serve-2.log" 2>&1 &
owner_pid=$!
wait_native "$status2" '.connected == true and .reloads == 1' "the app did not load the page again after the server came back"
jq -e '.attached == true and .url == "http://127.0.0.1:3111/"' "$status2" >/dev/null || fail "the app left the owner's server"
reconnect="the app started nothing while it was down, and loaded the page again when it answered"

if osascript -e 'tell application id "com.edgevector.lastcorp.desktop" to quit' >/dev/null 2>&1; then
  sleep 5
else
  pkill -x lastcorp-desktop || true
  sleep 5
fi
curl -fsS -m 5 http://127.0.0.1:3111/ -o /dev/null || fail "quitting the app stopped a LastCorp server that the app did not start"
attach="the app showed the running server on port 3111 and left it running"
kill "$owner_pid" 2>/dev/null || true
pkill -f 'lastcorp serve --port 3111' 2>/dev/null || true

collect
{
  echo "### Desktop first run: passed"
  echo
  echo "A Mac with no LastDB. The built app was started through LaunchServices and did the rest."
  echo
  echo "| Check | Result |"
  echo "|---|---|"
  echo "| App signature | $signing |"
  echo "| Download | $packaging |"
  echo "| LastDB before the run | not installed |"
  echo "| LastDB set up by the installer from lastdb.com | $installed_version, no Homebrew formula |"
  echo "| \`lastdb status --json\` | running, build $build |"
  echo "| \`lastdb app status lastcorp\` | installed: $listing |"
  echo "| LastCorp page | answers on a local port |"
  echo "| \`lastdb ops --json\` | caller \`lastcorp\`, $calls requests |"
  echo "| Around the page | $around |"
  echo "| Window closed | $closed |"
  echo "| The app's server stopped | $restart |"
  echo "| Quit | $quit; LastDB still running |"
  echo "| LastCorp already running | $attach |"
  echo "| That server restarted | $reconnect |"
  echo "| Notification for new mail | not exercised: a new company has no mail to the owner |"
  echo "| Time from launch to the page | ${took}s |"
} >> "$summary"
echo "passed in ${took}s"
