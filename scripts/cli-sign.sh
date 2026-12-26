#!/usr/bin/env bash
# Sign the lastcorp command-line binary with the Developer ID, so that every release carries
# the same publisher identity. macOS keeps the owner's answers to privacy questions for that
# identity; a binary the linker signed ad hoc is a new program to macOS in every build.
#
# Without the signing variables the file is left as the linker signed it and the script says
# so. A pull request from a fork runs that way.
#
# Usage: cli-sign.sh FILE
# Env:   APPLE_CERTIFICATE (base64 .p12), APPLE_CERTIFICATE_PASSWORD, APPLE_SIGNING_IDENTITY,
#        APPLE_TEAM_ID; RUNNER_TEMP
set -euo pipefail

file="${1:?usage: cli-sign.sh FILE}"
identifier="com.edgevector.lastcorp"
[ -f "$file" ] || { echo "no file at $file" >&2; exit 2; }

missing=""
for name in APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD APPLE_SIGNING_IDENTITY APPLE_TEAM_ID; do
  [ -n "${!name:-}" ] || missing="$missing $name"
done
if [ -n "$missing" ]; then
  echo "Command-line binary: ad hoc signature. Developer ID signing was skipped because this run cannot read:$missing." |
    tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
  exit 0
fi

work="$(mktemp -d "${RUNNER_TEMP:?}/cli-sign.XXXXXX")"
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

echo "== sign with a secure timestamp =="
codesign --force --timestamp --identifier "$identifier" --keychain "$keychain" \
  --sign "$APPLE_SIGNING_IDENTITY" "$file"
codesign --verify --strict --verbose=2 "$file"
details="$(codesign --display --verbose=4 "$file" 2>&1)"
echo "$details" | grep -qx "Identifier=$identifier" || { echo "the binary lacks the identifier $identifier" >&2; exit 1; }
echo "$details" | grep -q '^Timestamp=' || { echo "the binary lacks a secure timestamp" >&2; exit 1; }
echo "$details" | grep -qF "TeamIdentifier=$APPLE_TEAM_ID" || { echo "the binary is not signed by the configured team" >&2; exit 1; }
# The requirement macOS keeps with a privacy answer: it names the identifier and the team,
# never one build.
requirement="$(codesign --display --requirements - "$file" 2>/dev/null | sed -n 's/^designated => //p')"
echo "$requirement" | grep -qF "identifier \"$identifier\"" || { echo "the designated requirement does not name $identifier" >&2; exit 1; }
if echo "$requirement" | grep -q 'cdhash'; then
  echo "the designated requirement is bound to this one build" >&2
  exit 1
fi
echo "Command-line binary: Developer ID signature, identifier \`$identifier\`." |
  tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
