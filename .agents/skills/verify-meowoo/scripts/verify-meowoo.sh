#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT_DIR}/target}"
DAEMON_BIN="${TARGET_DIR}/debug/meowoo"
WINDOW_BIN="${TARGET_DIR}/debug/meowoo-window"
PROOF_ROOT="${TARGET_DIR}/verify-proof"
RUNE_MOTION_ANALYZE="${RUNE_MOTION_ANALYZE:-}"

usage() {
  cat <<'EOF'
Usage:
  verify-meowoo.sh doctor
  verify-meowoo.sh drive --run-id ID --feature NAME --scene SCENE [options]
    Options:
      --label LABEL          Output filename stem (default: SCENE)
      --script FILE.json     Rune headless input script (key-based taps, keys, paste, file-dialog, marks)
      --at TIME              Virtual time or mark:NAME for --snap / --tree
      --size WxH             Viewport size in points (e.g. 1280x820 or min-size 960x640)
      --theme dark|light     Override system appearance
      --crop KEY             Crop --snap to the element with this Rune key
      --chrome               Draw macOS traffic lights and check for element overlap
      --first-pixels         Measure first GPU-complete offscreen pixel time
      --trace                Record motion-lint JSONL (<label>.trace.jsonl)
      --video                Render MP4 proof (<label>.mp4) with --keys and --pointer (requires ffmpeg)
      --strip RECT           Tile filmstrip PNG (<label>.strip.png), RECT is x,y,w,h
      --frames N             Frame count for --strip / --video (default: 36)
      --every K              Tile every K-th frame for --strip (default: 6)
  verify-meowoo.sh assert-key TREE.json [--present KEY]... [--absent KEY]...
  verify-meowoo.sh chrome-audit --run-id ID --feature NAME --scene SCENE [--size WxH]
  verify-meowoo.sh motion-audit --run-id ID --feature NAME --scene SCENE --script FILE.json [--frames N]
  verify-meowoo.sh live-backend --run-id ID
  verify-meowoo.sh live-e2e --run-id ID [--script FILE.json] [--at TIME] [--label LABEL]
  verify-meowoo.sh cleanup --run-id ID
EOF
}

cmd_doctor() {
  echo "[doctor] repo: ${ROOT_DIR}"
  if [[ ! -x "$DAEMON_BIN" ]]; then
    echo "[doctor] FAIL: resident daemon binary missing at ${DAEMON_BIN}. Run: cargo build -p meowoo -p meowoo-window" >&2
    exit 1
  fi
  if [[ ! -x "$WINDOW_BIN" ]]; then
    echo "[doctor] FAIL: window binary missing at ${WINDOW_BIN}. Run: cargo build -p meowoo -p meowoo-window" >&2
    exit 1
  fi
  local scenes
  scenes="$("$WINDOW_BIN" --list-scenes)"
  local count
  count="$(printf '%s\n' "$scenes" | wc -l | tr -d ' ')"
  echo "[doctor] daemon binary: OK (${DAEMON_BIN})"
  echo "[doctor] window binary: OK (${WINDOW_BIN}, ${count} scenes)"
  for required in overview proxies proxies-empty connections stats drawer settings; do
    if ! printf '%s\n' "$scenes" | grep -qx "$required"; then
      echo "[doctor] FAIL: expected scene '${required}' missing" >&2
      exit 1
    fi
  done
  echo "[doctor] required scenes: OK"
  if command -v cargo >/dev/null 2>&1; then
    echo "[doctor] cargo: $(cargo --version)"
  else
    echo "[doctor] FAIL: cargo not on PATH" >&2
    exit 1
  fi
  if command -v ffmpeg >/dev/null 2>&1; then
    echo "[doctor] ffmpeg: OK ($(command -v ffmpeg)) — --video enabled"
  else
    echo "[doctor] ffmpeg: not found — --video unavailable (use --snap / --strip)"
  fi
  if [[ -f "$RUNE_MOTION_ANALYZE" ]]; then
    echo "[doctor] rune motion-audit analyzer: OK"
  else
    echo "[doctor] rune motion-audit analyzer: not found (raw --trace JSONL still works)"
  fi
  if command -v meow >/dev/null 2>&1; then
    echo "[doctor] meow core on PATH: $(command -v meow)"
  else
    echo "[doctor] meow core on PATH: not found (live tests may rely on app-managed binary or skip)"
  fi
  echo "[doctor] proof root: ${PROOF_ROOT}"
  echo "[doctor] READY"
}

