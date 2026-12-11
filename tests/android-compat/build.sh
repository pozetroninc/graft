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
#     and the newest usable one found there is used.
#
# Usage:
#   ./build.sh           # build everything (test binaries + JNI lib + graft-ext)
#   ./build.sh --test    # build only the adb-pushable test binaries
#   ./build.sh --jni     # build only the JNI bridge library (for the Android app)
#   ./build.sh --lib     # build only the graft-ext shared library
#
# Environment:
#   TARGET            Rust target triple (default: aarch64-linux-android). Use
#                     x86_64-linux-android for emulators on x86_64 hosts.
#   PLATFORM          Android API level to link against. Defaults to the app's
#                     minSdk (graft.minSdk in gradle.properties). Libraries
#                     staged for the app cannot be built for a newer level.
#   CARGO_TARGET_DIR  If set, all three Cargo builds use it; otherwise each
#                     workspace uses its own target/ directory.

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

die() {
    echo "ERROR: $1" >&2
    shift
    for line in "$@"; do
        echo "       $line" >&2
    done
    exit 1
}

# The app's minSdk lives in gradle.properties so that Gradle and this script
# agree on the API level native code is built for.
MIN_SDK="$(sed -n 's/^graft\.minSdk=\([0-9][0-9]*\)[[:space:]]*$/\1/p' "$SCRIPT_DIR/gradle.properties")"
if [ -z "$MIN_SDK" ]; then
    die "graft.minSdk is not set in $SCRIPT_DIR/gradle.properties"
fi

TARGET="${TARGET:-aarch64-linux-android}"
PLATFORM="${PLATFORM:-$MIN_SDK}"

case "$TARGET" in
    aarch64-linux-android) ABI="arm64-v8a" ;;
    x86_64-linux-android)  ABI="x86_64" ;;
    *) die "unsupported TARGET '$TARGET' (use aarch64-linux-android or x86_64-linux-android)" ;;
esac
case "$PLATFORM" in
    ''|*[!0-9]*) die "PLATFORM must be an Android API level (a number), got '$PLATFORM'" ;;
esac

BUILD_LIB=false
BUILD_TEST=false
BUILD_JNI=false

case "${1:-all}" in
    --lib)  BUILD_LIB=true ;;
    --test) BUILD_TEST=true ;;
    --jni)  BUILD_JNI=true ;;
    all)    BUILD_LIB=true; BUILD_TEST=true; BUILD_JNI=true ;;
    *)      echo "Usage: $0 [--lib|--test|--jni]" >&2; exit 1 ;;
esac

if [ "$PLATFORM" -gt "$MIN_SDK" ] && { [ "$BUILD_LIB" = true ] || [ "$BUILD_JNI" = true ]; }; then
    die "PLATFORM=$PLATFORM is newer than the app's minSdk ($MIN_SDK)." \
        "Libraries staged into the app must run on every device the app installs on." \
        "Use PLATFORM=$MIN_SDK (the default), or build only the test binaries with --test."
fi

# --- Rust toolchain check ---------------------------------------------------
for tool in rustc cargo; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        die "$tool not found in PATH. Install Rust 1.98 or newer, e.g. with rustup (https://rustup.rs)."
    fi
done
RUSTC_VERSION="$(rustc --version | awk '{print $2}')"
RUSTC_MINOR="$(echo "$RUSTC_VERSION" | cut -d. -f2)"
if [ "$(echo "$RUSTC_VERSION" | cut -d. -f1)" -lt 2 ] && [ "$RUSTC_MINOR" -lt 98 ]; then
    die "Rust $RUSTC_VERSION is too old for Android: File::try_lock is unsupported" \
        "there before 1.98, so opening a database fails at runtime." \
        "Run 'rustup update', or set RUSTUP_TOOLCHAIN to a 1.98+ toolchain."
fi
# Ask rustc itself whether the target's standard library is installed, so the
# check also works for toolchains that are not managed by rustup.
TARGET_LIBDIR="$(rustc --print target-libdir --target "$TARGET" 2>/dev/null || true)"
if [ -z "$TARGET_LIBDIR" ] || [ ! -d "$TARGET_LIBDIR" ]; then
    if command -v rustup >/dev/null 2>&1; then
        die "Rust target $TARGET is not installed for the active toolchain (Rust $RUSTC_VERSION)." \
            "Run: rustup target add $TARGET"
    fi
    die "the Rust standard library for $TARGET is not installed, and rustup was not found in PATH." \
        "Install rustup (https://rustup.rs) and run: rustup target add $TARGET" \
        "or install the $TARGET standard library for Rust $RUSTC_VERSION some other way."
fi

# --- Locate the NDK ---------------------------------------------------------
# Prints the prebuilt LLVM toolchain directory of the NDK at $1 if it has the
# host tools this build needs; prints nothing otherwise.
usable_ndk_prebuilt() {
    local ndk="$1" host prebuilt
    for host in linux-x86_64 darwin-x86_64 darwin-aarch64; do
        prebuilt="$ndk/toolchains/llvm/prebuilt/$host"
        if [ -x "$prebuilt/bin/${TARGET}${PLATFORM}-clang" ] \
            && [ -x "$prebuilt/bin/llvm-ar" ] \
            && [ -x "$prebuilt/bin/llvm-strip" ] \
            && [ -d "$prebuilt/sysroot" ]; then
            echo "$prebuilt"
            return 0
        fi
    done
    return 0
}

