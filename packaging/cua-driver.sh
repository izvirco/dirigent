#!/bin/sh
# No macOS case: the system gives screen and accessibility access to a signed app, which a
# bare executable in our tarball isn't, so computer use there runs the user's own install.
set -eu

version=0.91.0
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)
    archive=linux-x86_64-binary.tar.gz
    sha256=c561b163cbb2503104718aa448587667e8f06ef2ca9d5de297a115e4a813eb9b
    file=cua-driver
    ;;
  MINGW*-x86_64 | MSYS*-x86_64)
    archive=windows-x86_64-binary.zip
    sha256=663faed3a91760a0a41f86246b5ad22cca34e4561986466e2a8edaed8e280f9f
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