cmd_drive() {
  local run_id="" feature="" scene="" label="" script_file="" at_time=""
  local size="" theme="" crop_key="" strip_rect=""
  local chrome=false first_pixels=false trace=false video=false
  local frames="36" every="6"

  while [[ $# -gt 0 ]]; do
    case "$1" in
      --run-id) run_id="${2:?}"; shift 2 ;;
      --feature) feature="${2:?}"; shift 2 ;;
      --scene) scene="${2:?}"; shift 2 ;;
      --label) label="${2:?}"; shift 2 ;;
      --script) script_file="${2:?}"; shift 2 ;;
      --at) at_time="${2:?}"; shift 2 ;;
      --size) size="${2:?}"; shift 2 ;;
      --theme) theme="${2:?}"; shift 2 ;;
      --crop) crop_key="${2:?}"; shift 2 ;;
      --chrome) chrome=true; shift ;;
      --first-pixels) first_pixels=true; shift ;;
      --trace) trace=true; shift ;;
      --video) video=true; shift ;;
      --strip) strip_rect="${2:?}"; shift 2 ;;
      --frames) frames="${2:?}"; shift 2 ;;
      --every) every="${2:?}"; shift 2 ;;
      *) echo "Unknown drive arg: $1" >&2; exit 2 ;;
    esac
  done
  if [[ -z "$run_id" || -z "$feature" || -z "$scene" ]]; then
    echo "drive requires --run-id, --feature, and --scene" >&2
    exit 2
  fi
  if [[ ! -x "$WINDOW_BIN" ]]; then
    echo "Missing binary ${WINDOW_BIN}. Run: cargo build -p meowoo -p meowoo-window" >&2
    exit 1
  fi

  local base_name="${label:-$scene}"
  local out_dir="${PROOF_ROOT}/${run_id}/${feature}"
  mkdir -p "$out_dir"
  local tree_out="${out_dir}/${base_name}.tree.json"
  local snap_out="${out_dir}/${base_name}.png"
  local log_out="${out_dir}/${base_name}.log"

  local args=(--scene "$scene" --tree "$tree_out" --snap "$snap_out")
  [[ -n "$script_file" ]] && args+=(--script "$script_file")
  [[ -n "$at_time" ]] && args+=(--at "$at_time")
  [[ -n "$size" ]] && args+=(--size "$size")
  [[ -n "$theme" ]] && args+=(--theme "$theme")
  [[ -n "$crop_key" ]] && args+=(--crop "$crop_key")
  [[ "$chrome" == true ]] && args+=(--chrome)
  [[ "$first_pixels" == true ]] && args+=(--first-pixels)
  if [[ "$trace" == true ]]; then
    args+=(--trace-all --trace "${out_dir}/${base_name}.trace.jsonl")
  fi

  "$WINDOW_BIN" "${args[@]}" >"$log_out" 2>&1

  if [[ -n "$strip_rect" ]]; then
    local strip_args=(--scene "$scene" --frames "$frames" --fps 60 --strip "${out_dir}/${base_name}.strip.png" --crop "$strip_rect" --every "$every")
    [[ -n "$script_file" ]] && strip_args+=(--script "$script_file")
    [[ -n "$size" ]] && strip_args+=(--size "$size")
    [[ -n "$theme" ]] && strip_args+=(--theme "$theme")
    "$WINDOW_BIN" "${strip_args[@]}" >>"$log_out" 2>&1
  fi

  if [[ "$video" == true ]]; then
    local vid_args=(--scene "$scene" --video "${out_dir}/${base_name}.mp4" --keys --pointer)
    [[ -n "$script_file" ]] && vid_args+=(--script "$script_file")
    [[ -n "$size" ]] && vid_args+=(--size "$size")
    [[ -n "$theme" ]] && vid_args+=(--theme "$theme")
    "$WINDOW_BIN" "${vid_args[@]}" >>"$log_out" 2>&1
  fi

  echo "[drive] OK -> ${snap_out} | ${tree_out} | ${log_out}"
}

