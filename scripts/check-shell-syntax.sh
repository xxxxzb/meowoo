#!/usr/bin/env bash
set -euo pipefail

# Syntax-checks every tracked shell script and git hook so new scripts cannot drift out of CI.
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

count=0
while IFS= read -r -d '' script; do
  bash -n "$script"
  count=$((count + 1))
done < <(git ls-files -z '*.sh' '.githooks/*')

if [[ "$count" -eq 0 ]]; then
  echo "shell-syntax FAIL: no tracked shell scripts found" >&2
  exit 1
fi
echo "shell-syntax: checked ${count} scripts."
