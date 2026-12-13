---
name: verify-meowoo
description: "Drive and prove user-facing behavior of the Meowoo macOS Rune GUI app and its supervised meow proxy core using Rune's headless tooling plus isolated live-backend, resident-audit, and live-e2e checks. Use whenever verifying UI, layout, tray, IPC, or core/backend changes in meowoo."
---

# Verify Meowoo

Read [`features/README.md`](features/README.md) first, then follow the matching feature file.

Changes touching `meowoo`, `meowoo-window`, `meowoo-ipc`, `meowoo-tray`, `meowoo-core-manager`, `meowoo-core-client`, or `meowoo-helper` also require `resident-audit`, `live-e2e`, and `live-backend`.

## Launch

Build both binaries once before driving:

```bash
cargo build -p meowoo -p meowoo-window
```

Pick a unique `RUN_ID` (e.g. `RUN_ID="$(date +%Y%m%d-%H%M%S)"`), put scratch input scripts in `/tmp/meowoo-verify-$RUN_ID`, and never drive an already-running live desktop instance owned by the user or touch `~/Library/Application Support/Meowoo` or host `/Library/LaunchDaemons`.

Manual isolated interactive session (safe alongside production Meowoo):

```bash
MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=/tmp/meowoo-dev-manual target/debug/meowoo
# UI-only demo without daemon/core:
MEOWOO_DEMO=1 target/debug/meowoo-window
```

## Doctor

Run before driving any feature and require `READY`:

```bash
V=.agents/skills/verify-meowoo/scripts/verify-meowoo.sh
"$V" doctor
```

## Drive

Run `"$V" --help` for the full option list. Common invocations (all target stable Rune element `key`s or keyboard shortcuts, never brittle pixel coordinates):

```bash
# 1. Headless snapshot + accessibility tree (add --crop KEY, --size 960x640, --theme light, --strip x,y,w,h, --video, --trace)
"$V" drive --run-id "$RUN_ID" --feature <feature> --scene <scene> \
  --script /tmp/meowoo-verify-"$RUN_ID"/<script>.json --at mark:end --chrome --first-pixels

# 2. Accessibility tree key assertion
"$V" assert-key target/verify-proof/"$RUN_ID"/<feature>/<label>.tree.json --present <key> --absent <key>

# 3. macOS traffic-light clearance & first-pixel audit
"$V" chrome-audit --run-id "$RUN_ID" --feature layout --scene overview --size 960x640

# 4. Motion-lint & idle zero-redraw audit (passes --trace-all --trace; runs RUNE_MOTION_ANALYZE if set)
"$V" motion-audit --run-id "$RUN_ID" --feature <feature> --scene <scene> --script <script>.json --frames 120

# 5. Full-stack dual-binary GUI + live meow core E2E (isolated MEOWOO_DATA_DIR, MEOWOO_NO_TRAY=1, MEOWOO_NO_SYSPROXY=1)
"$V" live-e2e --run-id "$RUN_ID" [--script <script>.json --at mark:end --label <name>]

# 6. Resident daemon audit (zero GPU linkage, 0600 ui.sock, zero lingering meowoo-window, phys_footprint <= 20 MB)
"$V" resident-audit --run-id "$RUN_ID" [--release] [--max-footprint-mb 20]

# 7. Isolated live-core, helper, IPC, window, and UI runtime tests
"$V" live-backend --run-id "$RUN_ID"
```

## Evidence

Proof artifacts live under `target/verify-proof/<RUN_ID>/<feature>/` (gitignored): `.png`, `.tree.json`, `.strip.png` / `.mp4`, `.trace.jsonl` / `.motion.log`, `.log`, `live-backend/transcript.log`, `resident-audit/resident-audit.log`.

Proof standards:
- Exercise the real user path (key taps, shortcuts, real `meow` core), not internal setters.
- Capture **before and after** (or a `--strip` filmstrip) for state transitions.
- Visually inspect every generated `.png` / `.strip.png` via `read_file` before reporting pass.
- Report any skipped live test explicitly (never claim a skipped test as verified).

## Cleanup

Remove only `/tmp/meowoo-verify-<RUN_ID>`; never kill processes by name and never delete `target/verify-proof/<RUN_ID>/`:

```bash
"$V" cleanup --run-id "$RUN_ID"
```

## Helpers

- [`.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`](scripts/verify-meowoo.sh)