cmd_chrome_audit() {
  local run_id="" feature="" scene="" size=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --run-id) run_id="${2:?}"; shift 2 ;;
      --feature) feature="${2:?}"; shift 2 ;;
      --scene) scene="${2:?}"; shift 2 ;;
      --size) size="${2:?}"; shift 2 ;;
      *) echo "Unknown chrome-audit arg: $1" >&2; exit 2 ;;
    esac
  done
  local label="${scene}-chrome${size:+-$size}"
  local extra=()
  [[ -n "$size" ]] && extra+=(--size "$size")
  cmd_drive --run-id "$run_id" --feature "$feature" --scene "$scene" --label "$label" --chrome --first-pixels "${extra[@]}"
  local log_out="${PROOF_ROOT}/${run_id}/${feature}/${label}.log"
  if ! grep -q "0 overlapping elements" "$log_out"; then
    echo "[chrome-audit] FAIL: traffic-light overlap check did not report '0 overlapping elements' in ${log_out}" >&2
    cat "$log_out" >&2
    exit 1
  fi
  echo "[chrome-audit] OK: 0 overlapping elements (${log_out})"
}

cmd_motion_audit() {
  local run_id="" feature="" scene="" script_file="" frames="45"
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --run-id) run_id="${2:?}"; shift 2 ;;
      --feature) feature="${2:?}"; shift 2 ;;
      --scene) scene="${2:?}"; shift 2 ;;
      --script) script_file="${2:?}"; shift 2 ;;
      --frames) frames="${2:?}"; shift 2 ;;
      *) echo "Unknown motion-audit arg: $1" >&2; exit 2 ;;
    esac
  done
  if [[ -z "$run_id" || -z "$feature" || -z "$scene" || -z "$script_file" ]]; then
    echo "motion-audit requires --run-id, --feature, --scene, and --script" >&2
    exit 2
  fi
  local out_dir="${PROOF_ROOT}/${run_id}/${feature}"
  mkdir -p "$out_dir"
  local trace_out="${out_dir}/${scene}.trace.jsonl"
  local log_out="${out_dir}/${scene}.motion.log"

  "$WINDOW_BIN" --scene "$scene" --script "$script_file" --frames "$frames" --fps 60 --trace-all --trace "$trace_out" >"$log_out" 2>&1
  echo "[motion-audit] Trace recorded -> ${trace_out}"
  if [[ -f "$RUNE_MOTION_ANALYZE" ]]; then
    uv run python "$RUNE_MOTION_ANALYZE" "$trace_out" >>"$log_out" 2>&1 || {
      echo "[motion-audit] Findings reported by Rune analyze.py — inspect ${log_out}" >&2
      tail -n 40 "$log_out" >&2
      exit 1
    }
    echo "[motion-audit] Rune analyze.py OK -> ${log_out}"
  else
    echo "[motion-audit] analyze.py not found; inspect raw ${trace_out} and ${log_out}"
  fi
}

cmd_assert_key() {
  local tree_file="${1:?tree file required}"
  shift
  local present=() absent=()
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --present) present+=("${2:?}"); shift 2 ;;
      --absent) absent+=("${2:?}"); shift 2 ;;
      *) echo "Unknown assert-key arg: $1" >&2; exit 2 ;;
    esac
  done

  uv run python - "$tree_file" "${present[*]:-}" "${absent[*]:-}" <<'PY'
import json, sys

tree_path, present_raw, absent_raw = sys.argv[1], sys.argv[2], sys.argv[3]
present = [k for k in present_raw.split() if k]
absent = [k for k in absent_raw.split() if k]

with open(tree_path, "r", encoding="utf-8") as f:
    data = json.load(f)

found = {}
def walk(node):
    if isinstance(node, dict):
        if "key" in node:
            found[node["key"]] = (node.get("role", ""), node.get("name", ""))
        for child in node.get("children", []):
            walk(child)

walk(data.get("accessibility", {}))

