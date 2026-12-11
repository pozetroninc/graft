#!/usr/bin/env bash
set -euo pipefail

# Push the test binary to an Android device/emulator and run it.
#
# Prerequisites:
#   - adb in PATH (from Android SDK platform-tools)
#   - An emulator or device connected (verify with `adb devices`) whose ABI
#     matches the TARGET the binaries were built for
#   - Test binaries built via ./build.sh --test
#
# With more than one device attached, select one with ANDROID_SERIAL.
#
# Usage:
#   ./run-on-emulator.sh

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
BINARIES=(graft-lock-test graft-android-test)

for bin in "${BINARIES[@]}"; do
    if [ ! -f "$SCRIPT_DIR/$bin" ]; then
        echo "ERROR: Test binary not found at $SCRIPT_DIR/$bin" >&2
        echo "Run ./build.sh --test first." >&2
        exit 1
    fi
done

if [ -z "${ADB:-}" ]; then
    ADB="$(command -v adb || true)"
    for sdk in "${ANDROID_HOME:-}" "${ANDROID_SDK_ROOT:-}" "$HOME/Android/Sdk" "$HOME/Library/Android/sdk"; do
        if [ -z "$ADB" ] && [ -n "$sdk" ] && [ -x "$sdk/platform-tools/adb" ]; then
            ADB="$sdk/platform-tools/adb"
        fi
    done
fi
if [ -z "$ADB" ]; then
    echo "ERROR: adb not found. Add platform-tools to PATH or set ADB." >&2
    exit 1
fi

echo "==> Checking for connected devices..."
"$ADB" devices -l

# A directory unique to this invocation, so concurrent runs against the same
# device cannot delete each other's binaries or databases.
DEVICE_DIR="/data/local/tmp/graft-test-$(date +%s)-$$-$RANDOM"

cleanup() {
    # Runs on every exit, including a failed push or chmod. Never fail the
    # script from here; the device may already be gone.
    echo "==> Cleaning up $DEVICE_DIR..."
    "$ADB" shell "rm -rf '$DEVICE_DIR'" >/dev/null 2>&1 || true
}
trap cleanup EXIT

echo "==> Creating device directory $DEVICE_DIR..."
# No -p for the top-level directory: fail rather than share an existing one.
"$ADB" shell "mkdir '$DEVICE_DIR' && mkdir '$DEVICE_DIR/tmp'"

EXIT_CODE=0
for bin in "${BINARIES[@]}"; do
    echo "==> Pushing $bin..."
    "$ADB" push "$SCRIPT_DIR/$bin" "$DEVICE_DIR/$bin"
    "$ADB" shell "chmod +x '$DEVICE_DIR/$bin'"

    echo "==> Running $bin on device..."
    echo "---"
    # `adb shell` propagates the remote exit status. Use TMPDIR on device for temp files.
    if ! "$ADB" shell "cd '$DEVICE_DIR' && TMPDIR='$DEVICE_DIR/tmp' RUST_LOG=warn ./$bin"; then
        EXIT_CODE=1
    fi
    echo "---"
done

if [ $EXIT_CODE -eq 0 ]; then
    echo "==> ALL TESTS PASSED on Android device"
else
    echo "==> TESTS FAILED"
fi

exit $EXIT_CODE
