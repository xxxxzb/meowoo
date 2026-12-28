# DNS

DNS lets a user inspect resolver/Fake-IP/cache status, run ad-hoc domain lookups, flush DNS or Fake-IP caches, and search recent records across capability-gated core modes (`dns` vs `dns-caps`).

## Sub-features

- Enter a bare hostname, then use `dns-diagnose` in `dns-site-card`. This action sends HTTPS HEAD via the local proxy and queries DNS. A 405 response means the server answered. Check no redirects, no URLs with credentials or paths, timeout advice and retry. Rule predictions are distinct from observed new connections. Repeated checks must discard stale results.

- `dns-query`: domain input `dns-query-input` + `解析` (`dns-query-btn`).
- `dns-flush`: `清空 DNS 缓存` (`dns-flush-cache`) and `清空 Fake-IP` (`dns-flush-fakeip`).
- `dns-search` (`Cmd+F`) matches domains and every returned IP address. Use `dns-load-more` for the next 120 matches and `dns-clear-filter` to reset an unsuccessful search.
- `dns-capabilities-mode`: renders capability-gated cache/pool stats between `--scene dns` and `--scene dns-caps`.

- When a subscription provider is rejected, both nameserver policies and the DNS filter lists drop its rule-set references. In a comma-separated policy the remaining names keep the original upstream unless there is a separate policy for those names.

## How to get to it (user POV)

- Click `DNS` (`nav-Dns`) or press `Cmd+6`.
- Enter a hostname in `dns-query-input` and click `解析`, or click either cache-flush button.

## Driving it with verify-meowoo

Preconditions: `doctor` reports `READY` and `/tmp/meowoo-verify-$RUN_ID` exists (`V=.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`).

- **Baseline & capability variants:** drive `--scene dns`, `--scene dns-caps`, and `--scene dns-light` with `--chrome` (plus `--crop dns-table-card`). Assert `page-Dns`, `dns-table-card`, `dns-table-header`, `dns-query-input`, `dns-query-btn`, `dns-flush-cache`, `dns-flush-fakeip`, and `dns-search` are present.
- **Ad-hoc query:** on `--scene dns`, tap `dns-query-input`, type `example.com`, tap `dns-query-btn`, capture at `mark:end` (`t=0.6`), and inspect PNG/tree.
- In `--scene dns-light`, start a site check for `chatgpt.com` and submit a DNS lookup for `example.test` while the check is pending. The previous DNS answer should disappear. The pending site check should still name `chatgpt.com`. Verify a blank submission and a stopped core each explain how to proceed.
- Run `cargo test -p meowoo-ui --lib dns_drawer_rejects_late_answers` to check that a full command queue leaves the new target visible and a late answer for the previous domain stays hidden.
- In `--scene dns`, search for `120.92.78.98` and verify the second address matches `www.bilibili.com`. Search for `absent.test` and check the total and reset button. Clear the filter to restore all seven records. Run `cargo test -p meowoo-ui --lib dns_record` to check empty data and access beyond the first 120 rows.
- **Light-mode caret & selection:** on `--scene dns-light`, tap `dns-query-input`, replace text via `Cmd+A` + paste (`mark:focused`), then press `Cmd+A` (`mark:selected`), capturing `--crop dns-query-input` at both marks to verify caret and selection contrast on white field background.

## Gotchas

- In pure `--scene` headless mode, no live `meow` core answers DNS queries; use `live-e2e` to verify live backend responses.
- Always inspect both `--scene dns` and `--scene dns-caps` when editing capability-gated UI in `pages/dns.rs`.

Run `cargo test -p meowoo-core-manager --lib dns_` to verify import, reload and helper normalization. Check that mixed provider lists retain valid names, including names that differ only in case. Domain patterns, literal domains, unrelated policy keys and fallback actions must stay intact.
