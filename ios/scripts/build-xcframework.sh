#!/bin/bash
# Build lastdb_ffi as an XCFramework from the pinned LastDB commit.
# The simulator slice is what the app links. The device slice is unsigned and optional.
#
# LASTCORP_TARGET=device-release builds only the release library for
# aarch64-apple-ios, as ios/build/liblastdb_ffi-device.a, with the Swift
# bindings, and skips the simulator slice.
#
# LastDB is built in CI only. Do not run this on a developer machine.

set -euo pipefail

ROOT=$(CDPATH='' cd -- "$(dirname "$0")/../.." && pwd)
PIN=$(tr -d '[:space:]' < "$ROOT/ios/LASTDB_SHA")
if [[ ! "$PIN" =~ ^[0-9a-f]{40}$ ]]; then
  echo "LASTDB_SHA is not 40 hex characters"
  exit 1
fi

if [[ -f "$HOME/.cargo/env" ]]; then
  # shellcheck disable=SC1090
  . "$HOME/.cargo/env"
fi

unset GH_TOKEN GITHUB_TOKEN GIT_ASKPASS || true
export GIT_TERMINAL_PROMPT=0
export IPHONEOS_DEPLOYMENT_TARGET=17.0

BUILD="$ROOT/ios/build"
SRC="$BUILD/lastdb"
# Cargo output lives outside the source checkout so CI can cache it by pin.
export CARGO_TARGET_DIR="$BUILD/target"
mkdir -p "$BUILD"
if [[ "$(git -C "$SRC" rev-parse HEAD 2>/dev/null || true)" != "$PIN" ]]; then
  rm -rf "$SRC"
  git init -q "$SRC"
  git -C "$SRC" remote add origin https://github.com/EdgeVector/lastdb.git
  git -C "$SRC" fetch -q --depth 1 origin "$PIN"
  git -C "$SRC" checkout -q --detach FETCH_HEAD
fi
HEAD=$(git -C "$SRC" rev-parse HEAD)
if [[ "$HEAD" != "$PIN" ]]; then
  echo "lastdb checkout is $HEAD, not $PIN"
  exit 1
fi
echo "lastdb $PIN"

cd "$SRC"
rustup target add aarch64-apple-ios-sim aarch64-apple-ios

SIM_SDK=$(xcrun --sdk iphonesimulator --show-sdk-path)
IOS_SDK=$(xcrun --sdk iphoneos --show-sdk-path)
TARGET_MODE="${LASTCORP_TARGET:-simulator}"

# A standalone UniFFI CLI is built beside the iOS library, in its own target
# directory, so the two do not wait on one cargo lock. It reads the library's
# metadata, so it needs no host build of LastDB.
UNIFFI=$(awk '/^name = "uniffi"$/ { getline; gsub(/version = |"/, ""); print; exit }' "$SRC/Cargo.lock")
if [[ -z "$UNIFFI" ]]; then
  echo "Cargo.lock names no uniffi version"
  exit 1
fi
TOOL="$BUILD/uniffi-cli"
# The CLI needs crates LastDB's lock file does not name. Cargo picks the newest
# of each that this compiler supports, not the newest published.
RUSTC_VERSION=$(rustc --version | awk '{ print $2 }' | cut -d- -f1)
mkdir -p "$TOOL/src"
cat > "$TOOL/Cargo.toml" << EOF
[package]
name = "uniffi-cli"
version = "0.0.0"
edition = "2021"
rust-version = "$RUSTC_VERSION"
publish = false

[[bin]]
name = "uniffi-bindgen"
path = "src/main.rs"

[dependencies]
uniffi = { version = "=$UNIFFI", features = ["cli"] }

[workspace]
EOF
printf 'fn main() {\n    uniffi::uniffi_bindgen_main();\n}\n' > "$TOOL/src/main.rs"
# LastDB's lock file pins the versions the CLI shares with it; cargo drops the rest.
cp "$SRC/Cargo.lock" "$TOOL/Cargo.lock"
HOST_TARGET="$BUILD/target-host"
HOST_LOG="$BUILD/host-build.log"
(
  unset SDKROOT
  CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS=fallback \
    CARGO_TARGET_DIR="$HOST_TARGET" cargo build --manifest-path "$TOOL/Cargo.toml" --bin uniffi-bindgen
) > "$HOST_LOG" 2>&1 &
HOST_PID=$!
wait_for() {
  local pid=$1
  local log=$2
  if ! wait "$pid"; then
    tail -n 80 "$log"
    echo "the host build failed"
    exit 1
  fi
  grep -E 'Finished' "$log" || true
}
wait_host() {
  wait_for "$HOST_PID" "$HOST_LOG"
}

if [[ "$TARGET_MODE" == "device-release" ]]; then
  SDKROOT="$IOS_SDK" cargo build -p lastdb_ffi --features embedded --locked --release --target aarch64-apple-ios
  # The bindings below are generated from this library.
  SIM_LIB="$CARGO_TARGET_DIR/aarch64-apple-ios/release/liblastdb_ffi.a"
  if [[ ! -s "$SIM_LIB" ]]; then
    echo "the device static library is missing"
    exit 1
  fi
elif [[ "$TARGET_MODE" == "simulator" ]]; then
  SDKROOT="$SIM_SDK" cargo build -p lastdb_ffi --features embedded --locked --target aarch64-apple-ios-sim
  SIM_LIB="$CARGO_TARGET_DIR/aarch64-apple-ios-sim/debug/liblastdb_ffi.a"
  if [[ ! -s "$SIM_LIB" ]]; then
    echo "the simulator static library is missing"
    exit 1
  fi
