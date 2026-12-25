#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
./scripts/test-cargo-worktrees.sh
# Read-only mock uploads must be removable without prompting on a terminal.
exec </dev/null
test_dir=$(mktemp -d)
trap 'rm -r "$test_dir"' EXIT
mkdir "$test_dir/scripts" "$test_dir/bin" "$test_dir/remote"
cp scripts/{check-local-ci,release-assets,release-macos}.sh "$test_dir/scripts/"
cd "$test_dir"
unset GH_TOKEN GITHUB_TOKEN
export PATH="$test_dir/bin:$PATH" FIXTURE="$test_dir"
export GITHUB_REPOSITORY=xxxxzb/meowoo VERSION=1.2.3 LOCAL_CI_RETRIES=0
export SOURCE_SHA=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa TREE=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
export TAG="v$VERSION" ZIP="Meowoo-$VERSION-macos-arm64.zip" DMG="Meowoo-$VERSION-macos-arm64.dmg"
printf 'version = "%s"\n' "$VERSION" >Cargo.toml

cat >bin/git <<'MOCK'
#!/usr/bin/env bash
set -eu
case "$*" in
  'rev-parse HEAD'|"rev-parse refs/tags/$TAG^{commit}") echo "$SOURCE_SHA" ;;
  'rev-parse HEAD^{tree}') echo "$TREE" ;;
  'remote get-url --push --all origin') echo "https://github.com/$GITHUB_REPOSITORY" ;;
  "show-ref --verify --quiet refs/tags/$TAG") test -e "$FIXTURE/tag-created" ;;
  "tag -a $TAG "*) touch "$FIXTURE/tag-created" ;;
  "ls-remote --tags origin refs/tags/$TAG"|'status --porcelain'|"push origin refs/tags/$TAG") ;;
  *) echo "Unexpected git $*" >&2; exit 2 ;;
esac
MOCK

cat >bin/gh <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
remote="$FIXTURE/remote"
case "$1 $2" in
  'repo view') echo "$GITHUB_REPOSITORY" ;;
  'api user') echo xxxxzb ;;
  "api repos/$GITHUB_REPOSITORY/commits/$SOURCE_SHA/statuses?per_page=100") cat "$FIXTURE/statuses" ;;
  "api repos/$GITHUB_REPOSITORY/commits/refs/heads/main") echo "${MAIN_SHA:-$SOURCE_SHA}" ;;
  "api repos/$GITHUB_REPOSITORY/commits/refs/tags/$TAG") echo "${TAG_SHA:-$SOURCE_SHA}" ;;
  "api repos/$GITHUB_REPOSITORY/releases/latest") echo "${LATEST:-v1.2.2}" ;;
  'api --paginate')
    if [[ -e "$FIXTURE/draft-created" ]]; then cat "$FIXTURE/draft-created"; fi
    ;;
  "api repos/$GITHUB_REPOSITORY/releases/123")
    jq -n --arg tag "$(cat "$FIXTURE/draft-created")" --arg sha "${TARGET:-$SOURCE_SHA}" \
      --arg owner "${AUTHOR:-xxxxzb}" --argjson draft "${DRAFT:-true}" \
      '{id:123,tag_name:$tag,draft:$draft,prerelease:false,author:{login:$owner},target_commitish:$sha}'
    ;;
  "api repos/$GITHUB_REPOSITORY/releases/123/assets?per_page=100")
    if [[ -f "$FIXTURE/read-failed" ]]; then rm "$FIXTURE/read-failed"; exit 1; fi
    {
      if [[ -f "$FIXTURE/starter" ]]; then cat "$FIXTURE/starter"; fi
      for file in "$remote"/*; do
        [[ -f "$file" ]] || continue
        hash=$(shasum -a 256 "$file" | cut -d' ' -f1)
        jq -n --arg name "${file##*/}" --arg hash "$hash" '{name:$name,state:"uploaded",digest:("sha256:"+$hash)}'
      done
    } | jq -s .
    ;;
  'api --method')
    case "$3 $4" in
      "DELETE repos/$GITHUB_REPOSITORY/releases/assets/456")
        [[ -e "$FIXTURE/starter" ]] || exit 2
        mv "$FIXTURE/starter" "$FIXTURE/deleted"
        ;;
      "PATCH repos/$GITHUB_REPOSITORY/releases/123")
        [[ "$*" == *"tag_name=$TAG"* && "$*" == *"target_commitish=$SOURCE_SHA"* && "$*" == *"draft=true"* ]] || exit 2
        echo "$TAG" >"$FIXTURE/draft-created"
        ;;
      *) echo "Unexpected gh $*" >&2; exit 2 ;;
    esac
    ;;
  'release create')
    [[ "$*" == *--draft* && "$*" == *--verify-tag* && ! -e "$FIXTURE/draft-created" ]] || exit 2
    echo "$TAG" >"$FIXTURE/draft-created"
    ;;
  'release view')
    [[ "$(cat "$FIXTURE/draft-created")" == "$TAG" ]] || exit 1
    jq -n --arg tag "$TAG" --argjson id "${DRAFT_ID:-123}" --argjson draft "${DRAFT:-true}" \
      --arg owner "${AUTHOR:-xxxxzb}" --arg sha "${TARGET:-$SOURCE_SHA}" \
      '{databaseId:$id,author:{login:$owner},targetCommitish:$sha,isDraft:$draft,isPrerelease:false,tagName:$tag}'
    ;;
  'release upload')
    echo "$6" >>"$FIXTURE/uploads"
    [[ ! -e "$remote/$6" ]] || exit 2
    if [[ -e "$FIXTURE/starter" && $(jq -r .name "$FIXTURE/starter") == "$6" ]]; then exit 2; fi
    if [[ "$6" == "${FAIL_UPLOAD:-}" ]]; then exit 1; fi
    if [[ "$6" == "${INTERRUPT:-}" && ! -e "$FIXTURE/deleted" ]]; then
      jq -n --arg name "$6" --argjson size "$(wc -c <"$6")" \
        '{id:456,name:$name,state:"starter",size:$size,digest:null,uploader:{login:"xxxxzb"},updated_at:"2025-01-01T00:00:00Z"}' >"$FIXTURE/starter"
      exit 1
    fi
    cp "$6" "$remote/"
    if [[ "$6" == "${LOSE_RESPONSE:-}" ]]; then exit 1; fi
    ;;
  'release download') cp "$remote/$ZIP" "$remote/$DMG" . ;;
  'release edit') [[ "$*" == *--draft=false* ]] && touch "$FIXTURE/published" ;;
  'workflow run') echo "$*" >"$FIXTURE/dispatch" ;;
  *) echo "Unexpected gh $*" >&2; exit 2 ;;
