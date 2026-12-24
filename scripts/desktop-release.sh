#!/usr/bin/env bash
# Publish the desktop download: upload the signed disk image and bundle to the release
# `desktop`, then fetch them back from the public address and compare.
#
# Usage: desktop-release.sh DIR   (DIR holds LastCorp.dmg, LastCorp.app.zip and SHA256SUMS)
#
# The release keeps one tag and each run replaces its files, so these addresses stay the same:
#   https://github.com/<owner>/<repo>/releases/download/desktop/LastCorp.dmg
#   https://github.com/<owner>/<repo>/releases/download/desktop/LastCorp.app.zip
#   https://github.com/<owner>/<repo>/releases/download/desktop/SHA256SUMS
# The workflow runs it only for a Developer ID build of main that passed the first-run proof.
set -euo pipefail

dir="${1:?usage: desktop-release.sh DIR}"
tag="desktop"
repo="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is not set}"
sha="${GITHUB_SHA:?GITHUB_SHA is not set}"
server="${GITHUB_SERVER_URL:-https://github.com}"
version="$(jq -r '.version' desktop/src-tauri/tauri.conf.json)"

cd "$dir"
sha256sum -c SHA256SUMS
for file in LastCorp.dmg LastCorp.app.zip; do
  grep -q "  $file\$" SHA256SUMS || { echo "SHA256SUMS does not list $file" >&2; exit 1; }
done

notes="LastCorp for Mac $version, for Apple Silicon. Signed with the Developer ID and notarized by Apple.

Download LastCorp.dmg, open it and drag LastCorp to Applications. On first start the app sets up LastDB and LastCorp.

Built by run ${GITHUB_RUN_ID:-} from commit $sha. Each build of main replaces these files."
if gh release view "$tag" -R "$repo" >/dev/null 2>&1; then
  # The checksum file goes last, so a reader never sees new sums beside an old file.
  gh release upload "$tag" -R "$repo" --clobber LastCorp.dmg LastCorp.app.zip
  gh release upload "$tag" -R "$repo" --clobber SHA256SUMS
  gh release edit "$tag" -R "$repo" --title "LastCorp for Mac" --notes "$notes" --prerelease=false --latest=false
else
  gh release create "$tag" -R "$repo" --target "$sha" --latest=false \
    --title "LastCorp for Mac" --notes "$notes" \
    LastCorp.dmg LastCorp.app.zip SHA256SUMS
fi

# What a person gets: no token, the public address.
base="$server/$repo/releases/download/$tag"
fetched="$(mktemp -d "${RUNNER_TEMP:-/tmp}/desktop-release.XXXXXX")"
trap 'rm -rf "$fetched"' EXIT
ok=""
for attempt in 1 2 3 4 5 6; do
  if curl -fsSL -o "$fetched/LastCorp.dmg" "$base/LastCorp.dmg" &&
    curl -fsSL -o "$fetched/LastCorp.app.zip" "$base/LastCorp.app.zip" &&
    curl -fsSL -o "$fetched/SHA256SUMS" "$base/SHA256SUMS" &&
    cmp -s "$fetched/LastCorp.dmg" LastCorp.dmg &&
    cmp -s "$fetched/LastCorp.app.zip" LastCorp.app.zip &&
    cmp -s "$fetched/SHA256SUMS" SHA256SUMS; then
    ok="yes"
    break
  fi
  echo "the public files do not match yet (attempt $attempt)" >&2
  sleep 10
done
[ -n "$ok" ] || { echo "the public download does not serve the files of this run" >&2; exit 1; }

{
  echo "### Desktop download published"
  echo
  echo "LastCorp for Mac $version from commit \`$sha\`. The public addresses serve the files of this run:"
  echo
  echo "- $base/LastCorp.dmg"
  echo "- $base/LastCorp.app.zip"
  echo
  echo '```'
  cat SHA256SUMS
  echo '```'
} >>"${GITHUB_STEP_SUMMARY:-/dev/null}"
echo "published $base/LastCorp.dmg"
