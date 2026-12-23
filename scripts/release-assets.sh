#!/usr/bin/env bash
set -euo pipefail

repo=${GITHUB_REPOSITORY:?}
tag="v${VERSION:?}"
stem="Meowoo-$VERSION-macos-arm64"
zip="$stem.zip"
dmg="$stem.dmg"
manifest=meowoo-update-manifest.json
sums=SHA256SUMS.txt

fail() { echo "::error::$*" >&2; exit 1; }

check_source() {
  local latest
  [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || fail "Invalid version"
  [[ "$(gh api "repos/$repo/commits/refs/heads/main" --jq .sha)" == "$SOURCE_SHA" ]] || fail "main has moved"
  latest=$(gh api "repos/$repo/releases/latest" --jq .tag_name)
  jq -en --arg current "$latest" --arg next "$tag" '
    def version: ltrimstr("v") | split("-")[0] | split(".") | map(tonumber);
    ($next | version) > ($current | version)
  ' >/dev/null || fail "$tag must advance the latest stable release ($latest)"
}

check_draft() {
  check_source
  [[ "$(gh api "repos/$repo/commits/refs/tags/$tag" --jq .sha)" == "$SOURCE_SHA" ]] || fail "Wrong tag commit"
  draft=$(gh release view "$tag" --repo "$repo" --json id,isDraft,isPrerelease,tagName,assets)
  jq -e --arg tag "$tag" --arg zip "$zip" --arg dmg "$dmg" --arg manifest "$manifest" --arg sums "$sums" '
    .id and .isDraft and .tagName == $tag and .isPrerelease == ($tag | contains("-")) and
    ([.assets[].name] - [$zip, $dmg, $manifest, $sums] == [])
  ' <<<"$draft" >/dev/null || fail "Unexpected release or draft contents"
  id=$(jq -r .id <<<"$draft")
  [[ "$id" == "${draft_id:-$id}" ]] || fail "Draft changed during release"
  draft_id="$id"
}

check_asset() {
  jq -e --arg name "$1" --arg digest "sha256:$2" '
    any(.assets[]; .name == $name and .digest == $digest)
  ' <<<"$draft" >/dev/null || fail "Missing or incorrect asset $1"
}

upload_missing() {
  local name digest
  for name in "$@"; do
    digest=$(shasum -a 256 "$name" | cut -d' ' -f1)
    if jq -e --arg name "$name" 'any(.assets[]; .name == $name)' <<<"$draft" >/dev/null; then
      check_asset "$name" "$digest"
    else
      gh release upload "$tag" --repo "$repo" "$name"
    fi
  done
  check_draft
}

check_packages() {
  check_asset "$zip" "$ZIP_SHA256"
  check_asset "$dmg" "$DMG_SHA256"
}

case "${1:?preflight, stage, download or publish}" in
  preflight) check_source ;;
  stage)
    prerelease=false
    if [[ "$tag" == *-* ]]; then prerelease=true; fi
    releases=$(gh api --paginate "repos/$repo/releases?per_page=100" --jq '.[].tag_name')
    if ! grep -Fxq "$tag" <<<"$releases"; then
      gh release create "$tag" --repo "$repo" --verify-tag --draft --prerelease="$prerelease" \
        --target "$SOURCE_SHA" --title "Meowoo $tag" --generate-notes
    fi
    check_draft
    cd "dist/$tag"
    upload_missing "$zip" "$dmg"
    check_packages
    ;;
  download)
    check_draft
    check_packages
    mkdir release-assets
    cd release-assets
    gh release download "$tag" --repo "$repo" --pattern "$zip" --pattern "$dmg"
    printf '%s  %s\n' "$DMG_SHA256" "$dmg" "$ZIP_SHA256" "$zip" >"$sums"
    shasum -a 256 -c "$sums"
    echo "$draft_id" >.draft-id
    ;;
  publish)
    cd release-assets
    draft_id=$(cat .draft-id)
    check_draft
    check_packages
    shasum -a 256 -c "$sums"
    upload_missing "$sums" "$manifest"
    check_packages
    for name in "$sums" "$manifest"; do
      digest=$(shasum -a 256 "$name" | cut -d' ' -f1)
      check_asset "$name" "$digest"
    done
    gh release edit "$tag" --repo "$repo" --verify-tag --draft=false
    ;;
  *) exit 2 ;;
esac
