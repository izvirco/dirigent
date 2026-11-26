#!/bin/sh
# No macOS case: the system gives screen and accessibility access to a signed app, which a
# bare executable in our tarball isn't, so computer use there runs the user's own install.
set -eu

version=0.62.1
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)
    archive=linux-x86_64-binary.tar.gz
    sha256=2900f9860f62e9d95994243f68695fb08d930800d1e7045ca5d98c16023631c0
    file=cua-driver
    ;;
  MINGW*-x86_64 | MSYS*-x86_64)
    archive=windows-x86_64-binary.zip
    sha256=6fce4254c42dfbf1cbd2d03340da259c5e3cd0d31254907322629c2d89675d9d
    file=cua-driver.exe
    ;;
  *)
    echo "no Cua Driver is shipped for $(uname -s) $(uname -m)" >&2
    exit 1
    ;;
esac
dest=${1:?usage: packaging/cua-driver.sh DEST}
mkdir -p "$dest"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

curl -fsSL -o "$tmp/$archive" "https://github.com/trycua/cua/releases/download/cua-driver-rs-v$version/cua-driver-rs-$version-$archive"
echo "$sha256  $tmp/$archive" | sha256sum -c >/dev/null
case $archive in
  *.zip) unzip -q "$tmp/$archive" "$file" -d "$tmp" ;;
  *) tar -xzf "$tmp/$archive" -C "$tmp" "./$file" 2>/dev/null || tar -xzf "$tmp/$archive" -C "$tmp" "$file" ;;
esac
install -m 755 "$tmp/$file" "$dest/$file"
curl -fsSL -o "$dest/cua-driver-LICENSE.md" "https://raw.githubusercontent.com/trycua/cua/cua-driver-rs-v$version/LICENSE.md"
echo "Cua Driver $version in $dest"
