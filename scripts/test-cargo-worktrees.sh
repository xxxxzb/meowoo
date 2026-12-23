#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -r "$tmp"' EXIT
export CARGO_TARGET_DIR="$tmp/shared" CARGO_BUILD_TARGET_DIR="$tmp/shared"
export CARGO_BUILD_BUILD_DIR="$tmp/shared"
root="$tmp/first"
mkdir -p "$root/src"
printf '[package]\nname = "cache-probe"\nversion = "0.1.0"\nedition = "2024"\n' >"$root/Cargo.toml"
cat >"$root/src/lib.rs" <<'RS'
#[test]
fn compiled_for_this_checkout() {
    let compiled = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).canonicalize().unwrap();
    assert_eq!(compiled, std::env::current_dir().unwrap().canonicalize().unwrap());
}
RS
cp -Rp "$root" "$tmp/second"
for checkout in first second; do
  (
    ROOT_DIR=$tmp/$checkout
    source scripts/cargo-worktree.sh
    cd "$ROOT_DIR"
    cargo test --quiet --offline --lib
  )
done
[[ ! -e "$tmp/shared" ]]
