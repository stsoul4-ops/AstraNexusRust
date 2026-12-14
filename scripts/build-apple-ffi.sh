#!/usr/bin/env bash
set -euo pipefail

# Builds `crates/astra-ffi` into a universal static `AstraCoreFFI.xcframework`
# (iOS arm64, iOS Simulator arm64+x86_64, macOS arm64+x86_64) and generates
# UniFFI Swift bindings inside `AstraNexusApple/LocalPackages/AstraCoreRust`.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUST_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
APPLE_PROJECT="${APPLE_PROJECT:-/Users/ats/Projects/AstraNexusApple}"
PROFILE="release"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --debug)
      PROFILE="debug"
      shift
      ;;
    --release)
      PROFILE="release"
      shift
      ;;
    --profile)
      PROFILE="${2:?missing value for --profile}"
      shift 2
      ;;
    --apple-project)
      APPLE_PROJECT="${2:?missing value for --apple-project}"
      shift 2
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
export IPHONEOS_DEPLOYMENT_TARGET="17.0"
export MACOSX_DEPLOYMENT_TARGET="14.0"
unset SDKROOT || true

LOCAL_PKG="$APPLE_PROJECT/LocalPackages/AstraCoreRust"
SWIFT_SOURCES_DIR="$LOCAL_PKG/Sources/AstraCoreRust"
XCFRAMEWORK_OUT="$LOCAL_PKG/AstraCoreFFI.xcframework"
STAGE_DIR="$RUST_ROOT/target/apple-xcframework-stage"

CARGO_PROFILE_ARGS=()
TARGET_SUBDIR="debug"
if [[ "$PROFILE" == "release" ]]; then
  CARGO_PROFILE_ARGS+=(--release)
  TARGET_SUBDIR="release"
fi

echo "==> Rust workspace : $RUST_ROOT"
echo "==> Apple project  : $APPLE_PROJECT"
echo "==> Local SPM pkg  : $LOCAL_PKG"
echo "==> Cargo profile  : $PROFILE"

cd "$RUST_ROOT"

TARGETS=(
  "aarch64-apple-ios"
  "aarch64-apple-ios-sim"
  "x86_64-apple-ios"
  "aarch64-apple-darwin"
  "x86_64-apple-darwin"
)

for target in "${TARGETS[@]}"; do
  echo "==> Building astra-ffi staticlib for $target ($PROFILE)..."
  # Pure native Mach-O objects (no LLVM 23 bitcode incompatible with Apple ld)
  CARGO_PROFILE_RELEASE_LTO=false \
  CARGO_PROFILE_RELEASE_STRIP=none \
  RUSTFLAGS="${RUSTFLAGS:-} -C embed-bitcode=no" \
    cargo build -p astra-ffi --lib --target "$target" "${CARGO_PROFILE_ARGS[@]}"
done

rm -rf "$STAGE_DIR"
mkdir -p "$STAGE_DIR/ios-arm64" "$STAGE_DIR/ios-sim" "$STAGE_DIR/macos" "$STAGE_DIR/headers" "$STAGE_DIR/bindings" "$SWIFT_SOURCES_DIR"

cp "$RUST_ROOT/target/aarch64-apple-ios/$TARGET_SUBDIR/libastra_ffi.a" \
   "$STAGE_DIR/ios-arm64/libastra_ffi.a"

echo "==> Creating universal iOS Simulator static library (arm64 + x86_64)..."
lipo -create \
  "$RUST_ROOT/target/aarch64-apple-ios-sim/$TARGET_SUBDIR/libastra_ffi.a" \
  "$RUST_ROOT/target/x86_64-apple-ios/$TARGET_SUBDIR/libastra_ffi.a" \
  -output "$STAGE_DIR/ios-sim/libastra_ffi.a"

echo "==> Creating universal macOS static library (arm64 + x86_64)..."
lipo -create \
  "$RUST_ROOT/target/aarch64-apple-darwin/$TARGET_SUBDIR/libastra_ffi.a" \
  "$RUST_ROOT/target/x86_64-apple-darwin/$TARGET_SUBDIR/libastra_ffi.a" \
  -output "$STAGE_DIR/macos/libastra_ffi.a"

