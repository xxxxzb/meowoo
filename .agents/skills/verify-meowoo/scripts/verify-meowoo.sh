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
  verify-meowoo.sh resident-audit --run-id ID [--release] [--max-footprint-mb MB]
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
  local page_scenes=()
  while IFS= read -r sc; do
    [[ -n "$sc" ]] && page_scenes+=("$sc")
  done < <("$WINDOW_BIN" --list-page-scenes)
  if [[ "${#page_scenes[@]}" -eq 0 ]]; then
    echo "[doctor] FAIL: meowoo-window --list-page-scenes returned no page scenes" >&2
    exit 1
  fi
  for required in "${page_scenes[@]}" proxies-empty drawer; do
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
    echo "=== cargo test -p meowoo-core-client --test contract -- --nocapture ==="
    cargo test -p meowoo-core-client --test contract -- --nocapture
    echo ""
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
    echo "=== cargo test -p meowoo --bin meowoo backend::tests::live_backend_ -- --nocapture ==="
    cargo test -p meowoo --bin meowoo backend::tests::live_backend_ -- --nocapture
    echo ""
    echo "=== cargo test -p meowoo --bin meowoo port_strategy/foreign_port_holder -- --nocapture ==="
    cargo test -p meowoo --bin meowoo startup_port_strategy_bakeoff_foreign_vs_own_stale_core -- --nocapture
    cargo test -p meowoo --bin meowoo foreign_port_holder_keeps_saved_port_on_disk_and_follows_sysproxy_to_temp_port -- --nocapture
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

  local skipped
  skipped="$(grep -En 'skipping .*: no meow binary' "$log_out" || true)"
  if [[ -n "$skipped" ]]; then
    local skip_count
    skip_count="$(printf '%s\n' "$skipped" | wc -l | tr -d ' ')"
    echo "[live-backend] WARN: ${skip_count} live test(s) skipped (no meow binary installed); see ${log_out}"
    printf '%s\n' "$skipped"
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
  LIVE_E2E_DAEMON_PID=$!

  cleanup_daemon() {
    local pid="${LIVE_E2E_DAEMON_PID:-}"
    if [[ -n "$pid" ]] && kill -0 "$pid" >/dev/null 2>&1; then
      kill -TERM "$pid" >/dev/null 2>&1 || true
      for _ in $(seq 1 40); do
        if ! kill -0 "$pid" >/dev/null 2>&1; then
          break
        fi
        sleep 0.1
      done
      if kill -0 "$pid" >/dev/null 2>&1; then
        kill -KILL "$pid" >/dev/null 2>&1 || true
      fi
    fi
    if [[ -n "$pid" ]]; then
      wait "$pid" >/dev/null 2>&1 || true
    fi
    LIVE_E2E_DAEMON_PID=""
  }
  trap cleanup_daemon EXIT INT TERM

  local sock_ready=0
  for _ in $(seq 1 50); do
    if [[ -S "$ui_sock" ]]; then
      sock_ready=1
      break
    fi
    if ! kill -0 "$LIVE_E2E_DAEMON_PID" >/dev/null 2>&1; then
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
  trap - EXIT INT TERM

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

cmd_resident_audit() {
  local run_id="" profile="debug" max_footprint_mb="20"
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --run-id) run_id="${2:?}"; shift 2 ;;
      --release) profile="release"; shift ;;
      --max-footprint-mb) max_footprint_mb="${2:?}"; shift 2 ;;
      *) echo "Unknown resident-audit arg: $1" >&2; exit 2 ;;
    esac
  done
  if [[ -z "$run_id" ]]; then
    echo "resident-audit requires --run-id" >&2
    exit 2
  fi

  local daemon_bin="${TARGET_DIR}/${profile}/meowoo"
  local window_bin="${TARGET_DIR}/${profile}/meowoo-window"
  if [[ ! -x "$daemon_bin" || ! -x "$window_bin" ]]; then
    echo "[resident-audit] FAIL: missing ${profile} binaries (${daemon_bin} or ${window_bin}). Run: cargo build $([[ "$profile" == "release" ]] && echo '--release ')-p meowoo -p meowoo-window" >&2
    exit 1
  fi

  local out_dir="${PROOF_ROOT}/${run_id}/resident-audit"
  mkdir -p "$out_dir"
  local audit_log="${out_dir}/resident-audit.log"
  local daemon_log="${out_dir}/daemon.log"
  local window_log="${out_dir}/window.log"
  local tree_out="${out_dir}/window.tree.json"
  local snap_out="${out_dir}/window.png"
  : >"$audit_log"

  echo "=== [1/3] Dynamic linkage check (otool -L ${daemon_bin}) ===" >>"$audit_log"
  local otool_out
  otool_out="$(otool -L "$daemon_bin")"
  printf '%s\n' "$otool_out" >>"$audit_log"
  if printf '%s\n' "$otool_out" | grep -E '(Metal|QuartzCore|AVFoundation|IOSurface)\.framework' >/dev/null 2>&1; then
    echo "[resident-audit] FAIL: resident meowoo binary links forbidden GPU/media framework (see ${audit_log})" >&2
    printf '%s\n' "$otool_out" | grep -E '(Metal|QuartzCore|AVFoundation|IOSurface)\.framework' >&2 || true
    exit 1
  fi
  echo "[resident-audit] linkage check OK (zero Metal/QuartzCore/AVFoundation/IOSurface)" | tee -a "$audit_log"

  local scratch="/tmp/meowoo-verify-${run_id}"
  local data_dir="${scratch}/resident-data"
  rm -rf "$data_dir"
  mkdir -p "$data_dir"
  local ui_sock="${data_dir}/ui.sock"
  local script_file="${scratch}/resident-window-close.json"
  cat > "$script_file" <<'JSON'
