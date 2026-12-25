# Stats

Stats (`Page::Stats`, sidebar `统计`) has two tabs: `分流` (local 90-day split-routing KPIs, stacked bar chart, proxy/direct/unclassified donut, App/Domain/Rule/Node rankings, no export) and `订阅用量` (ProviderData / LocalEstimate / Sync-Failed Degraded / Unconfigured tracking, projection curve, node multiplier breakdown, calibration, once-per-cycle threshold alerts, and config modal).

## Sub-features

- `stats-usage-isolation`: verifies that a second local subscription with no traffic shows zero usage even when the active subscription has live connections and recorded traffic (`cargo test -p meowoo-ui stats_inactive_subscription_excludes_active_nodes_and_global_history`).
- `stats-split`: `stats-tab-split`, 90-day retention note (`stats-retention-note`), time windows (`stats-range-today`/`7d`/`30d`/`90d`), 4 KPIs (`stats-kpi-total`/`proxy`/`direct`/`unclassified`), `stats-split-bar-chart`, `stats-split-donut-chart` (`stats-donut-unclassified`), rankings (`stats-rank-app`/`domain`/`rule`/`node`), and empty state (`stats-split-empty`).
- `stats-rank-history` shows daily samples for App, Rule type and Node in the selected range. `stats-rank-live` lists open connections. Domain starts in live mode. Use `stats-domain-history` to record new domain traffic from that point on. Turning it off erases domain rankings while keeping traffic totals and other rankings. `stats-rank-scope` shows `排行已截断` when sampling hit the daily limit for the selected dimension and period.
- `stats-usage-states`: `机场数据` (`stats-usage-provider`), `本地估算` (`stats-usage-estimate`, threshold border + `stats-usage-alert-badge`), `同步失败 · 本地估算` (`stats-usage-degraded`, `stats-sync-err`, `stats-calibrate-in`, `stats-resync-btn`), `手动校准` with independent remote sync-failure notice (`stats-usage-calibrated`, `stats-metric-baseline`, `stats-metric-post-delta`, `stats-metric-current-used`, collapsible `stats-usage-details-toggle` / `stats-usage-details-panel` with active-connection scope label), and `未设置` (`stats-usage-unset`, `stats-unset-config-btn`), plus `stats-usage-projection-chart` (`stats-usage-projection-basis`, `stats-curve-today-axis`, `stats-curve-range-axis`) and `stats-usage-breakdown-card`.
- `stats-usage-calibration-and-modal`: manual GB calibration (`stats-calibrate-in`, `stats-calibrate-btn`, `stats-calibrate-err`), remote probe sync on provider data, once-per-cycle threshold toast, and config modal (`stats-usage-modal`, `stats-modal-quota-in`, `stats-quota-preset-*`, `stats-modal-reset-in`, `stats-modal-zone-in`, `stats-modal-auto-mult`, `stats-modal-alerts`, `stats-modal-save`/`clear`, `Escape` / `stats-modal-scrim` dismiss).

## How to get to it (user POV)

- Click `统计` (`nav-Stats`) or press `Cmd+4`, then switch between `分流` (`stats-tab-split`) and `订阅用量` (`stats-tab-usage`).
- On `分流`, pick a time window and ranking dimension; on `订阅用量`, switch subscriptions (`stats-sub-*`), calibrate in `stats-calibrate-in`, or open `预估设置` (`stats-usage-settings-btn`).

## Driving it with verify-meowoo

Preconditions: `doctor` reports `READY` and `/tmp/meowoo-verify-$RUN_ID` exists (`V=.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`).

