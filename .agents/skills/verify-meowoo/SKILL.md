---
name: verify-meowoo
description: "Drive and prove user-facing behavior of the Meowoo macOS Rune GUI app and its supervised meow proxy core using Rune's AI-first headless tooling (--scene, --script, --tree, --snap, --crop, --chrome, --trace motion-lint, --strip, --video, --first-pixels) plus isolated live-backend tests. Use whenever verifying UI changes, user flows, motion/layout quality, or backend/core lifecycle changes in meowoo."
---

# Verify Meowoo

`meowoo` is a dual-binary native macOS desktop app inside `Meowoo.app/Contents/MacOS/`:
- `meowoo` (`crates/meowoo`): lightweight resident `Accessory` daemon supervising the local `meow` proxy core (`crates/meowoo-core-manager`, `crates/meowoo-core-client`, `crates/meowoo-helper`), hosting the pure native macOS `NSMenu` status item (`crates/meowoo-tray`), and serving `0600` + same-UID `getpeereid` authenticated `ui.sock` IPC (`crates/meowoo-ipc`) with zero `rune` / `meowoo-ui` / `Metal` / `QuartzCore` linkage.
- `meowoo-window` (`crates/meowoo-window` + `crates/meowoo-ui`): on-demand GPU-rendered Rune UI binary connecting over `ui.sock`, exiting cleanly (`0`) as soon as the window closes so 100% of GPU/Rune memory is reclaimed, and carrying zero `meowoo-tray` linkage.

This skill leverages **Rune's built-in AI verification tooling** so agents can drive the real GPU-rendered UI headlessly, inspect structured accessibility trees, verify macOS chrome clearance, audit motion/idle-draw quality, crop specific components, and capture filmstrip or video proofs without touching the user's live desktop session.

Read [`features/README.md`](features/README.md) first, then follow the matching feature file for the behavior you are proving.

## Launch

Build both desktop binaries once before driving:

```bash
cargo build -p meowoo -p meowoo-window
```

`meowoo` has three fully isolated verification surfaces (safe to run concurrently across worktrees and never touch your real OS system proxy or real app data):

1. **Headless Rune UI surface (primary AI-first UI harness)**: invoking `target/debug/meowoo-window` with Rune tooling flags (`--scene`, `--script`, `--tree`, `--snap`, `--crop`, `--chrome`, `--trace`, `--strip`, `--video`, `--first-pixels`) renders GPU-complete frames offscreen in ~150 ms without contacting any live daemon and exits cleanly when finished.
2. **Full-stack dual-binary GUI + live `meow` core (`live-e2e`)**: `verify-meowoo.sh live-e2e` starts the real resident `target/debug/meowoo` (`--background`, `MEOWOO_NO_TRAY=1`, `MEOWOO_NO_SYSPROXY=1`, isolated `MEOWOO_DATA_DIR`, ephemeral `MEOWOO_MIXED_PORT`), waits for `ui.sock`, drives `target/debug/meowoo-window --socket <ui.sock> --realtime` over live IPC so real `BackendEvent`s hydrate the Rune UI (`内核运行中`), replays UI interactions, captures `.png` + `.tree.json`, stops the daemon gracefully, and verifies `meow.pid`, `controller.sock`, and `ui.sock` are cleanly removed on exit.
3. **Isolated live-core backend tests (`live-backend`)**: `cargo test -p meowoo backend::tests::live_backend_`, `cargo test -p meowoo --test ipc_runtime`, `cargo test -p meowoo-window`, and `cargo test -p meowoo-core-manager --test lifecycle` create disposable `tempfile::tempdir()` environments, validate generated YAML with real `meow -t`, exercise `ui.sock` IPC, and shut down cleanly.

**Live interactive window tip**: `MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=/tmp/meowoo-dev-manual target/debug/meowoo` starts the resident daemon with isolated single-instance lock, `ui.sock`, dev port (`Port::DEV_MIXED`), and data directory, and automatically spawns sibling `target/debug/meowoo-window`.

