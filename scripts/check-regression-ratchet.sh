#!/usr/bin/env bash
set -euo pipefail

# Regression ratchet:
# 1. Production UI changes (crates/meowoo-ui/src/) require a UI regression test in
#    the page_regression_tests module, crates/meowoo-ui/tests/, or an inline #[test].
# 2. State machine changes (core_machine.rs / app_update_machine.rs) require a corresponding
#    formal model test or inline #[test].
# 3. Any other crates/*/src/*.rs production change requires a permanent test change.
# Usage: scripts/check-regression-ratchet.sh <base-ref> [head-ref]

BASE="${1:?usage: check-regression-ratchet.sh <base-ref> [head-ref]}"
HEAD_REF="${2:-HEAD}"
RANGE="${BASE}...${HEAD_REF}"

changed="$(git diff --name-only "$RANGE")"

ui_suite='^crates/meowoo-ui/src/page_regression_tests(/.*)?\.rs$'
src_tests="(^|/)tests?\.rs$|_tests?\.rs$|^crates/meowoo/src/backend/tests/.*\.rs$|$ui_suite"
src_changed="$(grep -E '^crates/[^/]+/src/.*\.rs$' <<<"$changed" | grep -Ev "$src_tests" || true)"
if [[ -z "$src_changed" ]]; then
  echo "ratchet: no production source changes."
  exit 0
fi

# Consume full git diff output (no `grep -q`) so large diffs never trip SIGPIPE (141) under pipefail.
diff_adds_test() {
  git diff -U0 "$RANGE" -- "$@" | grep -E '^\+[[:space:]]*#\[(tokio::)?test' >/dev/null
}

failed=0

ui_src_changed="$(grep -E '^crates/meowoo-ui/src/.*\.rs$' <<<"$src_changed" || true)"
if [[ -n "$ui_src_changed" ]]; then
  if ! grep -Eq "^crates/meowoo-ui/(tests/|src/.*(_tests?|/tests?)\.rs$)|$ui_suite" <<<"$changed" \
    && ! diff_adds_test crates/meowoo-ui/src/; then
    echo "ratchet FAIL: UI sources changed without a UI regression test:" >&2
    echo "$ui_src_changed" >&2
    echo "Add a test in crates/meowoo-ui/src/page_regression_tests/, crates/meowoo-ui/tests/, or an inline #[test] in crates/meowoo-ui/src/." >&2
    failed=1
  fi
fi

if grep -qx 'crates/meowoo-model/src/core_machine.rs' <<<"$src_changed"; then
  if ! grep -qx 'crates/meowoo-model/tests/formal_core_machine.rs' <<<"$changed" \
    && ! diff_adds_test crates/meowoo-model/src/core_machine.rs; then
    echo "ratchet FAIL: crates/meowoo-model/src/core_machine.rs changed without updating tests:" >&2
    echo "Update crates/meowoo-model/tests/formal_core_machine.rs (see .agents/skills/verify-formal-core-machine/SKILL.md) or add an inline #[test]." >&2
    failed=1
  fi
fi

if grep -qx 'crates/meowoo-model/src/app_update_machine.rs' <<<"$src_changed"; then
  if ! grep -qx 'crates/meowoo-model/tests/formal_app_update_machine.rs' <<<"$changed" \
    && ! diff_adds_test crates/meowoo-model/src/app_update_machine.rs; then
    echo "ratchet FAIL: crates/meowoo-model/src/app_update_machine.rs changed without updating tests:" >&2
    echo "Update crates/meowoo-model/tests/formal_app_update_machine.rs or add an inline #[test]." >&2
    failed=1
  fi
fi

if ! grep -Eq "^crates/[^/]+/tests/|$src_tests" <<<"$changed" \
  && ! diff_adds_test crates/; then
  echo "ratchet FAIL: production sources changed without a permanent regression test:" >&2
  echo "$src_changed" >&2
  echo "Add a test under crates/*/tests/, a *_tests.rs file, or an inline #[test]." >&2
  failed=1
fi

if [[ "$failed" -ne 0 ]]; then
  exit 1
fi

echo "ratchet: permanent regression tests updated."
