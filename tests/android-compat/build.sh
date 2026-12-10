#!/usr/bin/env bash
set -euo pipefail

# Build Graft Android compatibility test artifacts. Works on Linux and macOS.
#
# Prerequisites:
#   - Rust 1.98 or newer with the Android target installed, e.g.
#       rustup target add aarch64-linux-android x86_64-linux-android
#     (std's File::try_lock, which fjall uses for its database lock, only
#     supports Android from 1.98.) Select a toolchain with RUSTUP_TOOLCHAIN.
#   - An Android NDK. Set ANDROID_NDK_HOME, or install one under the SDK
#     (ANDROID_HOME / ANDROID_SDK_ROOT, ~/Android/Sdk or ~/Library/Android/sdk)
#     and the newest one found there is used.
#
# Usage:
#   ./build.sh           # build everything (test binaries + JNI lib + graft-ext)
#   ./build.sh --test    # build only the adb-pushable test binaries
#   ./build.sh --jni     # build only the JNI bridge library (for the Android app)
#   ./build.sh --lib     # build only the graft-ext shared library
#
# Environment:
#   TARGET    Rust target triple (default: aarch64-linux-android). Use
#             x86_64-linux-android for emulators on x86_64 hosts.
#   PLATFORM  Android API level to link against (default: 24)

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

TARGET="${TARGET:-aarch64-linux-android}"
PLATFORM="${PLATFORM:-24}"

case "$TARGET" in
    aarch64-linux-android) ABI="arm64-v8a" ;;
    x86_64-linux-android)  ABI="x86_64" ;;
    *) echo "ERROR: unsupported TARGET '$TARGET' (use aarch64-linux-android or x86_64-linux-android)" >&2; exit 1 ;;
esac

# --- Rust toolchain check ---------------------------------------------------
RUSTC_VERSION="$(rustc --version | awk '{print $2}')"
RUSTC_MINOR="$(echo "$RUSTC_VERSION" | cut -d. -f2)"
if [ "$(echo "$RUSTC_VERSION" | cut -d. -f1)" -lt 2 ] && [ "$RUSTC_MINOR" -lt 98 ]; then
    echo "ERROR: Rust $RUSTC_VERSION is too old for Android: File::try_lock is unsupported" >&2
    echo "       there before 1.98, so opening a database fails at runtime." >&2
    echo "       Run 'rustup update', or set RUSTUP_TOOLCHAIN to a 1.98+ toolchain." >&2
    exit 1
fi
if ! rustup target list --installed 2>/dev/null | grep -qx "$TARGET"; then
    echo "ERROR: Rust target $TARGET is not installed for the active toolchain." >&2
    echo "       Run: rustup target add $TARGET" >&2
    exit 1
fi

# --- Locate the NDK ---------------------------------------------------------
if [ -z "${ANDROID_NDK_HOME:-}" ]; then
    for sdk in "${ANDROID_HOME:-}" "${ANDROID_SDK_ROOT:-}" "$HOME/Android/Sdk" "$HOME/Library/Android/sdk"; do
        if [ -n "$sdk" ] && [ -d "$sdk/ndk" ]; then
            newest="$(ls -1 "$sdk/ndk" | sort -V | tail -1)"
            if [ -n "$newest" ]; then
                ANDROID_NDK_HOME="$sdk/ndk/$newest"
                break
            fi
        fi
    done
fi
if [ -z "${ANDROID_NDK_HOME:-}" ] || [ ! -d "$ANDROID_NDK_HOME" ]; then
    echo "ERROR: Android NDK not found. Set ANDROID_NDK_HOME or install one with sdkmanager." >&2
    exit 1
fi
export ANDROID_NDK_HOME

NDK_PREBUILT=""
for host in linux-x86_64 darwin-x86_64 darwin-aarch64; do
    if [ -d "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/$host" ]; then
        NDK_PREBUILT="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/$host"
        break
    fi
done
if [ -z "$NDK_PREBUILT" ]; then
    echo "ERROR: no prebuilt LLVM toolchain under $ANDROID_NDK_HOME/toolchains/llvm/prebuilt" >&2
    exit 1
fi

# --- Cross-compilation environment -------------------------------------------
TARGET_ENV="$(echo "$TARGET" | tr '-' '_')"
TARGET_ENV_UPPER="$(echo "$TARGET_ENV" | tr '[:lower:]' '[:upper:]')"
CLANG="$NDK_PREBUILT/bin/${TARGET}${PLATFORM}-clang"
if [ ! -x "$CLANG" ]; then
    echo "ERROR: $CLANG not found (is PLATFORM=$PLATFORM supported by this NDK?)" >&2
    exit 1