else
  echo "LASTCORP_TARGET is simulator or device-release"
  exit 1
fi

DEVICE_LIB=""
# LASTCORP_DEVICE_SLICE=1 also builds the device slice. The simulator app does not link it.
if [[ "$TARGET_MODE" == "device-release" ]]; then
  echo "device-release: the simulator XCFramework is not built"
elif [[ "${LASTCORP_DEVICE_SLICE:-0}" != "1" ]]; then
  echo "device slice skipped"
elif SDKROOT="$IOS_SDK" cargo build -p lastdb_ffi --features embedded --locked --target aarch64-apple-ios; then
  DEVICE_LIB="$CARGO_TARGET_DIR/aarch64-apple-ios/debug/liblastdb_ffi.a"
  if [[ ! -s "$DEVICE_LIB" ]]; then
    DEVICE_LIB=""
  fi
else
  echo "aarch64-apple-ios static library was not built; the app uses the simulator slice"
fi

wait_host
SWIFT="$BUILD/swift"
rm -rf "$SWIFT"
mkdir -p "$SWIFT"
"$HOST_TARGET/debug/uniffi-bindgen" \
  generate --language swift --out-dir "$SWIFT" --no-format \
  "$SIM_LIB"
if [[ ! -s "$SWIFT/lastdb_ffi.swift" ]]; then
  echo "Swift bindings were not generated"
  ls -la "$SWIFT" || true
  exit 1
fi
if ! grep -q 'catchUpInProcess' "$SWIFT/lastdb_ffi.swift"; then
  echo "Swift bindings do not contain catchUpInProcess"
  exit 1
fi
for symbol in \
  recoveryPhrase \
  confirmRecoveryPhrase \
  listDatabases \
  putRecord \
  getRecord \
  listRecords \
  acceptLink \
  databaseRole \
  connectCloud \
  syncTick \
  nodeKey \
  recordJson
do
  if ! grep -q "$symbol" "$SWIFT/lastdb_ffi.swift"; then
    echo "Swift bindings do not contain $symbol"
    exit 1
  fi
done
# `open` is a Swift keyword, so the declaration may be `func `open``.
if ! grep -E -q 'func `?open`?\(' "$SWIFT/lastdb_ffi.swift"; then
  echo "Swift bindings do not contain Node.open"
  exit 1
fi

HEADER=$(find "$SWIFT" -maxdepth 1 -name '*.h' -print -quit)
if [[ -z "$HEADER" ]]; then
  echo "the FFI header was not generated"
  exit 1
fi
MODULE=$(python3 - "$SWIFT/lastdb_ffi.swift" << 'PY'
import pathlib, re, sys
text = pathlib.Path(sys.argv[1]).read_text(encoding="utf-8")
names = re.findall(r"(?m)^(?:@[A-Za-z]+ )*(?:public |internal )?import\s+(\w+)", text)
names = [name for name in names if name not in ("Foundation", "os")]
if not names:
    raise SystemExit("the generated Swift has no FFI import")
print(names[0])
PY
)
HEADER_NAME=$(basename "$HEADER")
GENERATED_MAP=$(find "$SWIFT" -maxdepth 1 -name '*.modulemap' -print -quit)
if [[ -n "$GENERATED_MAP" && "$(basename "$GENERATED_MAP")" != "module.modulemap" ]]; then
  mv "$GENERATED_MAP" "$SWIFT/module.modulemap"
fi
if [[ ! -s "$SWIFT/module.modulemap" ]]; then
  cat > "$SWIFT/module.modulemap" << EOF
module $MODULE {
    header "$HEADER_NAME"
    export *
}
EOF
fi
# One map only. A second copy of the same module makes the Swift import fail.
find "$SWIFT" -maxdepth 1 -name '*.modulemap' ! -name 'module.modulemap' -delete
echo "Swift bindings generated"

if [[ "$TARGET_MODE" == "device-release" ]]; then
  cp "$SIM_LIB" "$BUILD/liblastdb_ffi-device.a"
  echo "device library $BUILD/liblastdb_ffi-device.a"
  exit 0
fi

HEADERS="$BUILD/headers"
rm -rf "$HEADERS"
mkdir -p "$HEADERS"
cp "$SWIFT"/*.h "$HEADERS/"
cp "$SWIFT/module.modulemap" "$HEADERS/"

XC="$BUILD/LastDBFFI.xcframework"
rm -rf "$XC"
ARGS=(-create-xcframework -library "$SIM_LIB" -headers "$HEADERS")
if [[ -n "$DEVICE_LIB" ]]; then
  ARGS+=(-library "$DEVICE_LIB" -headers "$HEADERS")
fi
ARGS+=(-output "$XC")
xcodebuild "${ARGS[@]}"

SLICE="$XC/ios-arm64-simulator/liblastdb_ffi.a"
if [[ ! -s "$SLICE" ]]; then
  echo "the XCFramework has no simulator slice"
  exit 1
fi
ln -sfn "$SLICE" "$BUILD/liblastdb_ffi-sim.a"
echo "XCFramework $XC"
if [[ -n "${LASTCORP_SIMULATOR_UDID:-}" ]]; then
  "$ROOT/ios/scripts/build-app.sh" "$LASTCORP_SIMULATOR_UDID"
fi
if [[ -n "$DEVICE_LIB" ]]; then
  echo "device slice: unsigned aarch64-apple-ios"
else
  echo "device slice: not built"
fi