[
  {"t": 0.4, "type": "tap", "key": "nav-Settings"},
  {"t": 0.8, "type": "mark", "name": "end"}
]
JSON

  local port
  port="$(uv run python -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"

  MEOWOO_DATA_DIR="$data_dir" MEOWOO_MIXED_PORT="$port" MEOWOO_NO_SYSPROXY=1 MEOWOO_NO_TRAY=1 \
    "$daemon_bin" --background >"$daemon_log" 2>&1 &
  RESIDENT_AUDIT_DAEMON_PID=$!

  cleanup_resident_daemon() {
    local pid="${RESIDENT_AUDIT_DAEMON_PID:-}"
    if [[ -n "$pid" ]] && kill -0 "$pid" >/dev/null 2>&1; then
      kill -TERM "$pid" >/dev/null 2>&1 || true
      for _ in $(seq 1 40); do
        if ! kill -0 "$pid" >/dev/null 2>&1; then
          break
        fi
        sleep 0.1
      done
      if kill -0 "$pid" >/dev/null 2>&1; then
        kill -KILL "$pid" >/dev/null 2>&1 || true
      fi
    fi
    if [[ -n "$pid" ]]; then
      wait "$pid" >/dev/null 2>&1 || true
    fi
    RESIDENT_AUDIT_DAEMON_PID=""
  }
  trap cleanup_resident_daemon EXIT INT TERM

  local sock_ready=0
  for _ in $(seq 1 50); do
    if [[ -S "$ui_sock" ]]; then
      sock_ready=1
      break
    fi
    if ! kill -0 "$RESIDENT_AUDIT_DAEMON_PID" >/dev/null 2>&1; then
      echo "[resident-audit] FAIL: resident meowoo exited prematurely (see ${daemon_log})" >&2
      cat "$daemon_log" >&2 || true
      exit 1
    fi
    sleep 0.1
  done
  if [[ "$sock_ready" -ne 1 ]]; then
    echo "[resident-audit] FAIL: ui.sock did not appear at ${ui_sock}" >&2
    exit 1
  fi

  local sock_mode
  sock_mode="$(stat -f '%Lp' "$ui_sock")"
  echo "ui.sock mode=${sock_mode}" >>"$audit_log"
  if [[ "$sock_mode" != "600" ]]; then
    echo "[resident-audit] FAIL: expected ui.sock mode 600, got ${sock_mode}" >&2
    exit 1
  fi

  echo "=== [2/3] Isolated meowoo-window attach, close, and zero-residual check ===" >>"$audit_log"
  "$window_bin" --socket "$ui_sock" --realtime --script "$script_file" --at mark:end \
    --tree "$tree_out" --snap "$snap_out" >"$window_log" 2>&1

  # Give the daemon a brief settle window to observe disconnect, downgrade to Hibernate, and reclaim buffers.
  sleep 2

  if ! kill -0 "$RESIDENT_AUDIT_DAEMON_PID" >/dev/null 2>&1; then
    echo "[resident-audit] FAIL: resident meowoo died after meowoo-window closed (see ${daemon_log})" >&2
    exit 1
  fi

  local residual_windows
  residual_windows="$(uv run python - "$ui_sock" <<'PY'
import subprocess, sys

sock = sys.argv[1]
out = subprocess.check_output(["ps", "-eo", "pid=,args="], text=True)
matches = []
for line in out.splitlines():
    line = line.strip()
    if not line:
        continue
    parts = line.split(None, 1)
    if len(parts) != 2:
        continue
    pid, args = parts
    if "meowoo-window" in args and sock in args:
        matches.append(pid)
if matches:
    print(" ".join(matches))
PY
)"
  if [[ -n "$residual_windows" ]]; then
    echo "[resident-audit] FAIL: residual meowoo-window process(es) left for ${ui_sock}: ${residual_windows}" >&2
    exit 1
  fi
  echo "[resident-audit] window close & zero-residual check OK (daemon pid=${RESIDENT_AUDIT_DAEMON_PID} alive, 0 lingering meowoo-window)" | tee -a "$audit_log"

  echo "=== [3/3] Resident daemon phys_footprint check (<= ${max_footprint_mb} MB) ===" >>"$audit_log"
  if command -v footprint >/dev/null 2>&1; then
    footprint -p "$RESIDENT_AUDIT_DAEMON_PID" >>"$audit_log" 2>&1 || true
  fi
  if ! uv run python - "$RESIDENT_AUDIT_DAEMON_PID" "$max_footprint_mb" >>"$audit_log" <<'PY'