echo "==> Verifying slice architectures with lipo -info..."
lipo -info "$STAGE_DIR/ios-arm64/libastra_ffi.a"
lipo -info "$STAGE_DIR/ios-sim/libastra_ffi.a"
lipo -info "$STAGE_DIR/macos/libastra_ffi.a"

echo "==> Generating UniFFI Swift bindings..."
cargo run -p astra-ffi --features bindgen-cli --bin uniffi-bindgen -- \
  generate \
  --library "$RUST_ROOT/target/aarch64-apple-darwin/$TARGET_SUBDIR/libastra_ffi.a" \
  --language swift \
  --out-dir "$STAGE_DIR/bindings"

cp "$STAGE_DIR/bindings/astra_ffiFFI.h" "$STAGE_DIR/headers/astra_ffiFFI.h"
cp "$STAGE_DIR/bindings/astra_ffiFFI.modulemap" "$STAGE_DIR/headers/module.modulemap"
cp "$STAGE_DIR/bindings/astra_ffi.swift" "$SWIFT_SOURCES_DIR/astra_ffi.swift"

echo "==> Packaging $XCFRAMEWORK_OUT..."
rm -rf "$XCFRAMEWORK_OUT"
xcodebuild -create-xcframework \
  -library "$STAGE_DIR/ios-arm64/libastra_ffi.a" -headers "$STAGE_DIR/headers" \
  -library "$STAGE_DIR/ios-sim/libastra_ffi.a"   -headers "$STAGE_DIR/headers" \
  -library "$STAGE_DIR/macos/libastra_ffi.a"     -headers "$STAGE_DIR/headers" \
  -output "$XCFRAMEWORK_OUT"

# Check for any UniFFI symbol collision against RustLiveKitFFI.framework if present in DerivedData
LK_BIN="$APPLE_PROJECT/DerivedDataMac/SourcePackages/artifacts/livekit-ffi-xcframework/RustLiveKitFFI/RustLiveKitFFI.xcframework/macos-arm64_x86_64/RustLiveKitFFI.framework/RustLiveKitFFI"
if [[ -f "$LK_BIN" ]]; then
  echo "==> Verifying zero UniFFI symbol collisions with RustLiveKitFFI.framework..."
  nm -gU -arch arm64 "$STAGE_DIR/macos/libastra_ffi.a" 2>/dev/null | awk 'NF>=3 && ($2=="T" || $2=="D" || $2=="S") {print $3}' | grep -E '^_(ffi_|uniffi_)' | sort -u > "$STAGE_DIR/astra_uniffi.syms" || true
  nm -gU -arch arm64 "$LK_BIN" 2>/dev/null | awk 'NF>=3 && ($2=="T" || $2=="D" || $2=="S") {print $3}' | grep -E '^_(ffi_|uniffi_)' | sort -u > "$STAGE_DIR/lk_uniffi.syms" || true
  ASTRA_COUNT="$(wc -l < "$STAGE_DIR/astra_uniffi.syms" | tr -d ' ')"
  LK_COUNT="$(wc -l < "$STAGE_DIR/lk_uniffi.syms" | tr -d ' ')"
  if [[ "$ASTRA_COUNT" -eq 0 ]]; then
    echo "ERROR: Expected exported astra_ffi UniFFI symbols in libastra_ffi.a, found 0!" >&2
    exit 1
  fi
  COLLISIONS="$(comm -12 "$STAGE_DIR/astra_uniffi.syms" "$STAGE_DIR/lk_uniffi.syms" || true)"
  if [[ -n "$COLLISIONS" ]]; then
    echo "ERROR: UniFFI symbol collision detected with RustLiveKitFFI:" >&2
    echo "$COLLISIONS" >&2
    exit 1
  fi
  echo "  [OK] 0 colliding UniFFI symbols ($ASTRA_COUNT astra_ffi symbols vs $LK_COUNT livekit symbols)"
fi

echo "==> Done! Built $XCFRAMEWORK_OUT and $SWIFT_SOURCES_DIR/astra_ffi.swift"