fi
export "CARGO_TARGET_${TARGET_ENV_UPPER}_LINKER=$CLANG"
export "CC_${TARGET_ENV}=$CLANG"
export "CXX_${TARGET_ENV}=${CLANG}++"
export "AR_${TARGET_ENV}=$NDK_PREBUILT/bin/llvm-ar"

# bindgen needs libclang and the NDK's headers. Prefer the NDK's own libclang
# unless the caller already chose one.
if [ -z "${LIBCLANG_PATH:-}" ]; then
    export LIBCLANG_PATH="$NDK_PREBUILT/lib"
fi
case "$(uname -s)" in
    Darwin) export DYLD_LIBRARY_PATH="$LIBCLANG_PATH${DYLD_LIBRARY_PATH:+:$DYLD_LIBRARY_PATH}" ;;
    *)      export LD_LIBRARY_PATH="$LIBCLANG_PATH${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" ;;
esac
CLANG_RESOURCE_DIR="$(ls -1d "$NDK_PREBUILT"/lib/clang/* 2>/dev/null | sort -V | tail -1)"
export "BINDGEN_EXTRA_CLANG_ARGS_${TARGET_ENV}=--sysroot=$NDK_PREBUILT/sysroot --target=${TARGET}${PLATFORM}${CLANG_RESOURCE_DIR:+ -resource-dir=$CLANG_RESOURCE_DIR}"

NDK_STRIP="$NDK_PREBUILT/bin/llvm-strip"

echo "==> Rust $RUSTC_VERSION, target $TARGET (ABI $ABI, API $PLATFORM)"
echo "==> NDK $ANDROID_NDK_HOME"

BUILD_LIB=false
BUILD_TEST=false
BUILD_JNI=false

case "${1:-all}" in
    --lib)  BUILD_LIB=true ;;
    --test) BUILD_TEST=true ;;
    --jni)  BUILD_JNI=true ;;
    all)    BUILD_LIB=true; BUILD_TEST=true; BUILD_JNI=true ;;
    *)      echo "Usage: $0 [--lib|--test|--jni]"; exit 1 ;;
esac

JNILIB_DIR="$SCRIPT_DIR/app/src/main/jniLibs/$ABI"

if [ "$BUILD_LIB" = true ]; then
    echo "==> Building graft-ext shared library for $TARGET..."
    cd "$REPO_ROOT"
    cargo build -p graft-ext --features static --no-default-features --release --target "$TARGET"

    SO_PATH="$REPO_ROOT/target/$TARGET/release/libgraft_ext.so"
    mkdir -p "$JNILIB_DIR"

    echo "==> Stripping $SO_PATH..."
    "$NDK_STRIP" "$SO_PATH" -o "$JNILIB_DIR/libgraft_ext.so"
    ls -lh "$JNILIB_DIR/libgraft_ext.so"
    echo "==> Shared library ready at $JNILIB_DIR/libgraft_ext.so"
fi

if [ "$BUILD_JNI" = true ]; then
    echo "==> Building JNI bridge library for $TARGET..."
    cd "$SCRIPT_DIR/jni-bridge"
    cargo build --release --locked --target "$TARGET"

    SO_PATH="$SCRIPT_DIR/jni-bridge/target/$TARGET/release/libgraft_android_jni.so"
    mkdir -p "$JNILIB_DIR"

    echo "==> Stripping JNI library..."
    "$NDK_STRIP" "$SO_PATH" -o "$JNILIB_DIR/libgraft_android_jni.so"
    ls -lh "$JNILIB_DIR/libgraft_android_jni.so"
    echo "==> JNI library ready at $JNILIB_DIR/libgraft_android_jni.so"
fi

if [ "$BUILD_TEST" = true ]; then
    echo "==> Building test binaries for $TARGET..."
    cd "$SCRIPT_DIR/rust-test"
    cargo build --release --locked --target "$TARGET"

    for bin in graft-android-test graft-lock-test; do
        echo "==> Stripping $bin..."
        "$NDK_STRIP" "$SCRIPT_DIR/rust-test/target/$TARGET/release/$bin" -o "$SCRIPT_DIR/$bin"
        ls -lh "$SCRIPT_DIR/$bin"
    done
    echo "==> Test binaries ready in $SCRIPT_DIR"
fi

echo ""
echo "Build complete."
if [ "$BUILD_TEST" = true ]; then echo "  Run ./run-on-emulator.sh to test via adb push."; fi
if [ "$BUILD_JNI" = true ]; then echo "  The Android app can then be built with Gradle from $SCRIPT_DIR (:app:assembleDebug)."; fi
