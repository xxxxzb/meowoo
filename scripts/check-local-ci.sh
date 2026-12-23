#!/usr/bin/env bash
set -euo pipefail

sha="${1:?expected the tested commit SHA}"
tree="${2:?expected the integration tree SHA}"
[[ "$sha" =~ ^[0-9a-f]{40}$ && "$tree" =~ ^[0-9a-f]{40}$ ]] || exit 1
repo="${GITHUB_REPOSITORY:?}"
owner="${repo%%/*}"
for ((attempt=0; ; attempt++)); do
  statuses=$(gh api "repos/$repo/commits/$sha/statuses?per_page=100")
  result=$(jq -r --arg owner "$owner" --arg expected "macOS arm64 tree $tree" '
    (first(.[] | select(.context == "local-ci")) // null) as $s |
    if $s == null then "missing"
    elif $s.creator.login != $owner then "wrong reporter"
    elif $s.state != "success" then $s.state
    elif $s.description != $expected then "different tree"
    else "success" end
  ' <<<"$statuses")
  case "$result" in
    success) echo "Verified $owner/local-ci on $sha ($tree)"; exit 0 ;;
    missing|pending) [[ "$attempt" -lt "${LOCAL_CI_RETRIES:-0}" ]] || break; sleep 5 ;;
    *) break ;;
  esac
done
echo "::error::local-ci on $sha: $result. Sync with main, run ./scripts/ci.sh --report from the trusted Mac, then re-run CI Gate." >&2
exit 1