esac
MOCK
cat >bin/sleep <<'MOCK'
#!/usr/bin/env bash
set -eu
echo "$1" >>"$FIXTURE/sleeps"
if [[ -f "$FIXTURE/finish-upload" ]]; then
  mv "$FIXTURE/finish-upload" "$FIXTURE/remote/$DMG"
  rm "$FIXTURE/starter"
fi
MOCK
chmod +x bin/gh bin/git bin/sleep

reject() {
  local message="$1"
  shift
  if "$@" >output 2>&1 || ! grep -Fq "$message" output; then
    cat output >&2
    echo "Expected '$message' from $*" >&2
    exit 1
  fi
}

gate=(./scripts/check-local-ci.sh "$SOURCE_SHA" "$TREE")
echo '[]' >statuses
reject missing "${gate[@]}"
good=$(jq -n --arg tree "$TREE" '{context:"local-ci",creator:{login:"xxxxzb"},state:"success",description:("macOS arm64 tree "+$tree)}')
for state in failure pending error; do
  jq --arg state "$state" '[(.state=$state), .]' <<<"$good" >statuses
  reject "$state" "${gate[@]}"
done
jq '[(.creator.login="other"), .]' <<<"$good" >statuses
reject "wrong reporter" "${gate[@]}"
jq '[.]' <<<"$good" >statuses
reject "different tree" ./scripts/check-local-ci.sh "$SOURCE_SHA" "$SOURCE_SHA"
"${gate[@]}"

cat >scripts/package-macos.sh <<'MOCK'
#!/usr/bin/env bash
set -eu
mkdir dist
cd dist
for file in "$ZIP" "$DMG"; do
  echo "$file" >"$file"
  shasum -a 256 "$file" >"$file.sha256"
done
MOCK
cat >scripts/ci.sh <<'MOCK'
#!/usr/bin/env bash
[[ "$1" == --report ]] || exit 2
touch "$FIXTURE/ci-verified"
MOCK
for name in scripts/verified-core.sh bin/uv bin/hdiutil bin/unzip; do
  printf '#!/bin/bash\nexit 0\n' >"$name"
