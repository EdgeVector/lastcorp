#!/usr/bin/env bash
# Prove the desktop app's first run on a Mac that has no LastDB.
#
# Usage: desktop-first-run-proof.sh <LastCorp.dmg or LastCorp.app.zip> <output directory> [<LastCorp.app.zip> [<LastCorp-previous.app.zip>]]
#
# With a disk image it does what a person does: open the image and copy LastCorp to a folder.
# A zip given as the third argument must hold the same bundle as the image.
# A fourth argument is an older build with the same Developer ID signature. The proof then
# publishes the zip and its latest.json on a local address and shows that the older build
# updates itself to the bundle under test, once at quit and once with a restart (in which a
# middle build is downloaded first and the bundle under test is published after it), and that it
# stays as it is with updates turned off and with that bundle skipped.
#
# It starts the built app the way a double-click does (LaunchServices, no terminal
# environment), lets the app press its own Install and Continue buttons
# (LASTCORP_DESKTOP_AUTORUN=1 runs the same functions as the buttons), and then checks the
# result from outside the app. It refuses to run outside GitHub Actions and on a machine that
# already has LastDB, so it cannot touch a person's database.
#
# The runner has no Bun either. The proof checks that the app installs the Bun release it
# names, and that after the first run the helper that runs model turns is a login service of
# the installed LastCorp. The runner has Xcode, so the step that asks for Apple's developer
# tools never runs here.
#
# The runner has no Codex. The proof checks that the app installs it with OpenAI's installer,
# that the file carries OpenAI's signature, and that the app starts Codex's own sign-in, which
# offers a page to sign in on. Nobody signs in on a runner, so the app then says not now, and
# no employee takes a turn.
set -euo pipefail

source="$1"
out="$2"
same_zip="${3:-}"
previous_zip="${4:-}"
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
for tool in git curl; do
  command -v "$tool" >/dev/null 2>&1 || fail "$tool is missing"
done
echo "== the Mac has no Bun and no helper =="
if command -v bun >/dev/null 2>&1 || [ -e "$HOME/.bun/bin/bun" ] || [ -e /opt/homebrew/bin/bun ] || [ -e /usr/local/bin/bun ]; then
  fail "Bun is already on this machine, so the app would not install it"
fi
if command -v codex >/dev/null 2>&1 || [ -e "$HOME/.local/bin/codex" ] || [ -e /opt/homebrew/bin/codex ] || [ -e "$HOME/.codex" ]; then
  fail "Codex is already on this machine, so the app would not install it"
fi
for other in claude agy grok; do
  if command -v "$other" >/dev/null 2>&1 || [ -e "$HOME/.local/bin/$other" ]; then
    fail "$other is already on this machine, so the app would not install it"
  fi
done
helper_label="com.lastdb.lastcorp.provider-host"
# One checksum over the shell files that exist. A missing file adds nothing.
shell_names=".zshrc .zprofile .zshenv .bash_profile .bashrc .profile"
shell_kept="$(mktemp -d "${RUNNER_TEMP:-/tmp}/shell-before.XXXXXX")"
for name in $shell_names; do cp "$HOME/$name" "$shell_kept/$name" 2>/dev/null || true; done
# Which startup file changed, and how. Google's installer for Antigravity ends with
# `agy install`, which adds its own PATH line to a startup file and offers no way to skip it
# from the installer; that line alone is let through. With "antigravity" it prints that line's
# file instead.
shell_changes() {
  /usr/bin/python3 - "$HOME" "$shell_kept" "${1:-other}" $shell_names <<'PY'
import os, sys
home, kept, want, names = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4:]
def lines(path):
    try:
        return open(path, errors="replace").read().splitlines()
    except OSError:
        return []
theirs = {"# Added by Antigravity CLI installer", 'export PATH="%s/.local/bin:$PATH"' % home}
for name in names:
    old, new = lines(os.path.join(kept, name)), lines(os.path.join(home, name))
    added = [l for l in new if l.strip() and l not in old]
    gone = [l for l in old if l.strip() and l not in new]
    other = [l for l in added if l not in theirs]
    if want == "antigravity":
        if any(l in theirs for l in added):
            print("~/" + name)
    elif other or gone:
        print("~/%s: new %r, gone %r" % (name, other[:6], gone[:6]))
