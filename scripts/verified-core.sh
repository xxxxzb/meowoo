#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
version=v0.30.0
asset="meow-${version}-aarch64-apple-darwin"
digest=67199fd8f10f77238b552f457cd21b7e95a1507e3ac5168a1623da99fa5bf5c6
cache="$PWD/target/meow-core"
mkdir -p "$cache"
cd "$cache"
tmp=$(mktemp .core.XXXXXXXX)
trap 'rm -f "$tmp"' EXIT
archive="$asset.tar.gz"
if [[ ! -f "$archive" ]]; then
  curl -fsSL --retry 3 "https://github.com/meow-rs/meow-rs/releases/download/$version/$archive" -o "$tmp"
  echo "$digest  $tmp" | shasum -a 256 -c - >&2
  mv "$tmp" "$archive"
  tmp=$(mktemp .core.XXXXXXXX)
fi
echo "$digest  $archive" | shasum -a 256 -c - >&2
tar -xOzf "$archive" "$asset/meow" >"$tmp"
chmod 0755 "$tmp"
mv "$tmp" meow
./meow -v >&2
echo "$cache/meow"
