#!/usr/bin/env bash
set -euo pipefail

repo=${GITHUB_REPOSITORY:?}
tag="v${VERSION:?}"
stem="Meowoo-$VERSION-macos-arm64"
zip="$stem.zip"
dmg="$stem.dmg"
manifest=meowoo-update-manifest.json
sums=SHA256SUMS.txt
prerelease=false
if [[ "$tag" == *-* ]]; then prerelease=true; fi

fail() { echo "::error::$*" >&2; exit 1; }
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || fail "Invalid version"

read_gh() {
  local response delay
  for delay in 0 2 4 8; do
    if (( delay )); then
      echo "Retrying GitHub query in ${delay}s..." >&2
      sleep "$delay"
    fi
    if response=$(gh "$@"); then
      printf '%s\n' "$response"
      return
    fi
  done
  fail "GitHub query failed after 4 attempts"
}

check_source() {
  local latest main
  main=$(read_gh api "repos/$repo/commits/refs/heads/main" --jq .sha)
  [[ "$main" == "$SOURCE_SHA" ]] || fail "main has moved"
  latest=$(read_gh api "repos/$repo/releases/latest" --jq .tag_name)
  jq -en --arg current "$latest" --arg next "$tag" '
    def version: ltrimstr("v") | split("-")[0] | split(".") | map(tonumber);
    ($next | version) > ($current | version)
  ' >/dev/null || fail "$tag must advance the latest stable release ($latest)"
}

check_tag() {
  local commit
  check_source
  commit=$(read_gh api "repos/$repo/commits/refs/tags/$tag" --jq .sha)
  [[ "$commit" == "$SOURCE_SHA" ]] || fail "Wrong tag commit"
}

check_draft() {
  local draft id
  check_tag
  draft=$(read_gh release view "$tag" --repo "$repo" --json databaseId,author,isDraft,isPrerelease,tagName,targetCommitish)
  jq -e --arg tag "$tag" --arg owner "${repo%%/*}" --arg sha "$SOURCE_SHA" --argjson pre "$prerelease" '
    .isDraft == true and .tagName == $tag and .isPrerelease == $pre and
    .author.login == $owner and .targetCommitish == $sha
  ' <<<"$draft" >/dev/null || fail "Unexpected release or draft contents"
  id=$(jq -r .databaseId <<<"$draft")
  [[ "$id" =~ ^[1-9][0-9]*$ && "$id" == "${draft_id-$id}" ]] || fail "Draft changed during release"
  draft_id="$id"
  read_assets
}

read_assets() {
  # The embedded assets array can omit interrupted uploads in the starter state.
  assets=$(read_gh api "repos/$repo/releases/$draft_id/assets?per_page=100")
  jq -e --arg zip "$zip" --arg dmg "$dmg" --arg manifest "$manifest" --arg sums "$sums" '
    type == "array" and ([.[].name] - [$zip, $dmg, $manifest, $sums] == []) and
    (unique_by(.name) | length) == length and all(.[]; .state == "uploaded" or .state == "starter")
  ' <<<"$assets" >/dev/null || fail "Unexpected draft assets"
  if uploaded "$zip"; then check_asset "$zip" "$ZIP_SHA256"; fi
  if uploaded "$dmg"; then check_asset "$dmg" "$DMG_SHA256"; fi
}

open_draft() {
  local releases saved
  unset draft_id
  if [[ -f .draft-id ]]; then
    draft_id=$(cat .draft-id)
    [[ "$draft_id" =~ ^[1-9][0-9]*$ ]] || fail "Invalid saved draft ID"
  fi
  releases=$(read_gh api --paginate "repos/$repo/releases?per_page=100" --jq '.[].tag_name')
  if ! grep -Fxq "$tag" <<<"$releases"; then
    check_tag
    if [[ -n "${draft_id:-}" ]]; then
      saved=$(read_gh api "repos/$repo/releases/$draft_id")
      jq -e --arg id "$draft_id" --arg owner "${repo%%/*}" --arg sha "$SOURCE_SHA" --argjson pre "$prerelease" '
        (.id | tostring) == $id and .draft == true and .prerelease == $pre and
        .author.login == $owner and .target_commitish == $sha and (.tag_name | test("^untagged-[0-9a-f]+$"))
      ' <<<"$saved" >/dev/null || fail "Unexpected release for saved draft"
      read_assets
      gh api --method PATCH "repos/$repo/releases/$draft_id" -f tag_name="$tag" -f target_commitish="$SOURCE_SHA" \
        -F draft=true -F prerelease="$prerelease" --silent
    else
      gh release create "$tag" --repo "$repo" --verify-tag --draft --prerelease="$prerelease" \
        --target "$SOURCE_SHA" --title "Meowoo $tag" --generate-notes
    fi
  fi
  check_draft
  echo "$draft_id" >.draft-id.tmp
  mv .draft-id.tmp .draft-id
}