PY
}
if [ -e "$HOME/Library/LaunchAgents/$helper_label.plist" ]; then
  fail "the helper is already installed on this machine"
fi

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

echo "== the published files, on a local address =="
# Every start of the app in this proof reads its updates here and not from the public
# release, so that a build published meanwhile cannot replace the bundle under test. The
# checks on a download are the same for both addresses.
feed="$out/feed"
updates="http://127.0.0.1:3199"
mkdir -p "$feed"
if [ -n "$same_zip" ] && [ -f "$(dirname "$same_zip")/latest.json" ]; then
  cp "$same_zip" "$(dirname "$same_zip")/latest.json" "$feed/"
fi
python3 -m http.server 3199 --bind 127.0.0.1 --directory "$feed" > "$out/feed.log" 2>&1 &
feed_pid=$!
trap 'kill "$feed_pid" 2>/dev/null || true' EXIT
for _ in $(seq 1 20); do
  curl -fsS -m 2 "$updates/" -o /dev/null 2>/dev/null && break
  sleep 1
done
curl -fsS -m 2 "$updates/" -o /dev/null || fail "the local address for updates does not answer"

echo "== start it as a double-click does =="
started="$(date +%s)"
open -n "$app" --env LASTCORP_DESKTOP_AUTORUN=1 --env LASTCORP_DESKTOP_AUTORUN_AI=codex,claude,agy,grok --env "LASTCORP_DESKTOP_STATUS_FILE=$status" --env "LASTCORP_DESKTOP_UPDATE_URL=$updates"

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
for step in lastdb_installed bun_installed app_set_up notices_acknowledged helper_installed codex_installed claude_installed agy_installed grok_installed sign_in_started ai_skipped company_serving; do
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

# Bun: the release the app names, in the folder Bun's own installer uses, and no shell file.
bun_version="$(jq -r '.bun_installed' "$status")"
[ "$("$HOME/.bun/bin/bun" --version)" = "$bun_version" ] || fail "the app reports Bun $bun_version but ~/.bun/bin/bun is another version or missing"
[ -z "$(shell_changes)" ] || fail "the first run changed a shell file: $(shell_changes)"

# The helper that runs model turns: a login service that runs the installed LastCorp.
jq -e '.helper == "running"' "$status" >/dev/null || fail "the app does not report a running helper: $(jq -c '{helper, steps}' "$status")"
launchctl print "gui/$(id -u)/$helper_label" > "$out/helper-launchd.log" 2>&1 || fail "launchd has no service $helper_label"
grep -q 'state = running' "$out/helper-launchd.log" || fail "the helper's login service does not run"
apps="$HOME/.local/share/lastdb-apps"
"$apps/lastcorp/current/source/dist/lastcorp" provider-host status --data-dir "$apps/lastcorp/data" > "$out/helper-status.json" ||
  fail "the installed LastCorp cannot reach its helper"
jq -e '.provider_host == "running" and .accepting == true and .matching_binary == true' "$out/helper-status.json" >/dev/null ||
  fail "the helper does not run the installed LastCorp: $(jq -c . "$out/helper-status.json")"
helper_pid="$(jq -r '.pid' "$out/helper-status.json")"
helper_now() {
  { "$apps/lastcorp/current/source/dist/lastcorp" provider-host status --data-dir "$apps/lastcorp/data" 2>/dev/null || true; } |
    jq -r 'select(.provider_host == "running" and .accepting == true) | .pid'
}
helper="the app installed it as a login service; it runs the installed LastCorp (PID $helper_pid)"

# Codex: installed by OpenAI's installer, signed by OpenAI, and without a sign-in.
codex="$HOME/.local/bin/codex"
[ -x "$codex" ] || fail "OpenAI's installer left no codex in ~/.local/bin"
codex_version="$("$codex" --version 2>/dev/null | head -n 1)"
[ -n "$codex_version" ] || fail "the installed codex does not start"
codesign --verify --strict \
  -R='anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "2DC432GLL2"' \
  "$(/usr/bin/python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$codex")" || fail "the installed codex is not signed by OpenAI"
