#!/bin/bash
# Build the app for the simulator created by this CI job.

set -euo pipefail

ROOT=$(CDPATH='' cd -- "$(dirname "$0")/../.." && pwd)
BUILD="$ROOT/ios/build"
UDID="${1:?Pass the simulator UDID}"
echo "Xcode at $(xcode-select -p)"
xcodebuild build \
  -project "$ROOT/ios/LastCorp.xcodeproj" \
  -configuration Debug \
  -scheme LastCorp \
  -destination "platform=iOS Simulator,id=$UDID" \
  -destination-timeout 180 \
  -derivedDataPath "$BUILD/DerivedData" \
  CODE_SIGN_STYLE=Manual \
  CODE_SIGN_IDENTITY=- \
  CODE_SIGNING_ALLOWED=YES \
  CODE_SIGNING_REQUIRED=NO \
  -quiet
echo "LastCorp built for the simulator"
