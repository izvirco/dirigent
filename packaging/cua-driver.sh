#!/bin/sh
# No macOS case: the system gives screen and accessibility access to a signed app, which a
# bare executable in our tarball isn't, so computer use there runs the user's own install.
set -eu

version=0.83.0
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)
    archive=linux-x86_64-binary.tar.gz
    sha256=feb2b9728dd709ddc190676330c0b60354710c6ef3d36ccd3519e0da97c743c5
    file=cua-driver
    ;;
  MINGW*-x86_64 | MSYS*-x86_64)
    archive=windows-x86_64-binary.zip
    sha256=d532b60ee04f5186f585d4875b86ab079e0f07d291055d3c7530e7176300fa57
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
  # Git Bash's GNU tar can't read a zip, and it may lack unzip: https://github.com/git-for-windows/git/issues/6585
  *.zip) "$SYSTEMROOT/System32/tar.exe" -xf "$tmp/$archive" -C "$tmp" "$file" ;;
  *) tar -xzf "$tmp/$archive" -C "$tmp" "./$file" 2>/dev/null || tar -xzf "$tmp/$archive" -C "$tmp" "$file" ;;
esac
install -m 755 "$tmp/$file" "$dest/$file"
curl -fsSL -o "$dest/cua-driver-LICENSE.md" "https://raw.githubusercontent.com/trycua/cua/cua-driver-rs-v$version/LICENSE.md"
echo "Cua Driver $version in $dest"