- **Split tab & empty state:** drive `--scene stats`, `--scene stats-light`, and `--scene stats-empty` at `1280x820` and `960x640` with `--chrome`. Assert `page-Stats`, `stats-retention-note`, `stats-kpi-total`/`proxy`/`direct`/`unclassified`, `stats-split-bar-chart`, `stats-split-donut-chart`, `stats-donut-unclassified`, and `stats-split-rank-card` (and `stats-split-empty` on `stats-empty`). Switch `stats-range-30d` + `stats-rank-node` (`mark:end` at `t=0.6`) on `--scene stats`.
- On the split tab, switch between today and 30 days, select Domain and close the connection. The live count and domain row should disappear. Switch back to `stats-rank-history` and check that sampled app bytes and period KPIs survive. Run `cargo test -p meowoo-ui stats_split_keeps_sampled_totals` for a deterministic sample.
- Keep a connection open and transfer data with domain history off. Enable history before the next poll and leave the connection idle. The historical domain row should stay absent until more bytes arrive. Run `cargo test -p meowoo --bin meowoo -- domain_history_excludes_ idle_flush_expires_` for the consent boundary, failed reads, update handoff and idle expiry.
- Run `cargo test -p meowoo-model --lib ranks_and_time_buckets_expire` for local midnight and daylight saving time. Run `cargo test -p meowoo-ui --lib stats_domain_rank_admits` to check the 65th large host and the truncation notice. Switch dates, dimensions and live mode to verify the notice stays scoped to the affected history.
- On the usage tab, choose a subscription, open `stats-usage-settings-btn`, set day 31 and enter `+05:45` in `stats-modal-zone-in`. Save and reopen. Check `stats-cycle-meta` and `stats-curve-range-axis` against the provider calendar. Verify `+14:15` keeps the modal open with an inline error. Run `cargo test -p meowoo-ui stats_reset_zone` for the February boundary.
- **Usage states & modal:** drive `--scene stats-usage-provider`, `--scene stats-usage-provider-light`, `--scene stats-usage-estimate`, `--scene stats-usage-estimate-light`, `--scene stats-usage-degraded`, `--scene stats-usage-degraded-light`, `--scene stats-usage-calibrated`, `--scene stats-usage-calibrated-light`, `--scene overview-usage-degraded`, `--scene overview-usage-degraded-light`, `--scene stats-usage-unset`, and `--scene stats-usage-modal` at `1280x820` and `960x640` with `--chrome`; confirm zero traffic-light overlaps, aligned today/cycle axes, no scaled pre-anchor history, no `校准偏移量` metric, and clean PNGs.
- **Calibrated details expand:** on `--scene stats-usage-calibrated`, tap `stats-usage-details-toggle` (`mark:end`) and assert `stats-usage-details-panel`, `stats-ref-cycle-raw`, `stats-ref-cycle-weighted`, and `stats-node-scope-title` clearly separate local cycle history and active-connection node totals from the calibrated baseline.
- **Modal save & inline calibration:**
  - Calibrate to exactly 200 GB on a 200 GB plan. Confirm the badge and toast indicate the limit was reached and remaining usage is 0 B. At 225 GB confirm a 25 GB overage.
  - On `--scene stats-usage-estimate`, tap `stats-usage-settings-btn` -> `stats-quota-preset-500` -> `stats-modal-auto-mult` -> `stats-modal-save` (`mark:end`).
  - On `--scene stats-usage-estimate`, tap `stats-calibrate-in`, paste `184`, tap `stats-calibrate-btn` (`mark:end`); assert `toast-card` shows the 90% alert and `stats-usage-alert-badge` updates.
- **Cycle and retry boundaries:** check that the last cycle day precedes the reset date, and pending accounting shows no projection. Retry a failed sync and submit a manual calibration while waiting. Confirm the retry button returns and clearing local settings removes the manual baseline, including after restoring a quota. At 960×640 check long subscription names leave the settings button reachable.
- **Idle zero-redraw:** run `motion-audit --scene stats --frames 150` over switching `stats-tab-usage`, opening/closing `stats-usage-modal` with `Escape`, and resting; confirm zero idle draws.

## Gotchas

- Split totals follow the system calendar, including historical daylight saving offsets. New records use 15-minute buckets. Older hourly records use the hour start, so a fractional-hour midnight can only be approximated.
- When more than eight dates have traffic, the 30-day and 90-day charts use six consecutive 5-day or 15-day groups. Each label gives the first date in its group. Sparse charts show individual dates with traffic.
- Split totals and rankings retain today and the preceding 89 local dates. The resident checks expiry every minute even with the core stopped and the window closed. It also prunes on load. Rankings keep the local date at sampling time.
- Each dimension retains at most 64 names per day. Once full, a larger incoming byte count can replace the smallest entry. Discarded bytes can lower the reported rankings. Split totals still include them. Connections that close between samples can be absent.
- Domain sampling is off by default. Enabling first settles outstanding bytes with recording off. If the read fails or the resident restarts without a trusted checkpoint, the first successful poll establishes the domain baseline while still counting overall traffic and other rankings. Only hostnames are eligible. URLs, IP addresses, ports, process paths, rule payloads and connection IDs are excluded. Historical connection and block counts are unavailable.
- Each subscription uses its own fixed UTC offset, defaulting to UTC. Supported values span UTC−12 to UTC+14 in 15-minute steps. Change the setting manually if the provider observes daylight saving time. Reset dates, calibration, provider freshness and alerts use this clock.

- `stats-usage-modal` scrims leave the top-left `84x46pt` clear of macOS traffic lights; check `--chrome` logs at both `1280x820` and `960x640`.
- Non-error toasts run a `4.5s` auto-dismiss timer while visible; dismiss `toast-close` or audit non-toast transitions when checking idle zero-redraw in `motion-audit`.