errors = []
for k in present:
    if k not in found:
        errors.append(f"expected key '{k}' to be present, but it was missing")
for k in absent:
    if k in found:
        errors.append(f"expected key '{k}' to be absent, but found {found[k]}")

if errors:
    for e in errors:
        print(f"[assert-key] FAIL: {e}", file=sys.stderr)
    sys.exit(1)

print(f"[assert-key] OK ({tree_path}): present={present} absent={absent}")
PY
}

cmd_live_backend() {
  local run_id=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --run-id) run_id="${2:?}"; shift 2 ;;
      *) echo "Unknown live-backend arg: $1" >&2; exit 2 ;;
    esac
  done
  if [[ -z "$run_id" ]]; then
    echo "live-backend requires --run-id" >&2
    exit 2
  fi
  local out_dir="${PROOF_ROOT}/${run_id}/live-backend"
  mkdir -p "$out_dir"
  local log_out="${out_dir}/transcript.log"

  cd "$ROOT_DIR"
  {
    echo "=== cargo test -p meowoo-core-manager --test lifecycle -- --nocapture ==="
    cargo test -p meowoo-core-manager --test lifecycle -- --nocapture
    echo ""
    echo "=== cargo test -p meowoo-platform helper:: -- --nocapture ==="
    cargo test -p meowoo-platform helper:: -- --nocapture
    echo ""
    echo "=== cargo test -p meowoo-platform sysproxy:: -- --nocapture ==="
    cargo test -p meowoo-platform sysproxy:: -- --nocapture
    echo ""
    echo "=== cargo test -p meowoo-helper -- --nocapture ==="
    cargo test -p meowoo-helper -- --nocapture
    echo ""
    echo "=== cargo test -p meowoo backend::tests::live_backend_ -- --nocapture ==="
    cargo test -p meowoo backend::tests::live_backend_ -- --nocapture
    echo ""
    echo "=== cargo test -p meowoo --test ipc_runtime -- --nocapture ==="
    cargo test -p meowoo --test ipc_runtime -- --nocapture
    echo ""
    echo "=== cargo test -p meowoo-window -- --nocapture ==="
    cargo test -p meowoo-window -- --nocapture
    echo ""
    echo "=== cargo test -p meowoo-ui -- --nocapture ==="
    cargo test -p meowoo-ui -- --nocapture
  } >"$log_out" 2>&1

  if grep -q "skipping lifecycle test" "$log_out"; then
    echo "[live-backend] WARN: lifecycle test skipped (no meow binary installed); see ${log_out}"
  else
    echo "[live-backend] OK -> ${log_out}"
  fi
}

cmd_live_e2e() {
  local run_id="" script_file="" at_time="mark:end" label="live-settings"
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --run-id) run_id="${2:?}"; shift 2 ;;
      --script) script_file="${2:?}"; shift 2 ;;
      --at) at_time="${2:?}"; shift 2 ;;
      --label) label="${2:?}"; shift 2 ;;
      *) echo "Unknown live-e2e arg: $1" >&2; exit 2 ;;
    esac
  done
  if [[ -z "$run_id" ]]; then
    echo "live-e2e requires --run-id" >&2
    exit 2
  fi
  if [[ ! -x "$DAEMON_BIN" || ! -x "$WINDOW_BIN" ]]; then
    echo "Missing binaries (${DAEMON_BIN} or ${WINDOW_BIN}). Run: cargo build -p meowoo -p meowoo-window" >&2
    exit 1
  fi

  local scratch="/tmp/meowoo-verify-${run_id}"
  local data_dir="${scratch}/live-data"
  mkdir -p "$data_dir"

  if [[ -z "$script_file" ]]; then
    script_file="${scratch}/live-e2e-default.json"
    cat > "$script_file" <<'JSON'