NDK_REQUIREMENTS="toolchains/llvm/prebuilt/<host>/ with bin/${TARGET}${PLATFORM}-clang, bin/llvm-ar, bin/llvm-strip and sysroot/"
NDK_PREBUILT=""
if [ -n "${ANDROID_NDK_HOME:-}" ]; then
    if [ ! -d "$ANDROID_NDK_HOME" ]; then
        die "ANDROID_NDK_HOME ($ANDROID_NDK_HOME) is not a directory."
    fi
    NDK_PREBUILT="$(usable_ndk_prebuilt "$ANDROID_NDK_HOME")"
    if [ -z "$NDK_PREBUILT" ]; then
        die "the NDK at ANDROID_NDK_HOME ($ANDROID_NDK_HOME) is not usable:" \
            "expected $NDK_REQUIREMENTS." \
            "Is the installation complete, and does it support PLATFORM=$PLATFORM?"
    fi
else
    # Take the newest installed NDK that is actually usable, so an incomplete
    # installation does not hide a working one.
    SKIPPED_NDKS=""
    for sdk in "${ANDROID_HOME:-}" "${ANDROID_SDK_ROOT:-}" "$HOME/Android/Sdk" "$HOME/Library/Android/sdk"; do
        if [ -z "$sdk" ] || [ ! -d "$sdk/ndk" ]; then
            continue
        fi
        while IFS= read -r version; do
            if [ -z "$version" ]; then
                continue
            fi
            NDK_PREBUILT="$(usable_ndk_prebuilt "$sdk/ndk/$version")"
            if [ -n "$NDK_PREBUILT" ]; then
                ANDROID_NDK_HOME="$sdk/ndk/$version"
                break
            fi
            SKIPPED_NDKS="$SKIPPED_NDKS $sdk/ndk/$version"
        done < <(ls -1 "$sdk/ndk" | sort -rV)
        if [ -n "$NDK_PREBUILT" ]; then
            break
        fi
    done
    if [ -z "$NDK_PREBUILT" ]; then
        if [ -n "$SKIPPED_NDKS" ]; then
            die "no usable Android NDK found. Skipped:$SKIPPED_NDKS" \
                "(need $NDK_REQUIREMENTS)." \
                "Set ANDROID_NDK_HOME or install an NDK with sdkmanager."
        fi
        die "Android NDK not found. Set ANDROID_NDK_HOME or install one with sdkmanager."
    fi
fi
export ANDROID_NDK_HOME

# --- Cross-compilation environment -------------------------------------------
TARGET_ENV="$(echo "$TARGET" | tr '-' '_')"
TARGET_ENV_UPPER="$(echo "$TARGET_ENV" | tr '[:lower:]' '[:upper:]')"
CLANG="$NDK_PREBUILT/bin/${TARGET}${PLATFORM}-clang"
export "CARGO_TARGET_${TARGET_ENV_UPPER}_LINKER=$CLANG"
export "CC_${TARGET_ENV}=$CLANG"
export "CXX_${TARGET_ENV}=${CLANG}++"
export "AR_${TARGET_ENV}=$NDK_PREBUILT/bin/llvm-ar"

# bindgen needs libclang and the NDK's headers. Prefer the NDK's own libclang
# unless the caller already chose one. If the NDK does not ship one, leave
# LIBCLANG_PATH unset so that clang-sys searches the host as usual.
if [ -z "${LIBCLANG_PATH:-}" ]; then
    if ls "$NDK_PREBUILT"/lib/libclang.* >/dev/null 2>&1; then
        export LIBCLANG_PATH="$NDK_PREBUILT/lib"
    else
        echo "==> NOTE: no libclang in $NDK_PREBUILT/lib; bindgen will search the host for one" >&2
        echo "          (set LIBCLANG_PATH if it is not found)." >&2
    fi
fi
if [ -n "${LIBCLANG_PATH:-}" ]; then
    case "$(uname -s)" in
        Darwin) export DYLD_LIBRARY_PATH="$LIBCLANG_PATH${DYLD_LIBRARY_PATH:+:$DYLD_LIBRARY_PATH}" ;;
        *)      export LD_LIBRARY_PATH="$LIBCLANG_PATH${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" ;;
    esac
fi

# bindgen must use the NDK clang's builtin headers, not those of whichever
# libclang it loaded.
CLANG_RESOURCE_DIR="$("$CLANG" -print-resource-dir 2>/dev/null || true)"
if [ -z "$CLANG_RESOURCE_DIR" ] || [ ! -d "$CLANG_RESOURCE_DIR/include" ]; then
    die "could not find the clang resource directory of the NDK compiler:" \
        "'$CLANG -print-resource-dir' printed '${CLANG_RESOURCE_DIR}'." \
        "Is the NDK at $ANDROID_NDK_HOME complete?"
