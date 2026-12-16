#!/usr/bin/env bash
# Check the CI-built release asset of this commit, and with `publish` upload it.
#
# Everything but the upload runs on every pull request: the checksum of the
# built binary, the tag name and the summary. Only `publish` talks to the
# GitHub release, and the workflow gives it to a push on main alone.
#
# Usage: release-asset.sh DIR [publish]   (DIR holds lastcorp-darwin-arm64 and SHA256SUMS)
set -euo pipefail

dir="${1:?usage: release-asset.sh DIR [publish]}"
mode="${2:-check}"
sha="${GITHUB_SHA:?GITHUB_SHA is not set}"
tag="build-$sha"

cd "$dir"
sha256sum -c SHA256SUMS
sum="$(cut -d' ' -f1 SHA256SUMS)"

if [ "$mode" != "publish" ]; then
  echo "Checked release asset \`$tag\` (checksum \`$sum\`); a push to main uploads it." >>"${GITHUB_STEP_SUMMARY:-/dev/null}"
  echo "checked $tag $sum"
  exit 0
fi

repo="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is not set}"
if gh release view "$tag" -R "$repo" >/dev/null 2>&1; then
  gh release upload "$tag" -R "$repo" --clobber lastcorp-darwin-arm64 SHA256SUMS
else
  gh release create "$tag" -R "$repo" --target "$sha" \
    --prerelease --latest=false \
    --title "lastcorp build ${sha:0:9}" \
    --notes "darwin-arm64 binary built by ci-required run ${GITHUB_RUN_ID:-} from commit $sha." \
    lastcorp-darwin-arm64 SHA256SUMS
fi
{
  echo "Published release asset \`$tag\` from commit $sha."
  echo "Checksum: \`$sum\`"
} >>"${GITHUB_STEP_SUMMARY:-/dev/null}"
