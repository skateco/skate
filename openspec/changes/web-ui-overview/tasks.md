# Tasks

## 1. Figures

- [x] 1.1 Add `src/api/overview.rs` with `Overview` and `overview()` (D2): usage, nodes, pods by status, workloads and needs attention. Verify with unit tests for the healthy cluster, a node without figures, the CronJob exit rule, the namespace filter, the item order and the cap

## 2. Routes

- [x] 2.1 Add `Listing::Overview` (D1): first in the Cluster group, path `/`, fragment `/fragments/overview`, and not reachable as `/cluster/overview`. Verify with unit tests of the sidebar order and paths
- [x] 2.2 Make `/` render the overview, keep the 308 from `/?tab=`, and add `/api/overview`. Verify with router tests:
  - `/` shows the overview with its link marked current
  - `/?tab=workloads` still redirects
  - `/api/overview?namespace=web` returns the filtered figures, and 401 without the cookie
  - before the first refresh the page says so

## 3. Page

- [x] 3.1 Add the overview's view model in `views.rs` (gauge text, percent and tone; stat lines; attention items with links) and `overview.hbs` (D3, D4). Verify with unit tests of the tone thresholds and router tests that the page shows the figures, the links and the needs-attention items
- [x] 3.2 Add `components/_gauge.scss` and `components/_stat.scss`, and the overview grid. Verify with `npm run lint`

## 4. Docs and checks

- [x] 4.1 Update the README's Web UI section for the overview. Verify by reading it against the spec
- [x] 4.2 Run `cargo fmt --check`, `cargo clippy --all-targets`, `cargo test` (inside `devenv shell` with `SQLX_OFFLINE=1`) and `npm run lint`, then check in a browser against `home`, read-only, in light and dark and at 375px. Check that the figures match the Nodes and Pods pages, that the namespace filter applies to the counts, and that a snapshot update arrives. Note what the check found. Checked on 2026-12-06 against `home`, read-only. fmt, clippy (nothing in the changed files), tests (642) and `npm run lint` pass. In the browser:
  - the overview showed 3 of 3 nodes healthy, 12 pods (7 running, 1 created, 4 exited) and 3 workloads, matching `/api/pods` and the CronJobs list
  - the fragment refreshed every 5s
  - light, dark and 375px render as intended
  - Needs attention listed two exited `homefinder/cron` pods, which have no CronJob label; homefinder has no CronJob now. `dyndns/cron`'s exited pod, which has the label, wasn't listed
  - the namespace filter is covered by router tests, not checked in the browser

## Workflow follow-up

- Stack the PR on the `web-ui-layout` archive PR with `gh stack add`.
- Archive the change once it has merged.