fi

# bindgen splits BINDGEN_EXTRA_CLANG_ARGS like a shell would, so quote each
# path for it; otherwise an NDK path containing spaces breaks apart.
bindgen_quote() {
    case "$1" in
        *\'*) die "cannot pass a path containing a single quote to bindgen: $1" ;;
    esac
    printf "'%s'" "$1"
}
QUOTED_SYSROOT="$(bindgen_quote "$NDK_PREBUILT/sysroot")"
QUOTED_RESOURCE_DIR="$(bindgen_quote "$CLANG_RESOURCE_DIR")"
export "BINDGEN_EXTRA_CLANG_ARGS_${TARGET_ENV}=--sysroot=$QUOTED_SYSROOT --target=${TARGET}${PLATFORM} -resource-dir=$QUOTED_RESOURCE_DIR"

NDK_STRIP="$NDK_PREBUILT/bin/llvm-strip"

# --- Cargo target directories -------------------------------------------------
# Every cargo invocation below gets an explicit --target-dir, and artifacts are
# read back from the same directory. This keeps the two in step whatever
# CARGO_TARGET_DIR or a build.target-dir config setting says, so a stale
# artifact in a default target/ directory is never picked up by mistake.
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    case "$CARGO_TARGET_DIR" in
        /*) SHARED_TARGET_DIR="$CARGO_TARGET_DIR" ;;
        *)  SHARED_TARGET_DIR="$PWD/$CARGO_TARGET_DIR" ;;
    esac
    EXT_TARGET_DIR="$SHARED_TARGET_DIR"
    JNI_TARGET_DIR="$SHARED_TARGET_DIR"
    TEST_TARGET_DIR="$SHARED_TARGET_DIR"
else
    EXT_TARGET_DIR="$REPO_ROOT/target"
    JNI_TARGET_DIR="$SCRIPT_DIR/jni-bridge/target"
    TEST_TARGET_DIR="$SCRIPT_DIR/rust-test/target"
fi

# Strips the freshly built artifact $1 into $2. Fails if the build did not
# produce it.
strip_artifact() {
    local built="$1" output="$2"
    if [ ! -f "$built" ]; then
        die "expected build output $built does not exist."
    fi
    "$NDK_STRIP" "$built" -o "$output"
    ls -lh "$output"
}

echo "==> Rust $RUSTC_VERSION, target $TARGET (ABI $ABI, API $PLATFORM)"
echo "==> NDK $ANDROID_NDK_HOME"

JNILIB_DIR="$SCRIPT_DIR/app/src/main/jniLibs/$ABI"

if [ "$BUILD_LIB" = true ]; then
    echo "==> Building graft-ext shared library for $TARGET..."
    cargo build --manifest-path "$REPO_ROOT/Cargo.toml" --target-dir "$EXT_TARGET_DIR" \
        -p graft-ext --features static --no-default-features --release --target "$TARGET"

    mkdir -p "$JNILIB_DIR"
    echo "==> Stripping graft-ext library..."
    strip_artifact "$EXT_TARGET_DIR/$TARGET/release/libgraft_ext.so" "$JNILIB_DIR/libgraft_ext.so"
    echo "==> Shared library ready at $JNILIB_DIR/libgraft_ext.so"
fi

if [ "$BUILD_JNI" = true ]; then
    echo "==> Building JNI bridge library for $TARGET..."
    cargo build --manifest-path "$SCRIPT_DIR/jni-bridge/Cargo.toml" --target-dir "$JNI_TARGET_DIR" \
        --release --locked --target "$TARGET"

    mkdir -p "$JNILIB_DIR"
    echo "==> Stripping JNI library..."
    strip_artifact "$JNI_TARGET_DIR/$TARGET/release/libgraft_android_jni.so" "$JNILIB_DIR/libgraft_android_jni.so"
    echo "==> JNI library ready at $JNILIB_DIR/libgraft_android_jni.so"
fi

if [ "$BUILD_TEST" = true ]; then
    echo "==> Building test binaries for $TARGET..."
    cargo build --manifest-path "$SCRIPT_DIR/rust-test/Cargo.toml" --target-dir "$TEST_TARGET_DIR" \
        --release --locked --target "$TARGET"

    for bin in graft-android-test graft-lock-test; do
        echo "==> Stripping $bin..."
        strip_artifact "$TEST_TARGET_DIR/$TARGET/release/$bin" "$SCRIPT_DIR/$bin"
    done
    echo "==> Test binaries ready in $SCRIPT_DIR"
fi

echo ""
echo "Build complete."
if [ "$BUILD_TEST" = true ]; then echo "  Run ./run-on-emulator.sh to test via adb push."; fi
if [ "$BUILD_JNI" = true ]; then
    echo "  Build the Android app from $SCRIPT_DIR with Gradle 8.9 (JDK 17 or 21):"
    echo "    gradle :app:assembleDebug -Pgraft.abis=$ABI"
    echo "  Omit -Pgraft.abis once the JNI library has been built for every ABI the app"
    echo "  packages, then run ./run-app-on-emulator.sh to test it."
fi
