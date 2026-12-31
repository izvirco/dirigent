#!/usr/bin/env bash
# Build the Android app: `nix develop .#android -c packaging/android/build.sh [ABI]`.
# ABI is arm64-v8a (phones, the default) or x86_64 (the emulator).
# Writes target/android/dirigent-<version>-<ABI>.apk.
set -euo pipefail

abi=${1:-arm64-v8a}
case $abi in
  arm64-v8a) triple=aarch64-linux-android ;;
  x86_64) triple=x86_64-linux-android ;;
  *) echo "no such ABI: $abi (arm64-v8a or x86_64)" >&2; exit 2 ;;
esac
here=$(cd "$(dirname "$0")" && pwd)
cd "$here/../.."
: "${ANDROID_HOME:?run it in nix develop .#android}"
tools=$(ls -d "$ANDROID_HOME"/build-tools/* | sort -V | tail -1)
android_jar=$(ls "$ANDROID_HOME"/platforms/*/android.jar | sort -V | tail -1)

version=${DIRIGENT_BUILD_VERSION:-$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)}
case $version in
  *-nightly.*) package=dev.sebba.dirigent.nightly name="Dirigent Nightly" scheme=dirigent-nightly icon=dirigent_nightly.png ;;
  *) package=dev.sebba.dirigent name=Dirigent scheme=dirigent icon=dirigent.png ;;
esac

cargo build --release -p dirigent_android --target "$triple"
target=$(cargo metadata --format-version 1 --no-deps | jq -r .target_directory)
backend=$(cargo metadata --format-version 1 --filter-platform "$triple" |
  jq -r '.packages[] | select(.name == "gpui_platform_android") | .manifest_path')

out=$target/android
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$out" "$work/res/values" "$work/res/xml" "$work/res/mipmap-xxxhdpi" "$work/classes" "$work/apk/lib/$abi"

cat > "$work/res/values/values.xml" <<XML
<resources>
  <string name="name">$name</string>
  <string name="scheme">$scheme</string>
  <style name="App" parent="@android:style/Theme.Material.NoActionBar">
    <item name="android:windowBackground">@android:color/black</item>
    <item name="android:statusBarColor">@android:color/transparent</item>
    <item name="android:navigationBarColor">@android:color/transparent</item>
  </style>
</resources>
XML
cat > "$work/res/xml/data_extraction.xml" <<XML
<data-extraction-rules>
  <cloud-backup><exclude domain="root" /></cloud-backup>
  <device-transfer><exclude domain="root" /></device-transfer>
</data-extraction-rules>
XML
cp "dirigent_desktop/assets/$icon" "$work/res/mipmap-xxxhdpi/icon.png"
"$tools/aapt2" compile --dir "$work/res" -o "$work/res.zip"
# Android asks of a version code only that it grows.
"$tools/aapt2" link -o "$work/unaligned.apk" -I "$android_jar" --manifest packaging/android/AndroidManifest.xml \
  --rename-manifest-package "$package" --version-name "$version" --version-code "$(($(date +%s) / 60))" "$work/res.zip"

javac --release 11 -nowarn -classpath "$android_jar" -d "$work/classes" \
  "$(dirname "$backend")/java/dev/zed/gpui/GpuiActivity.java"
"$tools/d8" --release --min-api 28 --lib "$android_jar" --output "$work/apk" $(find "$work/classes" -name '*.class')
cp "$target/$triple/release/libdirigent_android.so" "$work/apk/lib/$abi/"
llvm-strip "$work/apk/lib/$abi/libdirigent_android.so"
(cd "$work/apk" && zip -qX0 "$work/unaligned.apk" classes.dex "lib/$abi/libdirigent_android.so")
"$tools/zipalign" -f -P 16 4 "$work/unaligned.apk" "$work/aligned.apk"

# Android installs an update only if it is signed with the same key: keep the keystore.
keystore=${DIRIGENT_ANDROID_KEYSTORE:-$HOME/.android/dirigent.keystore}
export DIRIGENT_ANDROID_KEYSTORE_PASSWORD=${DIRIGENT_ANDROID_KEYSTORE_PASSWORD:-dirigent}
if [ ! -f "$keystore" ] && [ -z "${DIRIGENT_ANDROID_KEYSTORE:-}" ]; then
  mkdir -p "$(dirname "$keystore")"
  umask 077
  keytool -genkeypair -keystore "$keystore" -storepass:env DIRIGENT_ANDROID_KEYSTORE_PASSWORD -alias dirigent \
    -keyalg RSA -keysize 3072 -validity 20000 -dname "CN=Dirigent" >&2
  echo "made a signing key: $keystore" >&2
fi
apk=$out/dirigent-$version-$abi.apk
"$tools/apksigner" sign --ks "$keystore" --ks-pass env:DIRIGENT_ANDROID_KEYSTORE_PASSWORD --out "$apk" "$work/aligned.apk"
echo "$apk"