# The app pressed its own sign-in button: Codex's sign-in ran without a terminal and offered
# a page. Nobody signed in, so the app said not now. The log stays on the runner.
login_log="$HOME/Library/Logs/com.edgevector.lastcorp.desktop/codex-login.log"
grep -q 'https://' "$login_log" || fail "Codex's sign-in offered no page: $(wc -c < "$login_log" 2>/dev/null) bytes in its log"
sign_in_host="$(grep -o 'https://[^/ ]*' "$login_log" | head -n 1)"
if "$codex" login status >/dev/null 2>&1; then fail "Codex reports a sign-in that nobody made"; fi
pgrep -f "$codex login" >/dev/null && fail "Codex's sign-in still runs after not now"
jq -e '.ai == "skipped"' "$status" >/dev/null || fail "the app does not report that the sign-in was left for later: $(jq -c '{ai, steps}' "$status")"
[ -z "$(shell_changes)" ] || fail "installing an AI program changed a shell file: $(shell_changes)"
ai="the app ran OpenAI's installer ($codex_version, signed by OpenAI) and started Codex's sign-in, which offered a page on $sign_in_host; nobody signed in, and Not now went on to the page"

# The other three programs. The page offers them when the installed LastCorp can run turns
# with them; the machine pressed them all the same, to show that each maker's installer and
# sign-in command work from this app on a Mac that never had them.
jq -e '.ai_programs == ["codex", "claude", "agy", "grok"]' "$status" >/dev/null || fail "the page offers programs that this LastCorp cannot use: $(jq -c '.ai_programs' "$status")"
others=""
for entry in "claude:Q6L2SF6YDW:Anthropic" "agy:EQHXZ8M8AV:Google" "grok:5Y6N3AJ54S:xAI"; do
  name="${entry%%:*}"; rest="${entry#*:}"; team="${rest%%:*}"; maker="${rest#*:}"
  file=""
  for place in "$HOME/.local/bin/$name" "$HOME/.grok/bin/$name" "/opt/homebrew/bin/$name"; do
    if [ -x "$place" ]; then file="$place"; break; fi
  done
  [ -n "$file" ] || fail "$maker's installer left no $name where LastCorp looks for it"
  codesign --verify --strict \
    -R="anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"$team\"" \
    "$(/usr/bin/python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$file")" || fail "the installed $name is not signed by $maker"
  log="$HOME/Library/Logs/com.edgevector.lastcorp.desktop/$name-login.log"
  [ -f "$log" ] || fail "the app did not start the sign-in of $name"
  pgrep -f "$file " >/dev/null && fail "the sign-in of $name still runs after not now"
  others="$others $name (signed by $maker; its sign-in wrote $(wc -c < "$log" | tr -d ' ') bytes)"
done
ai="$ai. It also ran the installers and started the sign-ins of:$others"
agy_line="$(shell_changes antigravity | tr '\n' ' ')"
if [ -n "$agy_line" ]; then ai="$ai. Google's installer added its PATH line to $agy_line; no other shell file changed"; fi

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

echo "== the app looks for a newer build and finds none =="
for _ in $(seq 1 30); do
  jq -e '.update.state != "starting"' "$status" >/dev/null 2>&1 && break
  sleep 2
done
if [ "$signing" = "ad hoc" ]; then
  jq -e '.update.state == "off"' "$status" >/dev/null || fail "an ad-hoc build must not update itself: $(jq -c '.update' "$status")"
  current="updates are off for an ad-hoc build"
else
  jq -e '.update.state == "current" and .update.checks == 1 and .update.build != null and .update.automatic == true' "$status" >/dev/null ||
    fail "the app did not find itself up to date: $(jq -c '.update' "$status")"
  jq -e --slurpfile latest "$feed/latest.json" '.update.build == $latest[0].build' "$status" >/dev/null ||
    fail "the app's build number is not the one latest.json names: $(jq -c '.update' "$status")"
  current="build $(jq -r '.update.build' "$status") read latest.json and found itself up to date"
