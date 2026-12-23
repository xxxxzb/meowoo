#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
mode=${1:---prepare}
if [[ $# -gt 1 || ( "$mode" != --prepare && "$mode" != --publish && "$mode" != --resume ) ]]; then
  echo "Usage: $0 [--prepare|--publish|--resume]" >&2
  exit 2
fi

unset MEOWOO_APP_UPDATE_PRIVATE_KEY MEOW_APP_UPDATE_PRIVATE_KEY CARGO_TARGET_DIR
unset MEOWOO_APP_UPDATE_PUBLIC_KEY MEOW_APP_UPDATE_PUBLIC_KEY CI_STATUS_CONTEXT
GITHUB_REPOSITORY=xxxxzb/meowoo
SOURCE_SHA=$(git rev-parse HEAD)
VERSION=$(awk -F'"' '/^version[[:space:]]*=/{print $2;exit}' Cargo.toml)
export GITHUB_REPOSITORY SOURCE_SHA VERSION
tag="v$VERSION"
stage="dist/$tag"
zip="Meowoo-$VERSION-macos-arm64.zip"
dmg="Meowoo-$VERSION-macos-arm64.dmg"

fail() { echo "$*" >&2; exit 1; }
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || fail "Invalid workspace version"

require_main() {
  local changes origin
  changes=$(git status --porcelain)
  if [[ -n "$changes" || "$(git rev-parse HEAD)" != "$SOURCE_SHA" ]]; then
    fail "Release requires an unchanged, clean checkout."
  fi
  origin=$(git remote get-url --push --all origin)
  case "${origin%.git}" in
    "https://github.com/$GITHUB_REPOSITORY"|"git@github.com:$GITHUB_REPOSITORY") ;;
    *) fail "Unexpected push location for origin" ;;
  esac
  [[ "$(gh repo view --json nameWithOwner --jq .nameWithOwner)" == "$GITHUB_REPOSITORY" ]] || fail "Wrong repository"
  [[ "$(gh api user --jq .login)" == "${GITHUB_REPOSITORY%%/*}" ]] || fail "Use the repository owner account"
  ./scripts/release-assets.sh preflight
}

if [[ "$mode" != --prepare ]]; then
  require_main
  if [[ "$mode" == --publish && -f "$stage/source-sha" && ! -e "$stage/.signing-requested" ]]; then
    echo "Resuming staged release $tag."
    mode=--resume
  fi
  if [[ "$mode" == --publish ]]; then
    tags=$(git ls-remote --tags origin "refs/tags/$tag")
    if [[ -n "$tags" || -e "$stage" ]] || git show-ref --verify --quiet "refs/tags/$tag"; then
      fail "Tag or local staging directory for $tag already exists. Use --resume for an interrupted release."
    fi
    ./scripts/ci.sh --report
    require_main
  fi
fi

if [[ "$mode" != --resume ]]; then
  public_key=$(cat scripts/app-update.pub)
  uv run python scripts/generate-app-update-manifest.py --validate-public-key --public-key-file scripts/app-update.pub >/dev/null
  core=$(./scripts/verified-core.sh)
  MEOWOO_APP_UPDATE_PUBLIC_KEY="$public_key" ./scripts/package-macos.sh --no-install --arch arm64 --core "$core" --version "$VERSION" --dmg --zip
  (cd dist && shasum -a 256 -c "$zip.sha256" "$dmg.sha256")
  hdiutil verify "dist/$dmg" >/dev/null
  unzip -tq "dist/$zip"
  uv run python scripts/verify-release-zip.py "dist/$zip" "$VERSION"
  if [[ "$mode" == --prepare ]]; then
    echo "Local packages verified. Nothing uploaded."
    exit 0
  fi
  require_main
  mkdir "$stage"
  cp "dist/$zip" "dist/$dmg" "dist/$zip.sha256" "dist/$dmg.sha256" "$stage/"
  echo "$SOURCE_SHA" >"$stage/source-sha"
  chmod a-w "$stage"/*
fi

[[ "$(cat "$stage/source-sha")" == "$SOURCE_SHA" ]] || fail "Missing original release files for this commit"
(cd "$stage" && shasum -a 256 -c "$zip.sha256" "$dmg.sha256")
ZIP_SHA256=$(shasum -a 256 "$stage/$zip" | cut -d' ' -f1)
DMG_SHA256=$(shasum -a 256 "$stage/$dmg" | cut -d' ' -f1)
export ZIP_SHA256 DMG_SHA256
require_main
./scripts/check-local-ci.sh "$SOURCE_SHA" "$(git rev-parse 'HEAD^{tree}')"
if ! git show-ref --verify --quiet "refs/tags/$tag"; then
  git tag -a "$tag" "$SOURCE_SHA" -m "Meowoo $tag"
fi
[[ "$(git rev-parse "refs/tags/$tag^{commit}")" == "$SOURCE_SHA" ]] || fail "Wrong local tag commit"
git push origin "refs/tags/$tag"
if ! ./scripts/release-assets.sh stage; then
  fail "Draft upload stopped. Check the error, then run ./scripts/release-macos.sh --resume to retry."
fi
draft_id=$(cat "$stage/.draft-id")
gh workflow run release.yml --repo "$GITHUB_REPOSITORY" --ref main -f "version=$VERSION" -f "source_sha=$SOURCE_SHA" \
  -f "draft_id=$draft_id" -f "zip_sha256=$ZIP_SHA256" -f "dmg_sha256=$DMG_SHA256"
touch "$stage/.signing-requested"
echo "Signing requested. Check the Release macOS run for publication status."
