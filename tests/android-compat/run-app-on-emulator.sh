#!/usr/bin/env bash
set -euo pipefail

# Install the Android test app on a device/emulator, launch it, and wait for
# the result of the JNI test suite, which the app writes to logcat.
#
# Unlike run-on-emulator.sh, this runs Graft inside an ordinary app process:
# loaded through JNI, without TMPDIR, and confined to the app's own storage.
#
# Prerequisites:
#   - adb in PATH (from Android SDK platform-tools), or ADB set
#   - An emulator or device connected whose ABI is packaged in the APK
#   - The APK, built with e.g.
#       TARGET=x86_64-linux-android ./build.sh --jni
#       ./gradlew :app:assembleDebug -Pgraft.abis=x86_64
#
# With more than one device attached, select one with ANDROID_SERIAL.
#
# Usage:
#   ./run-app-on-emulator.sh

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
APK="$SCRIPT_DIR/app/build/outputs/apk/debug/app-debug.apk"
PACKAGE="com.graft.test"
LOG_TAG="GraftTest"
# How long to wait for the suite to report a result, in seconds.
RESULT_TIMEOUT_SECONDS=120

if [ ! -f "$APK" ]; then
    echo "ERROR: APK not found at $APK" >&2
    echo "Build it with ./gradlew :app:assembleDebug (see the comment at the top of this script)." >&2
    exit 1
fi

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

cleanup() {
    "$ADB" shell am force-stop "$PACKAGE" >/dev/null 2>&1 || true
}
trap cleanup EXIT

echo "==> Installing $APK..."
"$ADB" install -r "$APK"

# Start from a stopped app and an empty log, so the result read below can only
# come from this launch.
"$ADB" shell am force-stop "$PACKAGE"
"$ADB" logcat -c

echo "==> Launching $PACKAGE..."
"$ADB" shell am start -W -n "$PACKAGE/.MainActivity" >/dev/null

echo "==> Waiting up to ${RESULT_TIMEOUT_SECONDS}s for the test result..."
LOG=""
VERDICT=""
DEADLINE=$(( $(date +%s) + RESULT_TIMEOUT_SECONDS ))
while [ -z "$VERDICT" ] && [ "$(date +%s)" -lt "$DEADLINE" ]; do
    LOG="$("$ADB" logcat -d -v raw -s "$LOG_TAG:I" 2>/dev/null | tr -d '\r' || true)"
    case "$LOG" in
        *"ALL TESTS PASSED"*) VERDICT=pass ;;
        *"SOME TESTS FAILED"*|*"ERROR:"*) VERDICT=fail ;;
        *) sleep 1 ;;
    esac
done

echo "---"
echo "$LOG"
echo "---"

case "$VERDICT" in
    pass)
        echo "==> ALL TESTS PASSED in the Android app"
        ;;
    fail)
        echo "==> TESTS FAILED in the Android app"
        exit 1
        ;;
    *)
        echo "==> TIMED OUT waiting for a result; the app may have crashed. Recent crash log:"
        "$ADB" logcat -d -b crash -t 100 || true
        exit 1
        ;;
esac