fi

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
# The second start of the server finds the helper and leaves it as it is.
jq -e '.helper == "running" and .ai == "skipped" and ([.steps[] | select(. == "helper_installed")] | length) == 1 and ([.steps[] | select(. == "sign_in_started")] | length) == 4' "$status" >/dev/null ||
  fail "the second start did not leave the helper alone: $(jq -c '{helper, steps}' "$status")"
[ "$(helper_now)" = "$helper_pid" ] || fail "the helper is not the same process after the app started its server again"
restart="the app started it again while its window was closed, and left the helper running"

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
[ "$(helper_now)" = "$helper_pid" ] || fail "the helper stopped when the app quit"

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
open -n "$app" --env "LASTCORP_DESKTOP_STATUS_FILE=$status2" --env "LASTCORP_DESKTOP_UPDATE_URL=$updates"
for _ in $(seq 1 90); do
  state="$(jq -r '.state // "none"' "$status2" 2>/dev/null || echo none)"
  case "$state" in
    ready) break ;;
    failed) fail "with LastCorp already running the app reported: $(jq -r '.error // "no detail"' "$status2")" ;;
  esac
  sleep 2
done
jq -e '.helper == null and .ai == null' "$status2" >/dev/null || fail "the app touched the helper or asked for a sign-in for a LastCorp it did not start"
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

