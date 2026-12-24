#!/usr/bin/env bash
# Put the desktop bundle in a disk image: LastCorp.app beside a link to /Applications, so that
# a person drags one onto the other.
#
# Usage: desktop-dmg.sh <LastCorp.app> <LastCorp.dmg>
#
# It only builds the image. scripts/desktop-sign.sh signs and notarizes it.
set -euo pipefail

app="$1"
dmg="$2"
[ -d "$app/Contents/MacOS" ] || { echo "not an app bundle: $app" >&2; exit 2; }

stage="$(mktemp -d "${TMPDIR:-/tmp}/desktop-dmg.XXXXXX")"
trap 'rm -rf "$stage"' EXIT
# ditto keeps the signature and the stapled notarization ticket of the bundle.
ditto "$app" "$stage/LastCorp.app"
ln -s /Applications "$stage/Applications"

rm -f "$dmg"
# hdiutil can fail with "Resource busy" on a busy machine. A later attempt works.
for attempt in 1 2 3; do
  if hdiutil create -volname LastCorp -srcfolder "$stage" -fs HFS+ -format UDZO -ov "$dmg" >/dev/null; then
    hdiutil verify "$dmg" >/dev/null
    echo "built $dmg"
    exit 0
  fi
  echo "hdiutil create failed (attempt $attempt)" >&2
  sleep 5
done
echo "could not build the disk image" >&2
exit 1
