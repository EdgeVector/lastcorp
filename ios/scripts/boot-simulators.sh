#!/bin/bash
# Create a simulator owned by this GitHub Actions job. Delay boot on a warm
# cache so simulator startup does not slow down the app build.
set -euo pipefail
: "${GITHUB_OUTPUT:?This script requires the GitHub Actions step output file}"

RUNTIME=$(xcrun simctl list runtimes -j | python3 -c '
import json, sys
data = json.load(sys.stdin)
rows = [row for row in data.get("runtimes", []) if row.get("isAvailable") and "iOS" in row.get("name", "")]
if not rows:
    raise SystemExit("no iOS simulator runtime")
def version(row):
    parts = []
    for piece in row.get("version", "0").split("."):
        parts.append(int(piece) if piece.isdigit() else 0)
    return parts
rows.sort(key=version)
print(rows[-1]["identifier"])
')
DEVICE=$(xcrun simctl list devicetypes -j | python3 -c '
import json, sys
data = json.load(sys.stdin)
phones = [row for row in data["devicetypes"] if row["name"].startswith("iPhone")]
if not phones:
    raise SystemExit("no iPhone device type")
prefer = [row for row in phones if row["name"] in ("iPhone 16", "iPhone 17", "iPhone 15")]
print((prefer or phones)[-1]["identifier"])
')
echo "runtime $RUNTIME"
echo "device $DEVICE"

UDID=$(xcrun simctl create "LastCorp" "$DEVICE" "$RUNTIME")
printf 'udid=%s\n' "$UDID" >> "$GITHUB_OUTPUT"
echo "simulator $UDID"