check_asset() {
  jq -e --arg name "$1" --arg digest "sha256:$2" '
    any(.[]; .name == $name and .state == "uploaded" and .digest == $digest)
  ' <<<"$assets" >/dev/null || fail "Missing or incorrect asset $1"
}

uploaded() {
  jq -e --arg name "$1" 'any(.[]; .name == $name and .state == "uploaded")' <<<"$assets" >/dev/null
}

asset_named() {
  jq -Sc --arg name "$1" '.[] | select(.name == $name)' <<<"$assets"
}

remove_starter() {
  local name="$1" entry="$2" uploader="${repo%%/*}" id age current
  if [[ "$name" == "$manifest" || "$name" == "$sums" ]]; then uploader='github-actions[bot]'; fi
  jq -e --arg uploader "$uploader" --argjson size "$(wc -c <"$name")" '
    .state == "starter" and .digest == null and .uploader.login == $uploader and
    (.size == 0 or .size == $size) and (.id | type == "number" and . > 0 and floor == .)
  ' <<<"$entry" >/dev/null || fail "Unexpected incomplete asset $name"
  id=$(jq -r .id <<<"$entry")
  age=$(jq -r 'now - (.updated_at | fromdateiso8601) | floor' <<<"$entry")
  (( age >= -60 )) || fail "Unexpected timestamp for asset $name"
  if (( age < 60 )); then
    echo "Waiting for pending asset $name before rechecking..."
    sleep "$((60 - age))"
  fi
  check_draft
  current=$(asset_named "$name")
  if [[ -z "$current" ]] || uploaded "$name"; then return; fi
  [[ "$current" == "$entry" ]] || fail "Pending asset changed: $name"
  echo "Removing interrupted upload of $name (asset $id)"
  gh api --method DELETE "repos/$repo/releases/assets/$id" --silent || echo "Rechecking interrupted upload of $name..." >&2
  check_draft
}

upload_asset() {
  local name="$1" digest="$2" delay entry
  for delay in 0 2 4 8; do
    if (( delay )); then
      echo "Retrying $name in ${delay}s..." >&2
      sleep "$delay"
      check_draft
    fi
    entry=$(asset_named "$name")
    if [[ -n "$entry" ]] && ! uploaded "$name"; then
      remove_starter "$name" "$entry"
      entry=$(asset_named "$name")
    fi
    if [[ -z "$entry" ]]; then
      gh release upload "$tag" --repo "$repo" "$name" || echo "Checking $name after interrupted upload..." >&2
      check_draft
    fi
    if uploaded "$name"; then
      check_asset "$name" "$digest"
      return
    fi
  done
  fail "Upload of $name failed after 4 attempts"
}

check_packages() {
  check_asset "$zip" "$ZIP_SHA256"
  check_asset "$dmg" "$DMG_SHA256"
}

case "${1:?preflight, stage, download or publish}" in
  preflight) check_source ;;
  stage)
    cd "dist/$tag"
    open_draft
    upload_asset "$zip" "$ZIP_SHA256"
    upload_asset "$dmg" "$DMG_SHA256"
    check_packages
    ;;
  download)
    draft_id=${RELEASE_DRAFT_ID:?}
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
    sums_digest=$(shasum -a 256 "$sums" | cut -d' ' -f1)
    manifest_digest=$(shasum -a 256 "$manifest" | cut -d' ' -f1)
    if uploaded "$manifest"; then check_asset "$manifest" "$manifest_digest"; fi
    upload_asset "$sums" "$sums_digest"
    upload_asset "$manifest" "$manifest_digest"
    check_packages
    check_asset "$sums" "$sums_digest"
    check_asset "$manifest" "$manifest_digest"
    gh release edit "$tag" --repo "$repo" --verify-tag --draft=false
    ;;
  *) exit 2 ;;
esac