updated="not exercised: an ad-hoc build has no older build with the same signature"
choices="$updated"
self_restart="$updated"
if [ "$signing" != "ad hoc" ]; then
  echo "== an older build finds the bundle under test, keeps it ready while its window is in front and installs it when it quits =="
  [ -f "$previous_zip" ] || fail "the older build for the update proof is missing"
  [ -f "$feed/LastCorp.app.zip" ] && [ -f "$feed/latest.json" ] || fail "the update proof needs the zip and its latest.json"
  for _ in $(seq 1 20); do
    pgrep -x lastcorp-desktop >/dev/null || break
    sleep 1
  done
  pgrep -x lastcorp-desktop >/dev/null && fail "the app of the earlier checks still runs"
  new_build="$(jq -r '.build' "$feed/latest.json")"
  new_hash="$(cdhash "$app")"
  place="$out/installed"
  installed="$place/LastCorp.app"
  # Put the older build where a person keeps the app.
  place_older() {
    rm -rf "$place"
    mkdir -p "$place"
    ditto -x -k "$previous_zip" "$place"
    codesign --verify --deep --strict "$installed" || fail "the older build's code signature does not verify"
    [ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$installed/Contents/Info.plist")" = "1" ] ||
      fail "the older build does not have build number 1"
    [ "$(cdhash "$installed")" != "$new_hash" ] || fail "the older build is the bundle under test"
  }
  # Wait until the older build reports that the newer one is downloaded and checked.
  wait_ready() {
    local file="$1"
    for _ in $(seq 1 90); do
      case "$(jq -r '.update.state // "none"' "$file" 2>/dev/null || echo none)" in
        ready) return 0 ;;
        off | failed) fail "the older build did not take the update: $(jq -c '.update' "$file")" ;;
      esac
      sleep 2
    done
    fail "the older build found no update: $(jq -c '.update' "$file" 2>/dev/null)"
  }
  leftovers() { find "$place" -maxdepth 1 -name '.LastCorp.app.*' | wc -l | tr -d ' '; }

  bring_forward() {
    osascript -e 'tell application id "com.edgevector.lastcorp.desktop" to activate' >/dev/null 2>&1 || fail "could not bring the app forward"
  }
  place_older
  status3="$out/status-update.json"
  open -n "$installed" --env "LASTCORP_DESKTOP_STATUS_FILE=$status3" --env "LASTCORP_DESKTOP_UPDATE_URL=$updates"
  bring_forward
  wait_ready "$status3"
  # The owner is at the window, so the build that is ready waits: longer than the updater's
  # look at the window, the same process still runs the older build.
  waiting_pid="$(pgrep -x lastcorp-desktop | head -1 || true)"
  sleep 40
  [ -n "$waiting_pid" ] && [ "$(pgrep -x lastcorp-desktop | head -1 || true)" = "$waiting_pid" ] ||
    fail "the app restarted while its window was in front: $(jq -c '.update' "$status3" 2>/dev/null)"
  jq -e --argjson build "$new_build" '.update.build == 1 and .update.ready_build == $build' "$status3" >/dev/null ||
    fail "the older build reports the wrong builds: $(jq -c '.update' "$status3")"
  # What's new shows the notes inside the checked bundle: every version above the older build's.
  new_version="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$app/Contents/Info.plist")"
  first_note="$(sed -n '/^- /{s///p;q;}' "$app/Contents/Resources/CHANGES.md")"
  [ -n "$first_note" ] || fail "the bundle under test holds no notes"
  jq -e --arg version "$new_version" --arg note "$first_note" \
    '.update.version == "0.0.1" and .update.ready_version == $version and (.update.ready_notes | contains("Version " + $version) and contains($note))' "$status3" >/dev/null ||
    fail "the older build does not report the notes of the newer one: $(jq -c '.update' "$status3")"
  [ "$(cdhash "$installed")" != "$new_hash" ] || fail "the running app was replaced before it quit"
  osascript -e 'tell application id "com.edgevector.lastcorp.desktop" to quit' >/dev/null 2>&1 || fail "could not quit the older build"
  for _ in $(seq 1 30); do
    pgrep -x lastcorp-desktop >/dev/null || break
    sleep 1
  done
  pgrep -x lastcorp-desktop >/dev/null && fail "the older build did not quit"
  [ "$(cdhash "$installed")" = "$new_hash" ] || fail "quitting did not install the newer build: $(cat "$HOME/Library/Logs/com.edgevector.lastcorp.desktop/update.log" 2>/dev/null)"
  codesign --verify --deep --strict "$installed" || fail "the installed build's code signature does not verify"
  xcrun stapler validate "$installed" >/dev/null || fail "the installed build lost its notarization ticket"
  [ "$(leftovers)" = "0" ] || fail "the update left files beside the app: $(ls -A "$place")"
  sleep 3
  pgrep -x lastcorp-desktop >/dev/null && fail "the app started again after a plain quit"

  echo "== the window is behind another app, then put away: the older build restarts itself as the newer one =="
  # Wait until another process than $1 runs the bundle under test from the installed place.
  wait_restarted() {
    local before="$1" now_pid
    for _ in $(seq 1 240); do
      now_pid="$(pgrep -x lastcorp-desktop | head -1 || true)"
      if [ -n "$now_pid" ] && [ "$now_pid" != "$before" ] && [ "$(cdhash "$installed" 2>/dev/null || true)" = "$new_hash" ]; then
        echo "$now_pid"
        return 0
      fi
      sleep 0.5
    done
    return 1
  }
  front_app() { lsappinfo info -only bundleid "$(lsappinfo front)" 2>/dev/null | sed -n 's/.*="\([^"]*\)".*/\1/p'; }
  quit_app() {
    osascript -e 'tell application id "com.edgevector.lastcorp.desktop" to quit' >/dev/null 2>&1 || pkill -x lastcorp-desktop || true
    for _ in $(seq 1 30); do
      pgrep -x lastcorp-desktop >/dev/null || return 0
      sleep 1
    done
    fail "the app did not quit"
  }
  place_older
  status7="$out/status-self-restart.json"
  open -n "$installed" --env "LASTCORP_DESKTOP_STATUS_FILE=$status7" --env "LASTCORP_DESKTOP_UPDATE_URL=$updates"
  bring_forward
  wait_ready "$status7"
  behind_pid="$(pgrep -x lastcorp-desktop | head -1 || true)"
  osascript -e 'tell application "Finder" to activate' >/dev/null 2>&1 || fail "could not bring Finder forward"
  wait_restarted "$behind_pid" >/dev/null ||
    fail "the older build did not restart itself behind another app: $(jq -c '.update' "$status7" 2>/dev/null) $(cat "$HOME/Library/Logs/com.edgevector.lastcorp.desktop/update.log" 2>/dev/null)"
  sleep 5
  [ "$(front_app)" != "com.edgevector.lastcorp.desktop" ] || fail "the app that restarted itself came in front of the other app"
  [ "$(ui 'count windows')" = "1" ] || fail "the app that restarted itself behind another app shows no window: $(ui 'count windows')"
  [ "$(leftovers)" = "0" ] || fail "the app's own restart left files beside the app: $(ls -A "$place")"
  quit_app

  place_older
  status8="$out/status-self-restart-away.json"
  open -n "$installed" --env "LASTCORP_DESKTOP_STATUS_FILE=$status8" --env "LASTCORP_DESKTOP_UPDATE_URL=$updates"
  bring_forward
  wait_ready "$status8"
  away_pid="$(pgrep -x lastcorp-desktop | head -1 || true)"
  clicked="$(ui 'click (first button of window 1 whose subrole is "AXCloseButton")')" ||
    fail "could not click the window's close button: $clicked"
  wait_restarted "$away_pid" >/dev/null ||
    fail "the older build did not restart itself with its window put away: $(jq -c '.update' "$status8" 2>/dev/null)"
  # The app that starts again gets the same environment, so it reports to the same file. It
  # reports its window only once its page is up, so the window is counted from outside.
  for _ in $(seq 1 45); do
    jq -e --argjson build "$new_build" '.update.build == $build' "$status8" >/dev/null 2>&1 && break
    sleep 2
  done
  jq -e --argjson build "$new_build" '.update.build == $build' "$status8" >/dev/null ||
    fail "the newer build does not report itself: $(jq -c '.update' "$status8" 2>/dev/null)"
  jq -e '.native.window_closed != true or .native.connected == true' "$status8" >/dev/null ||
    fail "the newer build reports a closed window before its page: $(jq -c '.native' "$status8")"
  [ "$(ui 'count windows')" = "0" ] || fail "the app that restarted itself showed its window again: $(ui 'count windows')"
  quit_app
  self_restart="with a build ready and its window in front, build 1 kept running for 40 s; behind Finder it restarted itself as build $new_build, behind Finder and with its window; with its window put away it restarted itself and showed no window"

  echo "== Restart to update, with a newer build published after the download: one restart ends on the newest =="
  # The address offers a middle build first (build 2) and the bundle under test from the
  # second read on. The older build downloads the middle one. Restart to update reads the
  # address once more, so it must install the bundle under test and never the middle build.
  middle_zip="$(dirname "$previous_zip")/LastCorp-middle.app.zip"
  [ -f "$middle_zip" ] || fail "the middle build for the update proof is missing"
  steps="$out/feed-steps"
  mkdir -p "$steps/unpacked"
  cp "$feed/LastCorp.app.zip" "$feed/latest.json" "$middle_zip" "$steps/"
  ditto -x -k "$middle_zip" "$steps/unpacked"
  middle_hash="$(cdhash "$steps/unpacked/LastCorp.app")"
  [ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$steps/unpacked/LastCorp.app/Contents/Info.plist")" = "2" ] ||
    fail "the middle build does not have build number 2"
  rm -rf "$steps/unpacked"
  [ "$middle_hash" != "$new_hash" ] || fail "the middle build is the bundle under test"
  jq -n --arg sha256 "$(shasum -a 256 "$middle_zip" | cut -d' ' -f1)" \
    '{build: 2, commit: "middle", archive: "LastCorp-middle.app.zip", sha256: $sha256}' > "$steps/latest-middle.json"
  cat > "$out/feed-steps.py" <<'PY'
