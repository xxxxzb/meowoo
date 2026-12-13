#!/usr/bin/env bash
set -euo pipefail

# Local & Self-hosted Runner CI for meowoo.
# Usage:
#   scripts/ci.sh                  # Run all checks (shell syntax, ratchet, fmt, check, clippy, test, resident-audit, Rune 8-page chrome-audit, live-e2e smoke)
#   scripts/ci.sh --base <ref>     # Override base ref for scripts/check-regression-ratchet.sh (defaults to origin/main)
#   scripts/ci.sh --report         # Run checks and report commit status `local-ci` to GitHub (requires clean tree & pushed HEAD)
#   scripts/ci.sh --push --report  # Run checks on clean tree, push current branch if green, and report `local-ci` to GitHub

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

if [[ "$(uname -s)" == "Darwin" && -z "${SDKROOT:-}" ]] && command -v xcrun >/dev/null 2>&1; then
  export SDKROOT="$(xcrun --sdk macosx --show-sdk-path)"
fi

REPORT=false
PUSH=false
CONTEXT="${CI_STATUS_CONTEXT:-local-ci}"
RATCHET_BASE=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --report)
      REPORT=true
      shift
      ;;
    --push)
      PUSH=true
      shift
      ;;
    --context)
      CONTEXT="${2:?--context requires a value}"
      shift 2
      ;;
    --base)
      RATCHET_BASE="${2:?--base requires a value}"
      shift 2
      ;;
    -h|--help)
      sed -n '3,10p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

SHA="$(git rev-parse HEAD)"
SHORT_SHA="$(git rev-parse --short HEAD)"
CI_RUN_ID="ci-${SHORT_SHA}-$$"
VERIFY_SCRIPT="${ROOT_DIR}/.agents/skills/verify-meowoo/scripts/verify-meowoo.sh"
REPO=""
REMOTE_HAS_SHA=false

cleanup_ci_scratch() {
  if [[ -x "$VERIFY_SCRIPT" ]]; then
    "$VERIFY_SCRIPT" cleanup --run-id "$CI_RUN_ID" >/dev/null 2>&1 || true
  fi
}
trap cleanup_ci_scratch EXIT

resolve_repo() {
  if [[ -z "$REPO" ]]; then
    REPO="$(gh repo view --json nameWithOwner -q .nameWithOwner)"
  fi
}

check_remote_sha() {
  resolve_repo
  if gh api "repos/${REPO}/commits/${SHA}" >/dev/null 2>&1; then
    REMOTE_HAS_SHA=true
  else
    REMOTE_HAS_SHA=false
  fi
}

post_status() {
  local state="$1"
  local description="$2"
  resolve_repo
  gh api --method POST "repos/${REPO}/statuses/${SHA}" \
    -f state="$state" \
    -f context="$CONTEXT" \
    -f description="$description" >/dev/null
  echo "[ci] GitHub status updated: ${REPO}@${SHORT_SHA} -> ${CONTEXT}=${state} (${description})"
}

if [[ "$REPORT" == true || "$PUSH" == true ]]; then
  if [[ -n "$(git status --porcelain)" ]]; then
    echo "[ci] Refusing to report/push with a dirty working tree. Commit or stash changes first." >&2
    exit 1
  fi
fi

if [[ "$REPORT" == true ]]; then
  check_remote_sha
  if [[ "$REMOTE_HAS_SHA" == true ]]; then
    post_status "pending" "Running local CI (fmt, check, clippy, test, rune smoke)..."
  elif [[ "$PUSH" == false ]]; then
    echo "[ci] Commit ${SHORT_SHA} is not on GitHub yet. Push first or run with --push --report." >&2
    exit 1
  fi
fi

START_TS="$(date +%s)"
FAILED_STEP=""

run_step() {
  local name="$1"
  shift
  echo "[ci] ==> ${name}"
  if ! "$@"; then
    FAILED_STEP="$name"
    return 1
  fi
}

