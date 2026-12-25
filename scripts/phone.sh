#!/usr/bin/env bash
# The Android app on an emulator of its own, without a window.
# Guide: testing.md (The Android app).
#
#   scripts/phone.sh start        boot the emulator (made on the first start) and wait for it
#   scripts/phone.sh install      build the APK for it, install and open it
#   scripts/phone.sh shot FILE    a picture of its screen (1080x2400 png)
#   scripts/phone.sh log          the app's log
#   scripts/phone.sh adb ARGS...  adb on it: `adb shell input tap X Y`, `… input text`, `… input keyevent 4` (Back)
#   scripts/phone.sh stop         shut it down
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
[ -n "${ANDROID_HOME:-}" ] && [ -d "$ANDROID_HOME/emulator" ] ||
  exec nix develop --option warn-dirty false "$ROOT#android-emulator" -c "$ROOT/scripts/phone.sh" "$@"

DIR=/tmp/dirigent-phone-$(id -un)
PORT=5584
APP=dev.sebba.dirigent
export ANDROID_USER_HOME=$DIR ANDROID_AVD_HOME=$DIR/avd
phone() { adb -s "emulator-$PORT" "$@"; }

case "${1:-}" in
  start)
    mkdir -p "$DIR/avd/phone.avd"
    echo "path=$DIR/avd/phone.avd" >"$DIR/avd/phone.ini"
    image=$(cd "$ANDROID_HOME" && ls -d system-images/*/*/x86_64 | tail -1)
    cat >"$DIR/avd/phone.avd/config.ini" <<INI
abi.type=x86_64
hw.cpu.arch=x86_64
hw.cpu.ncore=4
hw.ramSize=3072
hw.lcd.width=1080
hw.lcd.height=2400
hw.lcd.density=420
hw.keyboard=no
disk.dataPartition.size=4G
image.sysdir.1=$image/
INI
    setsid "$ANDROID_HOME/emulator/emulator" -avd phone -port "$PORT" -no-window -no-audio -no-boot-anim -no-snapshot \
      -gpu swiftshader_indirect >"$DIR/emulator.log" 2>&1 </dev/null &
    for _ in $(seq 1 180); do
      if [ "$(phone shell getprop sys.boot_completed 2>/dev/null)" = 1 ]; then
        # On a busy machine Android's own apps stop responding, and it says so over ours.
        phone shell settings put global hide_error_dialogs 1
        echo "emulator-$PORT is up"
        exit
      fi
      sleep 1
    done
    echo "the emulator didn't boot in 3 minutes, see $DIR/emulator.log" >&2
    exit 1
    ;;
  install)
    apk=$("$ROOT/packaging/android/build.sh" x86_64 | tail -1)
    phone install -r "$apk"
    phone shell am force-stop "$APP"
    phone shell am start -W -n "$APP/dev.zed.gpui.GpuiActivity"
    ;;
  shot) phone exec-out screencap -p >"$2" ;;
  log) phone logcat -d -s RustStdoutStderr AndroidRuntime ;;
  adb) phone "${@:2}" ;;
  stop) phone emu kill ;;
  *) sed -n '2,10p' "$0" >&2; exit 2 ;;
esac
