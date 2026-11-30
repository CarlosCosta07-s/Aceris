#!/usr/bin/env bash
# Installs the diagnostic APK, launches it and checks startup plus the
# shared-storage permission flow, printing logcat for diagnosis.
set -u
PACKAGE=org.aceris.emulator
fail=0

adb install -r build/diag.apk || exit 1
adb logcat -c
adb shell am start -W -n "$PACKAGE/android.app.NativeActivity" || {
  adb logcat -d | tail -150
  exit 1
}

aceris_log() { adb logcat -d -s Aceris:I; }

wait_for_log_marker() {
  marker="$1"
  timeout_seconds="$2"
  elapsed=0
  while [ "$elapsed" -lt "$timeout_seconds" ]; do
    if aceris_log | grep -Fq "$marker"; then
      return 0
    fi
    if [ -z "$(adb shell pidof "$PACKAGE" | tr -d '\r')" ]; then
      return 1
    fi
    sleep 1
    elapsed=$((elapsed + 1))
  done
  return 1
}

if wait_for_log_marker "First application frame presented" 45; then
  echo "First application frame was presented."
else
  echo "::error::Aceris did not present its first frame within 45 seconds."
  adb logcat -d | grep -E "Aceris|aceris|AndroidRuntime|FATAL|linker|ActivityManager.*(org.aceris|died)|#[0-9]{2} pc" | tail -200 || true
  fail=1
fi

echo "=== storage access state"
if wait_for_log_marker "Shared storage access:" 15; then
  if aceris_log | grep -q "Shared storage access: missing"; then
    echo "Aceris correctly detected that shared-storage access is missing."
  elif aceris_log | grep -q "Shared storage access: granted"; then
    echo "Shared-storage access was already granted."
  else
    echo "::error::Aceris reported an unknown shared-storage access state"
    fail=1
  fi
else
  echo "::error::Aceris did not report its shared-storage access state within 15 seconds"
  fail=1
fi

# Headless emulators do not have reliable physical gamepad/permission-dialog
# interaction. Grant the app-op directly, then verify NativeActivity observes it.
API=$(adb shell getprop ro.build.version.sdk | tr -d '\r')
if [ "$API" -ge 30 ]; then
  adb shell appops set --uid "$PACKAGE" MANAGE_EXTERNAL_STORAGE allow
else
  adb shell pm grant "$PACKAGE" android.permission.READ_EXTERNAL_STORAGE
  adb shell pm grant "$PACKAGE" android.permission.WRITE_EXTERNAL_STORAGE
fi
adb shell am force-stop "$PACKAGE"
adb logcat -c
adb shell am start -W -n "$PACKAGE/android.app.NativeActivity" || {
  adb logcat -d | tail -150
  exit 1
}
if wait_for_log_marker "First application frame presented" 45     && wait_for_log_marker "Shared storage access: granted" 30; then
  echo "First frame and granted shared-storage state verified after relaunch."
else
  echo "::error::Aceris did not restore its first frame and granted storage state."
  adb logcat -d | grep -E "Aceris|aceris|AndroidRuntime|FATAL|linker|ActivityManager.*(org.aceris|died)|#[0-9]{2} pc" | tail -200 || true
  fail=1
fi

if wait_for_log_marker "Games directory ready:" 15; then
  GAMES_DIR=$(aceris_log | sed -n 's/^.*Games directory ready: //p' | tail -n 1 | tr -d '\r')
  case "$GAMES_DIR" in
    */games)
      echo "Aceris confirmed its games directory: $GAMES_DIR"
      ;;
    *)
      echo "::error::Aceris confirmed an unexpected games directory: ${GAMES_DIR:-marker not found}"
      fail=1
      ;;
  esac
else
  DIRECTORY_ERROR=$(aceris_log | grep -E "Games directory (unavailable|is not a directory):" | tail -n 1 || true)
  echo "::error::Aceris did not confirm a usable games directory. ${DIRECTORY_ERROR}"
  fail=1
fi

echo "=== logcat (Aceris / crash related)"
adb logcat -d | grep -E "Aceris|aceris|AndroidRuntime|FATAL|linker|ActivityManager.*(org.aceris|died)|#[0-9]{2} pc" | tail -300
if [ -z "$(adb shell pidof "$PACKAGE")" ]; then
  echo "::error::Aceris is not running at the end of the check"
  adb logcat -d | tail -150
  fail=1
fi
[ $fail -eq 0 ] && echo "Aceris startup and storage access checks passed."
exit $fail
