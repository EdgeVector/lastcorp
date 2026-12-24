#!/usr/bin/env bash
# Sign the desktop bundle with the Developer ID, notarize it and staple the ticket. With a
# second argument, also build the disk image that holds the bundle (scripts/desktop-dmg.sh)
# and sign, notarize and staple that too.
#
# Usage: desktop-sign.sh <LastCorp.app> [<LastCorp.dmg> [<LastCorp-previous.app.zip>]]
#
# With a third argument it also writes two older builds for the update proof. Neither is
# ever published.
#   <LastCorp-previous.app.zip>  The same bundle with build number 1, signed with the same
#                                Developer ID and not notarized. The proof starts it.
#   LastCorp-middle.app.zip      Beside it: build number 2, signed, notarized and stapled, so
#                                that the older build accepts it as an update. The proof
#                                offers it first and the bundle under test after it.
#
# Needs APPLE_CERTIFICATE (base64 PKCS#12), APPLE_CERTIFICATE_PASSWORD, APPLE_SIGNING_IDENTITY,
# APPLE_TEAM_ID, APPLE_ID and APPLE_PASSWORD in the environment. The identity lives in a
# temporary keychain that this script creates and deletes. It prints no secret value and
# runs only on a GitHub Actions runner.
set -euo pipefail

app="$1"
dmg="${2:-}"
previous="${3:-}"
[ "${GITHUB_ACTIONS:-}" = "true" ] || { echo "this script runs only on a GitHub Actions runner" >&2; exit 2; }
[ -d "$app/Contents/MacOS" ] || { echo "not an app bundle: $app" >&2; exit 2; }
for name in APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD APPLE_SIGNING_IDENTITY APPLE_TEAM_ID APPLE_ID APPLE_PASSWORD; do
  [ -n "${!name:-}" ] || { echo "$name is not set" >&2; exit 2; }
done

work="$(mktemp -d "${RUNNER_TEMP:?}/desktop-sign.XXXXXX")"
keychain="$work/sign.keychain-db"
keychain_password="$(openssl rand -hex 32)"
listed=()
while IFS= read -r line; do
  line="${line#"${line%%[![:space:]]*}"}"
  line="${line#\"}"
  line="${line%\"}"
  [ -n "$line" ] && listed+=("$line")
done < <(security list-keychains -d user)

cleanup() {
  security list-keychains -d user -s ${listed[@]+"${listed[@]}"} >/dev/null 2>&1 || true
  security delete-keychain "$keychain" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

echo "== import the Developer ID identity into a temporary keychain =="
(umask 077 && printf '%s' "$APPLE_CERTIFICATE" | tr -d '[:space:]' | base64 --decode > "$work/identity.p12")
security create-keychain -p "$keychain_password" "$keychain"
security set-keychain-settings -lut 7200 "$keychain"
security unlock-keychain -p "$keychain_password" "$keychain"
security import "$work/identity.p12" -k "$keychain" -P "$APPLE_CERTIFICATE_PASSWORD" -f pkcs12 \
  -T /usr/bin/codesign -T /usr/bin/security >/dev/null
rm -f "$work/identity.p12"
security set-key-partition-list -S "apple-tool:,apple:,codesign:" -s -k "$keychain_password" "$keychain" >/dev/null
security list-keychains -d user -s "$keychain" ${listed[@]+"${listed[@]}"}
security find-identity -v -p codesigning "$keychain" | grep -qF "$APPLE_SIGNING_IDENTITY" ||
  { echo "the imported certificate does not hold the configured signing identity" >&2; exit 1; }

echo "== sign with the hardened runtime and a secure timestamp =="
# The bundle holds one program. Any other program inside it is signed first, so that the
# seal on the bundle covers signed code only.
main="$app/Contents/MacOS/$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$app/Contents/Info.plist")"
while IFS= read -r -d '' file; do
  [ "$file" = "$main" ] && continue
  if file -b "$file" | grep -q '^Mach-O'; then
    codesign --force --options runtime --timestamp --keychain "$keychain" --sign "$APPLE_SIGNING_IDENTITY" "$file"
  fi
done < <(find "$app/Contents" -type f -print0)
codesign --force --options runtime --timestamp --keychain "$keychain" --sign "$APPLE_SIGNING_IDENTITY" "$app"
codesign --verify --deep --strict --verbose=2 "$app"
details="$(codesign --display --verbose=4 "$app" 2>&1)"
echo "$details" | grep -q 'flags=.*runtime' || { echo "the bundle lacks the hardened runtime" >&2; exit 1; }
echo "$details" | grep -q '^Timestamp=' || { echo "the bundle lacks a secure timestamp" >&2; exit 1; }
echo "$details" | grep -qF "TeamIdentifier=$APPLE_TEAM_ID" || { echo "the bundle is not signed by the configured team" >&2; exit 1; }

