#!/usr/bin/env bash
set -euo pipefail

# Local Apple Silicon CI for meowoo.
# Usage:
#   scripts/ci.sh                  # Run all checks (shell syntax, ratchet, fmt, check, clippy, test, resident-audit, Rune 8-page chrome-audit, live-e2e smoke)
#   scripts/ci.sh --base <ref>     # Override base ref for scripts/check-regression-ratchet.sh (defaults to origin/main)
#   scripts/ci.sh --report         # Run checks and report commit status `local-ci` to GitHub (requires clean tree & pushed HEAD)
#   scripts/ci.sh --push --report  # Run checks on clean tree, push current branch if green, and report `local-ci` to GitHub

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
# shellcheck source=scripts/cargo-worktree.sh
source "$ROOT_DIR/scripts/cargo-worktree.sh"
cd "$ROOT_DIR"

if [[ "$(uname -s)" == "Darwin" && -z "${SDKROOT:-}" ]] && command -v xcrun >/dev/null 2>&1; then
  SDKROOT="$(xcrun --sdk macosx --show-sdk-path)"
  export SDKROOT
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
TREE="$(git rev-parse 'HEAD^{tree}')"
BRANCH="$(git branch --show-current)"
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
    if [[ "$CONTEXT" == local-ci && "$(gh api user --jq .login)" != "${REPO%%/*}" ]]; then
      echo "[ci] Only the repository owner can report local-ci." >&2
      exit 1
    fi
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

require_clean_head() {
  local changes
  changes=$(git status --porcelain)
  if [[ -n "$changes" || "$(git rev-parse HEAD)" != "$SHA" || "$(git branch --show-current)" != "$BRANCH" ]]; then
    echo "[ci] Refusing to report/push with a dirty working tree or changed HEAD." >&2
    exit 1
  fi
}

post_status() {
  require_clean_head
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
  require_clean_head
fi
if [[ "$PUSH" == true && ( -z "$BRANCH" || "$BRANCH" == main ) ]]; then
  echo "[ci] Push a named PR branch, not main or detached HEAD." >&2
  exit 1
fi
if [[ "$(uname -s)" != Darwin || "$(uname -m)" != arm64 ]]; then
  echo "[ci] Full local CI requires an Apple Silicon Mac." >&2
  exit 1
fi

unset MEOWOO_APP_UPDATE_PRIVATE_KEY MEOW_APP_UPDATE_PRIVATE_KEY
core=$(./scripts/verified-core.sh)
unset MEOWOO_CORE_BINARY MEOW_CORE_BINARY
export PATH="${core%/*}:$PATH"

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
  "$VERIFY_SCRIPT" doctor || return 1
  "$VERIFY_SCRIPT" resident-audit --run-id "$CI_RUN_ID" || return 1
  local window_bin="${CARGO_TARGET_DIR:-${ROOT_DIR}/target}/debug/meowoo-window"
  local page_scenes=() scenes
  scenes=$("$window_bin" --list-page-scenes) || return 1
  while IFS= read -r sc; do
    [[ -n "$sc" ]] && page_scenes+=("$sc")
  done <<<"$scenes"
  if [[ "${#page_scenes[@]}" -eq 0 ]]; then
    echo "[ci] FAIL: meowoo-window --list-page-scenes returned no page scenes" >&2
    return 1
  fi
  for sc in "${page_scenes[@]}"; do
    "$VERIFY_SCRIPT" chrome-audit --run-id "$CI_RUN_ID" --feature ci-chrome --scene "$sc" --size 960x640 || return 1
  done
  "$VERIFY_SCRIPT" live-e2e --run-id "$CI_RUN_ID"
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
  && run_step "Login agent plist" plutil -lint crates/meowoo-platform/macos/app.meowoo.login.plist \
  && run_step "Login agent Swift" xcrun swiftc -target arm64-apple-macos13.0 -parse-as-library -typecheck crates/meowoo-platform/macos/MeowooLogin.swift \
  && run_step "Login launcher Swift" xcrun swiftc -target arm64-apple-macos13.0 -parse-as-library -typecheck crates/meowoo-platform/macos/MeowooLauncher.swift \
  && run_step "CI and release safeguards" ./scripts/test-pipeline.sh \
  && run_step "Regression ratchet" run_regression_ratchet \
  && run_step "cargo fmt --check" cargo fmt --check \
  && run_step "cargo check --workspace --all-targets" cargo check --locked --workspace --all-targets \
  && run_step "cargo clippy --workspace --all-targets -- -D warnings" cargo clippy --locked --workspace --all-targets -- -D warnings \
  && run_step "cargo test --workspace" cargo test --locked --workspace \
  && run_step "cargo build -p meowoo -p meowoo-window" cargo build --locked -p meowoo -p meowoo-window \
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

echo "[ci] Proof: ${CARGO_TARGET_DIR:-$ROOT_DIR/target}/verify-proof/$CI_RUN_ID"

if [[ "$PUSH" == true ]]; then
  require_clean_head
  echo "[ci] Pushing $BRANCH ($SHORT_SHA)..."
  git push origin "$SHA:refs/heads/$BRANCH"
fi

if [[ "$REPORT" == true ]]; then
  post_status "success" "macOS arm64 tree $TREE"
fi
