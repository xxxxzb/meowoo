# Meowoo verification map

See [`../SKILL.md`](../SKILL.md) for build/launch, `doctor`, `verify-meowoo.sh` commands (`V=.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`), evidence standards, and cleanup. Read the matching feature file below before driving a behavior.

## Feature entry contract

Each feature file starts with an H1 title + one-paragraph summary, followed by four H2 sections in order: `Sub-features`, `How to get to it (user POV)`, `Driving it with verify-meowoo`, and `Gotchas`. Index completeness and heading order are enforced by `repo_hygiene.rs`; `--scene` names are enforced against `SCENES` by `page_regression_tests/scenes.rs`.

## Features

- [Navigation and theme](./navigation-and-theme.md) — sidebar/shortcuts (`Cmd+1`..`Cmd+8`, `Cmd+,`), toolbar TUN/theme controls, toasts, Overview (traffic wave/60s/5m, dual memory, exit stability, usage ring, top hosts/rules), motion & chrome clearance.
- [Proxies and subscriptions](./proxies-and-subscriptions.md) — strategy-group card layout & drag reorder, empty-state onboarding/validation/paste/import, error toast details, and no-match filter reset.
- [Connections and drawer](./connections-and-drawer.md) — connection filters/search, empty vs filtered no-match reset, slide-over detail drawer, and `Escape` dismiss.
- [Stats](./stats.md) — `分流` (Today/7d/30d/90d KPIs, stacked bar, donut, rankings, empty state) and `订阅用量` (Provider/Estimate/Degraded/Unset, calibration, alerts, config modal).
- [Rules](./rules.md) — target chip filtering, search, no-match reset, toggle/reorder/add rules, provider refresh, and per-subscription overlay persistence across reload/restart.
- [DNS](./dns.md) — ad-hoc lookup, cache/Fake-IP flush, record search, and capability-gated modes (`dns` vs `dns-caps`).
- [Logs](./logs.md) — severity pills, search, no-match reset, stream pause, and log folder reveal.
- [Settings](./settings.md) — appearance & window material, subscriptions, network/port/DNS override/IPv6, TUN & helper states, system proxy conflict/takeover, app self-update, core channel/upgrade, and log level.
- [Menubar native menu & headless preview](./menubar.md) — resident native macOS `NSMenu` / `NSStatusItem`, on-demand `meowoo-window` lifecycle, and headless `--scene menubar*` previews.
- [Core lifecycle and backend](./core-lifecycle-and-backend.md) — real `meow` core lifecycle, helper security & hot TUN, `ui.sock` IPC, hibernation, traffic accounting, `resident-audit`, `live-backend`, and `live-e2e`.