import functools
import http.server
import sys

first = True


class Steps(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        global first
        if self.path == "/latest.json" and first:
            first = False
            self.path = "/latest-middle.json"
        return super().do_GET()


http.server.ThreadingHTTPServer(
    ("127.0.0.1", 3198), functools.partial(Steps, directory=sys.argv[1])
).serve_forever()
PY
  python3 "$out/feed-steps.py" "$steps" > "$out/feed-steps.log" 2>&1 &
  steps_pid=$!
  trap 'kill "$feed_pid" "$steps_pid" 2>/dev/null || true' EXIT
  for _ in $(seq 1 20); do
    # Any answer will do, and this read must not be the first read of latest.json.
    curl -s -m 2 -o /dev/null http://127.0.0.1:3198/SHA256SUMS && break
    sleep 0.5
  done
  place_older
  status4="$out/status-restart.json"
  open -n "$installed" --env LASTCORP_DESKTOP_AUTORUN=1 --env "LASTCORP_DESKTOP_STATUS_FILE=$status4" --env "LASTCORP_DESKTOP_UPDATE_URL=http://127.0.0.1:3198"
  older_pid=""
  for _ in $(seq 1 30); do
    older_pid="$(pgrep -x lastcorp-desktop | head -1 || true)"
    [ -n "$older_pid" ] && break
    sleep 1
  done
  [ -n "$older_pid" ] || fail "the older build did not start"
  restarted=""
  for _ in $(seq 1 240); do
    now_hash="$(cdhash "$installed" 2>/dev/null || true)"
    [ "$now_hash" != "$middle_hash" ] || fail "Restart to update installed the middle build, and a newer one was published"
    now_pid="$(pgrep -x lastcorp-desktop | head -1 || true)"
    if [ -n "$now_pid" ] && [ "$now_pid" != "$older_pid" ] && [ "$now_hash" = "$new_hash" ]; then
      restarted="$now_pid"
      break
    fi
    sleep 0.5
  done
  [ -n "$restarted" ] || fail "the older build did not restart as the newer one: $(jq -c '.update' "$status4" 2>/dev/null) $(cat "$HOME/Library/Logs/com.edgevector.lastcorp.desktop/update.log" 2>/dev/null)"
  # The status file holds the older build's last report, or already a report of the newer
  # build: the app that starts again gets the same environment. The newer build's first
  # report comes before its updater has read its own build number, so wait for that number.
  from_ready='(.update.build == 1 and .update.state == "ready" and .update.ready_build == $build) or .update.build == $build'
  for _ in $(seq 1 45); do
    jq -e --argjson build "$new_build" "$from_ready" "$status4" >/dev/null 2>&1 && break
    sleep 2
  done
  jq -e --argjson build "$new_build" "$from_ready" "$status4" >/dev/null ||
    fail "the restart did not come from a ready update: $(jq -c '.update' "$status4")"
  # The older build downloaded both builds, and read the address twice before it quit.
  grep -q 'GET /LastCorp-middle.app.zip' "$out/feed-steps.log" || fail "the older build did not download the middle build first"
  grep -q 'GET /LastCorp.app.zip' "$out/feed-steps.log" || fail "the older build did not download the newest build"
  [ "$(grep -c 'GET /latest.json' "$out/feed-steps.log")" -ge 2 ] || fail "Restart to update did not read latest.json once more"
  running_from="$(ps -o comm= -p "$restarted" || true)"
  case "$running_from" in
    */installed/LastCorp.app/Contents/MacOS/*) ;;
    *) fail "the app that runs after the restart is not the installed one: $running_from" ;;
  esac
  [ "$(leftovers)" = "0" ] || fail "the restart left files beside the app: $(ls -A "$place")"
  screencapture -x "$out/window-updated.png" 2>/dev/null || true
  osascript -e 'tell application id "com.edgevector.lastcorp.desktop" to quit' >/dev/null 2>&1 || pkill -x lastcorp-desktop || true
  for _ in $(seq 1 20); do
    pgrep -x lastcorp-desktop >/dev/null || break
    sleep 1
  done
  kill "$steps_pid" 2>/dev/null || true
  updated="build 1 downloaded and checked build $new_build and reports its notes (version $new_version); a quit installed it; with build 2 downloaded and build $new_build published after it, Restart to update installed build $new_build in one restart and started it"

  # The owner's two choices are a file in the app's settings folder. The menu lines write it.
  settings="$HOME/Library/Application Support/com.edgevector.lastcorp.desktop/update.json"
  mkdir -p "$(dirname "$settings")"
  # Start the older build with these choices, give it time for more than one first check, and
  # require the state. Then quit and require that the older build is still the one installed.
  with_choices() {
    local choices="$1" file="$2" want="$3"
    place_older
    printf '%s\n' "$choices" > "$settings"
    open -n "$installed" --env "LASTCORP_DESKTOP_STATUS_FILE=$file" --env "LASTCORP_DESKTOP_UPDATE_URL=$updates"
    for _ in $(seq 1 60); do
      [ "$(jq -r '.update.state // "none"' "$file" 2>/dev/null || echo none)" = "$want" ] && break
      sleep 1
    done
    sleep 25
    [ "$(jq -r '.update.state' "$file")" = "$want" ] || fail "the older build is not '$want' with $choices: $(jq -c '.update' "$file" 2>/dev/null)"
    older_hash="$(cdhash "$installed")"
    osascript -e 'tell application id "com.edgevector.lastcorp.desktop" to quit' >/dev/null 2>&1 || fail "could not quit the older build"
    for _ in $(seq 1 30); do
      pgrep -x lastcorp-desktop >/dev/null || break
      sleep 1
    done
    pgrep -x lastcorp-desktop >/dev/null && fail "the older build did not quit"
    [ "$(cdhash "$installed")" = "$older_hash" ] && [ "$older_hash" != "$new_hash" ] || fail "the older build was replaced with $choices"
    [ "$(leftovers)" = "0" ] || fail "files were left beside the app: $(ls -A "$place")"
  }
  reads() { grep -c 'GET /latest.json' "$out/feed.log" || true; }

  echo "== updates turned off: the older build does not look for a newer one =="
  reads_before="$(reads)"
  status5="$out/status-off.json"
  with_choices '{"automatic": false, "skipped": null}' "$status5" off
  jq -e '.update.automatic == false and .update.checks == 0 and .update.ready_build == null' "$status5" >/dev/null ||
    fail "updates are off, and the app reports: $(jq -c '.update' "$status5")"
  [ "$(reads)" = "$reads_before" ] || fail "the app read latest.json while updates were off"

  echo "== a skipped build: the older build sees it and leaves it =="
  status6="$out/status-skipped.json"
  with_choices "{\"automatic\": true, \"skipped\": $new_build}" "$status6" skipped
  jq -e --argjson build "$new_build" '.update.automatic == true and .update.skipped_build == $build and .update.ready_build == null and .update.checks == 1' "$status6" >/dev/null ||
    fail "build $new_build is skipped, and the app reports: $(jq -c '.update' "$status6")"
  [ "$(reads)" -gt "$reads_before" ] || fail "the app did not read latest.json with a skipped build"
  [ ! -e "$HOME/Library/Caches/com.edgevector.lastcorp.desktop/update/$new_build" ] || fail "the skipped build was downloaded"
  rm -f "$settings"
  choices="with updates turned off build 1 read nothing and stayed; with build $new_build skipped it read latest.json, downloaded nothing and stayed"
fi

kill "$feed_pid" 2>/dev/null || true
trap - EXIT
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
  echo "| Bun | not installed before; the app installed $bun_version in \`~/.bun/bin\` and changed no shell file |"
  echo "| Helper that runs model turns | $helper |"
  echo "| Apple's developer tools | already on the runner; the step that asks for them did not run |"
  echo "| Codex and the sign-in to ChatGPT | $ai |"
  echo "| An employee's turn | not exercised: nobody can sign in to ChatGPT on a runner |"
  echo "| Around the page | $around |"
  echo "| Window closed | $closed |"
  echo "| The app's server stopped | $restart |"
  echo "| Quit | $quit; LastDB still running |"
  echo "| LastCorp already running | $attach |"
  echo "| That server restarted | $reconnect |"
  echo "| Looking for a newer build | $current |"
  echo "| An older build updates itself | $updated |"
  echo "| An older build restarts itself | $self_restart |"
  echo "| Updates turned off, and a skipped build | $choices |"
  echo "| Notification for new mail | not exercised: a new company has no mail to the owner |"
  echo "| Time from launch to the page | ${took}s |"
} >> "$summary"
echo "passed in ${took}s"