## Doctor

Run the read-only doctor check before driving any feature:

```bash
.agents/skills/verify-meowoo/scripts/verify-meowoo.sh doctor
```

Doctor verifies:
- `target/debug/meowoo` and `target/debug/meowoo-window` exist and are executable
- `meowoo-window --list-scenes` succeeds and lists the required built-in scenes (`overview`, `proxies`, `proxies-empty`, `connections`, `stats`, `drawer`, `settings`)
- `cargo`, `ffmpeg` (for `--video`), Rune's `motion-audit/analyze.py`, and `meow` core availability

## Drive

Use the executable helper `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`, which wraps Rune's AI-verification capabilities:

### 1. Key-based headless interaction & offscreen snapshot (`drive`)

Write a Rune input script JSON using stable element keys (`nav-Proxies`, `tb-theme`, `pe-add-btn`, `conn-c2`), keyboard shortcuts (`{"type": "key", "name": ",", "cmd": true}`), clipboard (`{"type": "paste", "text": "..."}`), file dialogs (`{"type": "file-dialog", "path": "..."}`), and marks (`{"type": "mark", "name": "end"}`) into `/tmp/meowoo-verify-<RUN_ID>/`, then drive:

```bash
.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive \
  --run-id <RUN_ID> \
  --feature <feature-id> \
  --scene <scene-name> \
  --script /tmp/meowoo-verify-<RUN_ID>/<script>.json \
  --at mark:end \
  --chrome --first-pixels
```

Extra Rune-native flags supported by `drive`:
- `--crop <KEY>`: crop the PNG directly to one element key (e.g. `--crop px-empty`) for focused visual inspection
- `--size <WxH>`: test responsive layout at minimum window size (`--size 960x640`) or default (`1280x820`)
- `--theme dark|light`: override system appearance
- `--strip x,y,w,h [--frames 36 --every 6]`: tile an interaction or animation into a single filmstrip PNG so an AI reviewer can inspect the whole motion in one image
- `--video`: stream frames into `ffmpeg` with `--keys` (on-screen keycaps) and `--pointer` (click ripples) to produce `<label>.mp4`
- `--trace`: emit Rune motion-lint JSONL (`<label>.trace.jsonl`)

### 2. Accessibility tree assertion (`assert-key`)

Assert element presence/absence from `--tree` JSON:

```bash
.agents/skills/verify-meowoo/scripts/verify-meowoo.sh assert-key \
  target/verify-proof/<RUN_ID>/<feature-id>/<label>.tree.json \
  --present page-Proxies \
  --absent page-Overview
```

### 3. macOS traffic-light & first-pixel audit (`chrome-audit`)

Verify zero overlap with macOS window traffic lights at default or minimum window size (`960x640`) and record `--first-pixels` timing:

```bash
.agents/skills/verify-meowoo/scripts/verify-meowoo.sh chrome-audit \
  --run-id <RUN_ID> \
  --feature layout \
  --scene overview \
  --size 960x640
```

### 4. Motion-lint & idle zero-redraw audit (`motion-audit`)

Capture `--trace-all --trace` JSONL over an interaction script and run Rune's `motion-audit/analyze.py` (when available) to catch pops, jumps, invisible work, jank, unexpected retargets, or idle redraws (`at-rest frames` drawing none):

```bash
.agents/skills/verify-meowoo/scripts/verify-meowoo.sh motion-audit \
  --run-id <RUN_ID> \
  --feature connections \
  --scene connections \
  --script /tmp/meowoo-verify-<RUN_ID>/open-drawer.json
```

### 5. Full-stack dual-binary GUI + live `meow` core E2E (`live-e2e`)

Run the resident `meowoo` daemon + on-demand `meowoo-window --socket <ui.sock> --realtime` inside an isolated `MEOWOO_DATA_DIR` with an ephemeral `MEOWOO_MIXED_PORT`, `MEOWOO_NO_TRAY=1`, and `MEOWOO_NO_SYSPROXY=1` to prove `meowoo-window <-> ui.sock <-> resident meowoo <-> real meow core` end to end:

```bash
.agents/skills/verify-meowoo/scripts/verify-meowoo.sh live-e2e --run-id <RUN_ID>
```

You can also pass a custom `--script FILE.json`, `--at mark:end`, and `--label <name>`. `live-e2e` automatically verifies `内核运行中` appears in the rendered accessibility tree and that `meow.pid`, `controller.sock`, and `ui.sock` are cleanly removed on exit.

### 6. Resident lightweight baseline audit (`resident-audit`)

Verify the dual-binary resident lightweight invariants automatically in an isolated environment:
1. `otool -L` on `meowoo` links zero `Metal`, `QuartzCore`, `AVFoundation`, or `IOSurface` frameworks.
2. Launching isolated `meowoo --background` creates `0600` `ui.sock`; attaching and closing `meowoo-window` leaves zero lingering `meowoo-window` processes while `meowoo` stays alive.
3. Settled resident `meowoo` `phys_footprint` (`proc_pid_rusage` / `footprint -p`) stays ≤ 20 MB (pass `--release` to audit release binaries or `--max-footprint-mb` to tighten the cap).

```bash
.agents/skills/verify-meowoo/scripts/verify-meowoo.sh resident-audit --run-id <RUN_ID>
```

### 7. Live-core & UI runtime integration checks (`live-backend`)

Run isolated real-`meow` backend tests, `ui.sock` IPC runtime tests, `meowoo-window` tests, and headless Rune `Runtime` interaction tests:

```bash
.agents/skills/verify-meowoo/scripts/verify-meowoo.sh live-backend --run-id <RUN_ID>
```

## Evidence

Proof artifacts are stored under `target/verify-proof/<RUN_ID>/` (ignored by git via `/target/`):

- `<feature-id>/<label>.tree.json` — Rune accessibility tree (`key`, `role`, `name`, `actions`, `bounds`)
- `<feature-id>/<label>.png` — GPU-complete offscreen PNG (or `--crop KEY` component crop); **always visually inspect via `read_file`**
- `<feature-id>/<label>.strip.png` / `<label>.mp4` — filmstrip or annotated video proof for transitions/animations
- `<feature-id>/<label>.trace.jsonl` / `<label>.motion.log` — Rune motion-lint trace and analyzer findings
- `<feature-id>/<label>.log` — Rune frame timings (`gpu init`, `first frame`, `at-rest frames`), `--first-pixels`, and `--chrome` overlap checks
- `live-backend/transcript.log` — full `cargo test` stdout/stderr and exit code for real `meow` core lifecycle, `ui.sock` IPC, `meowoo-window`, & backend tests
- `resident-audit/resident-audit.log` — `otool -L` zero-GPU linkage proof, `ui.sock` `0600` check, zero lingering `meowoo-window` check, and settled `meowoo` `footprint` measurement (≤ 20 MB)

Proof standards:
- Exercise the real user path (key-based tap, keyboard shortcut, real `meow` core) rather than internal state setters.
- Capture **before and after** (or a `--strip` filmstrip) for state transitions, not only the final screen.
- Visually inspect every `.png` / `.strip.png` artifact before reporting pass.
- Report any skipped live test explicitly (never claim a skipped test as verified).

## Cleanup

Clean only the scratch input directory for your `RUN_ID`; never kill processes by name and never delete proof artifacts:

```bash
.agents/skills/verify-meowoo/scripts/verify-meowoo.sh cleanup --run-id <RUN_ID>
```

Confirm after cleanup that `target/verify-proof/<RUN_ID>/` still contains every proof artifact.

## Helpers

- [`.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`](scripts/verify-meowoo.sh) — executable helper implementing `doctor`, `drive`, `assert-key`, `chrome-audit`, `motion-audit`, `live-e2e`, `resident-audit`, `live-backend`, and `cleanup`.