import ctypes, sys

pid = int(sys.argv[1])
limit_mb = float(sys.argv[2])

class RUsageInfoV4(ctypes.Structure):
    _fields_ = [
        ("ri_uuid", ctypes.c_uint8 * 16),
        ("ri_user_time", ctypes.c_uint64),
        ("ri_system_time", ctypes.c_uint64),
        ("ri_pkg_idle_wkups", ctypes.c_uint64),
        ("ri_interrupt_wkups", ctypes.c_uint64),
        ("ri_pageins", ctypes.c_uint64),
        ("ri_wired_size", ctypes.c_uint64),
        ("ri_resident_size", ctypes.c_uint64),
        ("ri_phys_footprint", ctypes.c_uint64),
        ("ri_proc_start_abstime", ctypes.c_uint64),
        ("ri_proc_exit_abstime", ctypes.c_uint64),
        ("ri_child_user_time", ctypes.c_uint64),
        ("ri_child_system_time", ctypes.c_uint64),
        ("ri_child_pkg_idle_wkups", ctypes.c_uint64),
        ("ri_child_interrupt_wkups", ctypes.c_uint64),
        ("ri_child_pageins", ctypes.c_uint64),
        ("ri_child_elapsed_abstime", ctypes.c_uint64),
        ("ri_diskio_bytesread", ctypes.c_uint64),
        ("ri_diskio_byteswritten", ctypes.c_uint64),
        ("ri_cpu_time_qos_default", ctypes.c_uint64),
        ("ri_cpu_time_qos_maintenance", ctypes.c_uint64),
        ("ri_cpu_time_qos_background", ctypes.c_uint64),
        ("ri_cpu_time_qos_utility", ctypes.c_uint64),
        ("ri_cpu_time_qos_legacy", ctypes.c_uint64),
        ("ri_cpu_time_qos_user_initiated", ctypes.c_uint64),
        ("ri_cpu_time_qos_user_interactive", ctypes.c_uint64),
        ("ri_billed_system_time", ctypes.c_uint64),
        ("ri_serviced_system_time", ctypes.c_uint64),
        ("ri_logical_writes", ctypes.c_uint64),
        ("ri_lifetime_max_phys_footprint", ctypes.c_uint64),
        ("ri_instructions", ctypes.c_uint64),
        ("ri_cycles", ctypes.c_uint64),
        ("ri_billed_energy", ctypes.c_uint64),
        ("ri_serviced_energy", ctypes.c_uint64),
        ("ri_interval_max_phys_footprint", ctypes.c_uint64),
        ("ri_runnable_time", ctypes.c_uint64),
    ]

lib = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
info = RUsageInfoV4()
rc = lib.proc_pid_rusage(pid, 4, ctypes.byref(info))
if rc != 0:
    print(f"[resident-audit] FAIL: proc_pid_rusage({pid}) returned {rc}", file=sys.stderr)
    sys.exit(1)

fp_bytes = info.ri_phys_footprint
fp_mib = fp_bytes / (1024 * 1024)
fp_mb = fp_bytes / 1_000_000
limit_bytes = int(limit_mb * 1_000_000)
print(f"resident_phys_footprint_bytes={fp_bytes} ({fp_mb:.2f} MB / {fp_mib:.2f} MiB), limit={limit_mb:.1f} MB ({limit_bytes} B)")
if fp_bytes > limit_bytes:
    print(
        f"[resident-audit] FAIL: resident meowoo phys_footprint {fp_mb:.2f} MB ({fp_mib:.2f} MiB) exceeds limit {limit_mb:.1f} MB",
        file=sys.stderr,
    )
    sys.exit(1)
PY
  then
    echo "[resident-audit] FAIL: footprint check failed (see ${audit_log})" >&2
    exit 1
  fi
  local fp_summary
  fp_summary="$(grep '^resident_phys_footprint_bytes=' "$audit_log" | tail -n 1)"

  cleanup_resident_daemon
  trap - EXIT INT TERM

  if [[ -e "${data_dir}/meow.pid" || -e "${data_dir}/controller.sock" || -e "${ui_sock}" ]]; then
    echo "[resident-audit] FAIL: stale meow.pid, controller.sock, or ui.sock left in ${data_dir}" >&2
    ls -la "$data_dir" >&2
    exit 1
  fi

  echo "[resident-audit] OK (${profile}, ${fp_summary}) -> ${audit_log}"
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
  resident-audit) cmd_resident_audit "$@" ;;
  cleanup) cmd_cleanup "$@" ;;
  *) usage; exit 2 ;;
esac
