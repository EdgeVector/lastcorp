#!/bin/bash
# Create a simulator owned by this GitHub Actions job. Delay boot on a warm
# cache so simulator startup does not slow down the app build.
set -euo pipefail
: "${GITHUB_OUTPUT:?This script requires the GitHub Actions step output file}"

# The iPhone Duo when the image has one, else a plain iPhone, on the newest runtime that
# supports it and is not newer than the SDK the app is built with.
SDK=$(xcrun --sdk iphonesimulator --show-sdk-version)
CHOICE=$(xcrun simctl list runtimes -j | python3 -c '
import json, sys

def version(text):
    return [int(piece) if piece.isdigit() else 0 for piece in text.split(".")][:2]

sdk = version(sys.argv[1])
rows = [
    row for row in json.load(sys.stdin).get("runtimes", [])
    if row.get("isAvailable") and "iOS" in row.get("name", "") and version(row["version"]) <= sdk
]
rows.sort(key=lambda row: version(row["version"]), reverse=True)
for name in ("iPhone Duo", "iPhone 17", "iPhone 16"):
    for row in rows:
        for device in row.get("supportedDeviceTypes", []):
            if device["name"] == name:
                print(row["identifier"], device["identifier"])
                raise SystemExit
raise SystemExit("no iPhone simulator for SDK " + sys.argv[1])
' "$SDK")
read -r RUNTIME DEVICE <<< "$CHOICE"
echo "runtime $RUNTIME"
echo "device $DEVICE"

UDID=$(xcrun simctl create "LastCorp" "$DEVICE" "$RUNTIME")
printf 'udid=%s\n' "$UDID" >> "$GITHUB_OUTPUT"
echo "simulator $UDID"