[
  {"t": 1.8, "type": "tap", "key": "nav-Settings"},
  {"t": 2.2, "type": "mark", "name": "end"}
]
JSON
  fi

  local port
  port="$(uv run python -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"

  local out_dir="${PROOF_ROOT}/${run_id}/live-e2e"
  mkdir -p "$out_dir"
  local tree_out="${out_dir}/${label}.tree.json"
  local snap_out="${out_dir}/${label}.png"
  local log_out="${out_dir}/${label}.log"
  local daemon_log="${out_dir}/${label}.daemon.log"
  local ui_sock="${data_dir}/ui.sock"

  MEOWOO_DATA_DIR="$data_dir" MEOWOO_MIXED_PORT="$port" MEOWOO_NO_SYSPROXY=1 MEOWOO_NO_TRAY=1 \
    "$DAEMON_BIN" --background >"$daemon_log" 2>&1 &
  local daemon_pid=$!

  cleanup_daemon() {
    if kill -0 "$daemon_pid" >/dev/null 2>&1; then
      kill -TERM "$daemon_pid" >/dev/null 2>&1 || true
      for _ in $(seq 1 40); do
        if ! kill -0 "$daemon_pid" >/dev/null 2>&1; then
          break
        fi
        sleep 0.1
      done
      if kill -0 "$daemon_pid" >/dev/null 2>&1; then
        kill -KILL "$daemon_pid" >/dev/null 2>&1 || true
      fi
    fi
    wait "$daemon_pid" >/dev/null 2>&1 || true
  }
  trap cleanup_daemon RETURN

  local sock_ready=0
  for _ in $(seq 1 50); do
    if [[ -S "$ui_sock" ]]; then
      sock_ready=1
      break
    fi
    if ! kill -0 "$daemon_pid" >/dev/null 2>&1; then
      echo "[live-e2e] FAIL: resident meowoo exited prematurely (check ${daemon_log})" >&2
      cat "$daemon_log" >&2 || true
      exit 1
    fi
    sleep 0.1
  done
  if [[ "$sock_ready" -ne 1 ]]; then
    echo "[live-e2e] FAIL: ui.sock did not appear at ${ui_sock} (check ${daemon_log})" >&2
    exit 1
  fi

  "$WINDOW_BIN" --socket "$ui_sock" --realtime --script "$script_file" --at "$at_time" \
    --tree "$tree_out" --snap "$snap_out" --chrome >"$log_out" 2>&1

  # Stop resident daemon gracefully and verify complete cleanup of core + IPC artifacts.
  cleanup_daemon
  trap - RETURN

  if [[ -e "${data_dir}/meow.pid" || -e "${data_dir}/controller.sock" || -e "${ui_sock}" ]]; then
    echo "[live-e2e] FAIL: stale meow.pid, controller.sock, or ui.sock left in ${data_dir}" >&2
    ls -la "$data_dir" >&2
    exit 1
  fi

  if ! grep -q '"内核运行中"' "$tree_out"; then
    echo "[live-e2e] FAIL: UI did not show '内核运行中' in ${tree_out} (check ${log_out} and ${daemon_log})" >&2
    exit 1
  fi

  echo "[live-e2e] OK (dual-binary ui.sock + port=${port}, clean teardown) -> ${snap_out} | ${tree_out} | ${log_out}"
}

cmd_cleanup() {
  local run_id=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --run-id) run_id="${2:?}"; shift 2 ;;
      *) echo "Unknown cleanup arg: $1" >&2; exit 2 ;;
    esac
  done
  if [[ -z "$run_id" ]]; then
    echo "cleanup requires --run-id" >&2
    exit 2
  fi
  local scratch="/tmp/meowoo-verify-${run_id}"
  if [[ -d "$scratch" ]]; then
    rm -rf "$scratch"
    echo "[cleanup] Removed scratch dir ${scratch}"
  else
    echo "[cleanup] No scratch dir at ${scratch}"
  fi
  echo "[cleanup] Preserved proof dir: ${PROOF_ROOT}/${run_id}"
}

sub="${1:-}"
shift || true
case "$sub" in
  doctor) cmd_doctor "$@" ;;
  drive) cmd_drive "$@" ;;
  assert-key) cmd_assert_key "$@" ;;
  chrome-audit) cmd_chrome_audit "$@" ;;
  motion-audit) cmd_motion_audit "$@" ;;
  live-backend) cmd_live_backend "$@" ;;
  live-e2e) cmd_live_e2e "$@" ;;
  cleanup) cmd_cleanup "$@" ;;
  *) usage; exit 2 ;;
esac