run_rune_smoke() {
  if [[ ! -x "$VERIFY_SCRIPT" ]]; then
    echo "[ci] verify-meowoo.sh not found at ${VERIFY_SCRIPT}" >&2
    return 1
  fi
  "$VERIFY_SCRIPT" doctor
  "$VERIFY_SCRIPT" resident-audit --run-id "$CI_RUN_ID"
  local window_bin="${CARGO_TARGET_DIR:-${ROOT_DIR}/target}/debug/meowoo-window"
  local page_scenes=()
  while IFS= read -r sc; do
    [[ -n "$sc" ]] && page_scenes+=("$sc")
  done < <("$window_bin" --list-page-scenes)
  if [[ "${#page_scenes[@]}" -eq 0 ]]; then
    echo "[ci] FAIL: meowoo-window --list-page-scenes returned no page scenes" >&2
    return 1
  fi
  for sc in "${page_scenes[@]}"; do
    "$VERIFY_SCRIPT" chrome-audit --run-id "$CI_RUN_ID" --feature ci-chrome --scene "$sc" --size 960x640
  done
  if command -v meow >/dev/null 2>&1; then
    "$VERIFY_SCRIPT" live-e2e --run-id "$CI_RUN_ID"
  else
    echo "[ci] Skipping live-e2e smoke: no meow binary on PATH"
  fi
}

run_regression_ratchet() {
  local base="$RATCHET_BASE"
  if [[ -z "$base" ]]; then
    if git rev-parse --verify origin/main >/dev/null 2>&1; then
      base="origin/main"
    else
      echo "[ci] Skipping regression ratchet: no --base specified and origin/main not found"
      return 0
    fi
  fi
  bash "${ROOT_DIR}/scripts/check-regression-ratchet.sh" "$base"
}

# Note: `cargo fmt --check` (without `--all`) formats only workspace members and avoids external path deps like `rune`.
set +e
run_step "Shell script syntax check" bash "${ROOT_DIR}/scripts/check-shell-syntax.sh" \
  && run_step "Regression ratchet" run_regression_ratchet \
  && run_step "cargo fmt --check" cargo fmt --check \
  && run_step "cargo check --workspace --all-targets" cargo check --workspace --all-targets \
  && run_step "cargo clippy --workspace --all-targets -- -D warnings" cargo clippy --workspace --all-targets -- -D warnings \
  && run_step "cargo test --workspace" cargo test --workspace \
  && run_step "cargo build -p meowoo -p meowoo-window" cargo build -p meowoo -p meowoo-window \
  && run_step "Resident lightweight audit + Rune 8-page chrome-audit (960x640) + live-e2e smoke" run_rune_smoke
CI_EXIT=$?
set -e

ELAPSED="$(( $(date +%s) - START_TS ))"

if [[ "$CI_EXIT" -ne 0 ]]; then
  echo "[ci] FAILED at step: ${FAILED_STEP} (${ELAPSED}s)" >&2
  if [[ "$REPORT" == true && "$REMOTE_HAS_SHA" == true ]]; then
    post_status "failure" "Failed at ${FAILED_STEP} (${ELAPSED}s)"
  fi
  exit "$CI_EXIT"
fi

echo "[ci] All checks passed in ${ELAPSED}s."

# Remove ephemeral CI proof artifacts on pass so the local target cache stays bounded.
rm -rf "${CARGO_TARGET_DIR:-${ROOT_DIR}/target}/verify-proof/${CI_RUN_ID}"

if [[ "$PUSH" == true ]]; then
  echo "[ci] Pushing HEAD (${SHORT_SHA})..."
  git push --no-verify
  REMOTE_HAS_SHA=true
fi

if [[ "$REPORT" == true ]]; then
  post_status "success" "fmt + check + clippy + test + rune smoke passed (${ELAPSED}s)"
fi