# Send one file to Apple's notary service and wait for the verdict. Sets $submission.
notarize() {
  local file="$1" verdict notary_exit
  set +e
  xcrun notarytool submit "$file" --apple-id "$APPLE_ID" --password "$APPLE_PASSWORD" \
    --team-id "$APPLE_TEAM_ID" --wait --timeout 1500s --output-format json > "$work/verdict.json" 2> "$work/notary.err"
  notary_exit=$?
  set -e
  submission="$(jq -r '.id // empty' "$work/verdict.json" 2>/dev/null || true)"
  verdict="$(jq -r '.status // empty' "$work/verdict.json" 2>/dev/null || true)"
  echo "notary submission ${submission:-none}: ${verdict:-no verdict}"
  if [ "$notary_exit" -ne 0 ] || [ "$verdict" != "Accepted" ]; then
    if [ -n "$submission" ]; then
      xcrun notarytool log "$submission" --apple-id "$APPLE_ID" --password "$APPLE_PASSWORD" --team-id "$APPLE_TEAM_ID" || true
    fi
    jq -r '.message // empty' "$work/verdict.json" 2>/dev/null >&2 || true
    cat "$work/notary.err" >&2 || true
    echo "Apple did not accept the notarization submission" >&2
    exit 1
  fi
}

echo "== notarize =="
ditto -c -k --keepParent "$app" "$work/notarize.zip"
notarize "$work/notarize.zip"

echo "== staple the ticket and ask Gatekeeper =="
xcrun stapler staple "$app"
xcrun stapler validate "$app"
codesign --verify --deep --strict --verbose=2 "$app"
assessment="$(spctl -a -vv "$app" 2>&1)" || { echo "$assessment" >&2; echo "Gatekeeper does not accept the bundle" >&2; exit 1; }
echo "$assessment"
echo "$assessment" | grep -q 'source=Notarized Developer ID' ||
  { echo "Gatekeeper does not report a notarized Developer ID bundle" >&2; exit 1; }
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  echo "Signing: Developer ID with the hardened runtime, notarized (submission ${submission}) and stapled. Gatekeeper: accepted, Notarized Developer ID." >> "$GITHUB_STEP_SUMMARY"
fi

[ -n "$dmg" ] || exit 0

echo "== build the disk image from the stapled bundle, sign and notarize it =="
bash "$(dirname "$0")/desktop-dmg.sh" "$app" "$dmg"
codesign --force --timestamp --keychain "$keychain" --sign "$APPLE_SIGNING_IDENTITY" "$dmg"
codesign --verify --verbose=2 "$dmg"
codesign --display --verbose=4 "$dmg" 2>&1 | grep -qF "TeamIdentifier=$APPLE_TEAM_ID" ||
  { echo "the disk image is not signed by the configured team" >&2; exit 1; }
notarize "$dmg"
xcrun stapler staple "$dmg"
xcrun stapler validate "$dmg"
assessment="$(spctl -a -t open --context context:primary-signature -vv "$dmg" 2>&1)" ||
  { echo "$assessment" >&2; echo "Gatekeeper does not accept the disk image" >&2; exit 1; }
echo "$assessment"
echo "$assessment" | grep -q 'source=Notarized Developer ID' ||
  { echo "Gatekeeper does not report a notarized Developer ID disk image" >&2; exit 1; }
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  echo "Disk image: signed with the Developer ID, notarized (submission ${submission}) and stapled. Gatekeeper: accepted, Notarized Developer ID." >> "$GITHUB_STEP_SUMMARY"
fi

[ -n "$previous" ] || exit 0

echo "== an older build for the update proof: build number 1, version 0.0.1, the same signature =="
older="$work/previous/LastCorp.app"
mkdir -p "$work/previous"
ditto "$app" "$older"
/usr/libexec/PlistBuddy -c 'Set :CFBundleVersion 1' "$older/Contents/Info.plist"
# A lower version too, so the notes of every version in the newer bundle are news to it.
/usr/libexec/PlistBuddy -c 'Set :CFBundleShortVersionString 0.0.1' "$older/Contents/Info.plist"
# The stapled ticket is for the notarized bundle, not for this one.
rm -f "$older/Contents/CodeResources"
# The programs inside keep their signatures. The seal on the bundle is made again, because
# Info.plist changed.
codesign --force --options runtime --timestamp --keychain "$keychain" --sign "$APPLE_SIGNING_IDENTITY" "$older"
codesign --verify --deep --strict --verbose=2 "$older"
codesign --display --verbose=4 "$older" 2>&1 | grep -qF "TeamIdentifier=$APPLE_TEAM_ID" ||
  { echo "the older build is not signed by the configured team" >&2; exit 1; }
ditto -c -k --keepParent "$older" "$previous"

echo "== a middle build for the update proof: build number 2, notarized =="
middle="$work/middle/LastCorp.app"
mkdir -p "$work/middle"
ditto "$app" "$middle"
/usr/libexec/PlistBuddy -c 'Set :CFBundleVersion 2' "$middle/Contents/Info.plist"
/usr/libexec/PlistBuddy -c 'Set :CFBundleShortVersionString 0.0.2' "$middle/Contents/Info.plist"
rm -f "$middle/Contents/CodeResources"
codesign --force --options runtime --timestamp --keychain "$keychain" --sign "$APPLE_SIGNING_IDENTITY" "$middle"
codesign --verify --deep --strict --verbose=2 "$middle"
ditto -c -k --keepParent "$middle" "$work/middle.zip"
notarize "$work/middle.zip"
xcrun stapler staple "$middle"
spctl -a -vv "$middle" 2>&1 | grep -q 'source=Notarized Developer ID' ||
  { echo "Gatekeeper does not report a notarized Developer ID middle build" >&2; exit 1; }
ditto -c -k --keepParent "$middle" "$(dirname "$previous")/LastCorp-middle.app.zip"
