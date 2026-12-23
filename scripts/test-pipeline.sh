#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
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
  'api --paginate') if [[ -e "$FIXTURE/draft-created" ]]; then echo "$TAG"; fi ;;
  'release create') [[ "$*" == *--draft* && "$*" == *--verify-tag* ]] || exit 2; touch "$FIXTURE/draft-created" ;;
  'release view')
    for file in "$remote"/*; do
      [[ -f "$file" ]] || continue
      hash=$(shasum -a 256 "$file" | cut -d' ' -f1)
      jq -n --arg name "${file##*/}" --arg hash "$hash" '{name:$name,digest:("sha256:"+$hash)}'
    done | jq -s --arg tag "$TAG" --arg id "${DRAFT_ID:-initial}" --argjson draft "${DRAFT:-true}" \
      '{id:$id,isDraft:$draft,isPrerelease:false,tagName:$tag,assets:.}'
    ;;
  'release upload')
    [[ ! -e "$remote/$6" ]] || exit 2
    cp "$6" "$remote/"
    ;;
  'release download') cp "$remote/$ZIP" "$remote/$DMG" . ;;
  'release edit') [[ "$*" == *--draft=false* ]] && touch "$FIXTURE/published" ;;
  'workflow run') echo "$*" >"$FIXTURE/dispatch" ;;
  *) echo "Unexpected gh $*" >&2; exit 2 ;;
esac
MOCK
chmod +x bin/gh bin/git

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
./scripts/release-macos.sh --publish >mock-output
[[ -s dispatch && -f tag-created && -f draft-created && -f ci-verified ]] || exit 1
reject "already exists" ./scripts/release-macos.sh --publish
rm dispatch "remote/$DMG"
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
"${resume[@]}" >mock-output
grep -q "dmg_sha256=$DMG_SHA256" dispatch || exit 1
TAG_SHA=stale reject "Wrong tag commit" "$assets" download
DRAFT=false reject "Unexpected release" "$assets" download
ZIP_SHA256="$DMG_SHA256" reject "incorrect asset" "$assets" download
"$assets" download
echo fixture >release-assets/meowoo-update-manifest.json
DRAFT_ID=replaced reject "Draft changed" "$assets" publish
echo collision >remote/meowoo-update-manifest.json
reject "incorrect asset" "$assets" publish
[[ ! -e published ]] || exit 1
cp release-assets/meowoo-update-manifest.json remote/
"$assets" publish
[[ -e published && -s remote/SHA256SUMS.txt ]] || exit 1
echo "Pipeline checks passed."