done
echo test >scripts/app-update.pub
chmod +x scripts/*.sh bin/*
echo "Testing release with a simulated GitHub repository."
touch read-failed
FAIL_UPLOAD="$DMG" INTERRUPT="$ZIP" reject "after 4 attempts" ./scripts/release-macos.sh --publish
[[ ! -e dispatch && -f tag-created && -f draft-created && -f ci-verified && -f deleted ]]
[[ $(cat "dist/$TAG/.draft-id") == 123 && $(grep -cF "$ZIP" uploads) == 2 && $(grep -cF "$DMG" uploads) == 4 ]]
[[ $(tail -3 sleeps | paste -sd ',' -) == 2,4,8 ]]
ZIP_SHA256=$(cut -d' ' -f1 "dist/$TAG/$ZIP.sha256")
DMG_SHA256=$(cut -d' ' -f1 "dist/$TAG/$DMG.sha256")
export ZIP_SHA256 DMG_SHA256
resume=(./scripts/release-macos.sh --resume)
assets=./scripts/release-assets.sh
MAIN_SHA=stale reject "main has moved" "${resume[@]}"
LATEST="$TAG" reject "must advance" "${resume[@]}"
chmod u+w "dist/$TAG/$ZIP"
echo changed >"dist/$TAG/$ZIP"
reject "FAILED" "${resume[@]}"
echo "$ZIP" >"dist/$TAG/$ZIP"
DRAFT_ID=321 reject "Draft changed" "${resume[@]}"
echo untagged-123abc >draft-created
AUTHOR=other reject "Unexpected release" "${resume[@]}"
TARGET=stale reject "Unexpected release" "${resume[@]}"
DRAFT=false reject "Unexpected release" "${resume[@]}"
[[ $(cat draft-created) == untagged-123abc && ! -e dispatch ]]
LOSE_RESPONSE="$DMG" ./scripts/release-macos.sh --publish >mock-output
[[ $(cat draft-created) == "$TAG" && $(grep -cF "$ZIP" uploads) == 2 && $(grep -cF "$DMG" uploads) == 5 ]]
grep -q "dmg_sha256=$DMG_SHA256" dispatch
grep -q "draft_id=123" dispatch
reject "already exists" ./scripts/release-macos.sh --publish
rm dispatch "remote/$DMG"
for change in '.uploader.login="stranger"' '.digest="sha256:bad"' '.size=123456' '.state="uploaded"' '.name="unknown"' '.id=null'; do
  jq --arg name "$DMG" ".name = \$name | .size = 0 | $change" deleted >starter
  reject "asset" "${resume[@]}"
  [[ -e starter && ! -e dispatch && ! -e "remote/$DMG" ]]
done
cp deleted starter
reject "Unexpected draft assets" "${resume[@]}"
jq --arg name "$DMG" '.name=$name | .size=0 | .updated_at=(now|todateiso8601)' deleted >starter
cp "dist/$TAG/$DMG" finish-upload
"${resume[@]}" >mock-output
[[ ! -e starter && -s dispatch && $(grep -cF "$DMG" uploads) == 5 ]]
rm dispatch "remote/$DMG"
jq --arg name "$DMG" '.name=$name | .size=0' deleted >starter
"${resume[@]}" >mock-output
[[ ! -e starter && -s dispatch && $(grep -cF "$ZIP" uploads) == 2 ]]
export RELEASE_DRAFT_ID=123
TAG_SHA=stale reject "Wrong tag commit" "$assets" download
DRAFT=false reject "Unexpected release" "$assets" download
ZIP_SHA256="$DMG_SHA256" reject "incorrect asset" "$assets" download
DRAFT_ID=321 reject "Draft changed" "$assets" download
"$assets" download
echo fixture >release-assets/meowoo-update-manifest.json
DRAFT_ID=321 reject "Draft changed" "$assets" publish
echo collision >remote/meowoo-update-manifest.json
reject "incorrect asset" "$assets" publish
[[ ! -e published && ! -e remote/SHA256SUMS.txt && $(cat remote/meowoo-update-manifest.json) == collision ]]
rm remote/meowoo-update-manifest.json
jq '.name="meowoo-update-manifest.json" | .size=0 | .uploader.login="github-actions[bot]"' deleted >starter
LOSE_RESPONSE=meowoo-update-manifest.json "$assets" publish
[[ -e published && -s remote/SHA256SUMS.txt && ! -e starter ]]
[[ $(grep -cFx SHA256SUMS.txt uploads) == 1 && $(grep -cFx meowoo-update-manifest.json uploads) == 1 ]]
echo "Pipeline checks passed."
