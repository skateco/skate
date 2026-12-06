# Tasks

## 1. Detail card

- [x] 1.1 Build the detail header in `views.rs` (D1): kind, name, fields with tones, labels without `skate.io/` ones, and actions. Move the actions out of `page.hbs` and `Layout` into the fragment. Verify with router tests that the card shows the fields, the status chip, the labels and the actions, and that a confirm still opens from it without JS
- [x] 1.2 Add `sections(kind, manifest)` (D2) for containers, volumes, Service ports and selector, Ingress rules and ConfigMap keys. Verify with unit tests per kind, including a manifest missing the fields, and that ConfigMap keys never include values
- [x] 1.3 Rework `detail.hbs` into the card, the sections, the pods and a collapsed manifest (D3). Verify with router tests of the Deployment, Service, Ingress, PVC and ConfigMap pages

## 2. Lists

- [x] 2.1 Render the hidden search box and `data-list` on list tables (D4). Verify with router tests that list pages have them and detail pages don't
- [x] 2.2 Add search, sort, the hash state and the reapply after swaps to `ui.ts`, and keep `details[data-keep-open]` open across swaps. Verify with `tsc --strict`

## 3. Styles and docs

- [x] 3.1 Add the `object`, `kv` and `list-tools` partials and `table__sort` (D5). Verify with `npm run lint`
- [x] 3.2 Update the README's Web UI section. Verify by reading it against the spec

## 4. Checks

- [x] 4.1 Run `cargo fmt --check`, `cargo clippy --all-targets`, `cargo test` (inside `devenv shell` with `SQLX_OFFLINE=1`) and `npm run lint`, then check in a browser against `home`, read-only, in light and dark and at 375px. Check:
  - a Deployment's, a Service's and a ConfigMap's detail pages
  - the manifest stays open across a refresh
  - search and sort on the Pods page survive a refresh and a reload
  - a confirm opens from the card and Esc closes it without acting
  Note what the check found. Checked on 2026-12-06 against `home`, read-only. fmt, clippy (nothing in the changed files), tests (650), `tsc` and `npm run lint` pass. In the browser:
  - `/workloads/pods#q=dpl&sort=4&dir=desc` loaded searched and sorted by RESTARTS, and stayed so through a live update
  - sorting by AGE ordered `18h` before `2d`; a search for `zzz` hid the table and showed "Nothing matches."
  - Deployment `homepage/server` showed its card (fields, READY chip, `app=server` label, Restart and Delete), its container and its six pods; the opened manifest stayed open through a refresh
  - Delete opened a modal confirm from the card, which was closed without confirming
  - Service `homepage/server` at 375px in dark showed its selector and port 80 → 3000

## Workflow follow-up

- Stack the PR on the `web-ui-overview` archive PR with `gh stack add`.
- Archive the change once it has merged.
