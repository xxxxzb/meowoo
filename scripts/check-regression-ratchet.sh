#!/usr/bin/env bash
set -euo pipefail

# Regression ratchet: a diff that changes Rust sources under crates/*/src must also add or change
# a test (a file under crates/*/tests/, a *tests.rs file, or an added #[test] / #[tokio::test]).
# Usage: scripts/check-regression-ratchet.sh <base-ref>

BASE="${1:?usage: check-regression-ratchet.sh <base-ref>}"
RANGE="${BASE}...HEAD"

changed="$(git diff --name-only "$RANGE")"

src_changed="$(grep -E '^crates/[^/]+/src/.*\.rs$' <<<"$changed" | grep -Ev '(^|/)tests?\.rs$|_tests?\.rs$' || true)"
if [[ -z "$src_changed" ]]; then
  echo "ratchet: no production source changes."
  exit 0
fi

if grep -Eq '^crates/[^/]+/tests/|(^|/)tests?\.rs$|_tests?\.rs$' <<<"$changed"; then
  echo "ratchet: test files changed."
  exit 0
fi

if git diff -U0 "$RANGE" -- 'crates/*/src/*.rs' 'crates/*/src/**/*.rs' | grep -Eq '^\+[[:space:]]*#\[(tokio::)?test'; then
  echo "ratchet: inline tests added."
  exit 0
fi

echo "ratchet FAIL: production sources changed without a permanent regression test:" >&2
echo "$src_changed" >&2
echo "Add a test under crates/*/tests/, a *_tests.rs file, or an inline #[test]." >&2
exit 1
