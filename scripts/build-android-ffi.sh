#!/usr/bin/env bash
set -euo pipefail

# Builds `crates/astra-ffi` into Android JNI shared libraries (`libastra_ffi.so`)
# with 16 KB ELF page alignment (Android 15+ / targetSdk 37) and generates UniFFI
# Kotlin bindings into `AstraNexusAndroid`.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUST_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
ANDROID_PROJECT="${ANDROID_PROJECT:-/Users/ats/Projects/AstraNexusAndroid}"
PROFILE="release"
MIN_SDK="26"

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
    --android-project)
      ANDROID_PROJECT="${2:?missing value for --android-project}"
      shift 2
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"

if [[ -z "${ANDROID_NDK_HOME:-}" ]]; then
  if [[ -d "$HOME/Library/Android/sdk/ndk/27.2.12479018" ]]; then
    export ANDROID_NDK_HOME="$HOME/Library/Android/sdk/ndk/27.2.12479018"
  elif [[ -d "$HOME/Library/Android/sdk/ndk" ]]; then
    LATEST_NDK="$(ls -1 "$HOME/Library/Android/sdk/ndk" | sort -V | tail -n 1 || true)"
    if [[ -n "$LATEST_NDK" ]]; then
      export ANDROID_NDK_HOME="$HOME/Library/Android/sdk/ndk/$LATEST_NDK"
    fi
  fi
fi

if [[ -z "${ANDROID_NDK_HOME:-}" || ! -d "$ANDROID_NDK_HOME" ]]; then
  echo "ERROR: ANDROID_NDK_HOME not found. Install NDK r27c (27.2.12479018)." >&2
  exit 1
fi

if ! command -v cargo-ndk >/dev/null 2>&1; then
  echo "ERROR: cargo-ndk not found in PATH ($PATH)." >&2
  exit 1
fi

echo "==> Rust workspace : $RUST_ROOT"
echo "==> Android project: $ANDROID_PROJECT"
echo "==> Android NDK    : $ANDROID_NDK_HOME"
echo "==> Cargo profile  : $PROFILE"

JNILIBS_DIR="$ANDROID_PROJECT/app/src/main/jniLibs"
KOTLIN_OUT_DIR="$ANDROID_PROJECT/app/src/main/kotlin"
mkdir -p "$JNILIBS_DIR" "$KOTLIN_OUT_DIR"

CARGO_PROFILE_ARGS=()
if [[ "$PROFILE" == "release" ]]; then
  CARGO_PROFILE_ARGS+=(--release)
fi

cd "$RUST_ROOT"

# 1. Build libastra_ffi.so for arm64-v8a, armeabi-v7a, x86_64 with 16 KB page alignment
echo "==> Building libastra_ffi.so for Android ABIs (arm64-v8a, armeabi-v7a, x86_64)..."
RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-z,max-page-size=16384" \
  cargo ndk \
    -t arm64-v8a \
    -t armeabi-v7a \
    -t x86_64 \
    -P "$MIN_SDK" \
    -o "$JNILIBS_DIR" \
    build -p astra-ffi --lib "${CARGO_PROFILE_ARGS[@]}"

# 2. Verify 16 KB ELF LOAD alignment on every generated .so
READELF="$(find "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt" -name 'llvm-readelf' -type f | head -n 1 || true)"
for abi in arm64-v8a armeabi-v7a x86_64; do
  SO_FILE="$JNILIBS_DIR/$abi/libastra_ffi.so"
  if [[ ! -f "$SO_FILE" ]]; then
    echo "ERROR: Expected $SO_FILE was not created!" >&2
    exit 1
  fi
  SIZE_H="$(ls -lh "$SO_FILE" | awk '{print $5}')"
  echo "  [OK] $abi/libastra_ffi.so ($SIZE_H)"
  if [[ -n "$READELF" ]]; then
    ALIGNS="$("$READELF" -l "$SO_FILE" | awk '/LOAD/{print $NF}' | sort -u | tr '\n' ' ')"
    echo "       ELF LOAD alignments: $ALIGNS"
    if [[ "$abi" == "arm64-v8a" || "$abi" == "x86_64" ]]; then
      if ! "$READELF" -l "$SO_FILE" | awk '/LOAD/{print $NF}' | grep -Eq '^0x(4000|8000|10000)$'; then
        echo "ERROR: $SO_FILE is NOT 16 KB aligned!" >&2
        exit 1
      fi
    fi
  fi
done

# 3. Build host cdylib (used by uniffi-bindgen AND macOS/Linux JVM unit tests via jna.library.path)
echo "==> Building host astra-ffi cdylib for uniffi-bindgen and JVM tests..."
cargo build -p astra-ffi --lib

case "$(uname -s)" in
  Darwin) HOST_CDYLIB="$RUST_ROOT/target/debug/libastra_ffi.dylib" ;;
  Linux)  HOST_CDYLIB="$RUST_ROOT/target/debug/libastra_ffi.so" ;;
  *)      HOST_CDYLIB="$RUST_ROOT/target/debug/astra_ffi.dll" ;;
esac

if [[ ! -f "$HOST_CDYLIB" ]]; then
  echo "ERROR: Host cdylib not found at $HOST_CDYLIB" >&2
  exit 1
fi

# 4. Generate UniFFI Kotlin bindings into app/src/main/kotlin/uniffi/astra_ffi/
echo "==> Generating UniFFI Kotlin bindings..."
cargo run -p astra-ffi --features bindgen-cli --bin uniffi-bindgen -- \
  generate \
  --library "$HOST_CDYLIB" \
  --language kotlin \
  --out-dir "$KOTLIN_OUT_DIR"

echo "==> Done! Generated bindings at: $KOTLIN_OUT_DIR/uniffi/astra_ffi/astra_ffi.kt"
