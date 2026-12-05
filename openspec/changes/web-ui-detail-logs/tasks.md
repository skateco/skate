# Tasks

## 1. api

- [x] 1.1 Move `export_manifest` and `to_manifest` from `get::lister` to `api::manifest` and update their users (design D2). Verify with `cargo test`: the pinned `get` output is unchanged
- [x] 1.2 Add `api::workload_pods` (D2). Verify with unit tests for a Deployment's, a DaemonSet's and a CronJob's pods, and that pods of another namespace or workload are left out

## 2. Detail pages

- [x] 2.1 Add `/view/{kind}/{namespace}/{name}` and its fragment, with the object's row, its pods or mounting pods, and its applied manifest; 404 for Secrets and unknown kinds; a "no longer exists" message (D1). Verify with router tests per kind group, for a removed object, and that `/view/secret/...` is 404 with no data
- [x] 2.2 Link each list row's name to its detail page, except Secrets (D1). Verify with router tests of the links in each tab

## 3. Logs

- [x] 3.1 Make `SshManager` `Send` and `SkateDeps` `Clone`, and add the `LogSource` seam with the real implementation (D3). Verify that it compiles and the existing tests pass
- [x] 3.2 Add `/logs/{kind}/{namespace}/{name}?tail=`, streaming `log` events and a final `end`, in a spawned task aborted when the stream is dropped, behind a limit of 8 (D3). Verify with tests using a scripted `LogSource`: the events and their JSON, `tail` validation, 404 for other kinds, 429 past the limit, and that dropping the response aborts the task

## 4. TypeScript

- [x] 4.1 Add `typescript`, `src/ui/ts/` and the `npm run build` script; make `build.rs` compile only when sources are newer than `ui.js`; serve `/static/ui.js`; update the sind and Lima build scripts (D4). Verify that a clean build produces `ui.js`, a second build compiles nothing, and a router test of its content type
- [x] 4.2 Write the connection indicator and the log view (D5), with the log view's markup on the pod and workload detail pages. Verify that `tsc` passes with `strict`, with router tests of the markup, and in a browser in 5.2

## 5. Interval, docs and checks

- [x] 5.1 Default `--refresh-interval` to 5 (D6) and update the README for detail pages, logs and the interval. Verify with the CLI flag test and by reading the README against the spec
- [x] 5.2 Run `cargo fmt --check`, `cargo clippy --all-targets` and `cargo test` (inside `devenv shell` with `SQLX_OFFLINE=1`), then check in a browser against the `home` cluster, read-only: detail pages, following, pausing, downloading and leaving a pod's logs, with read-only `ps` on the node showing no `podman logs` left behind, and the indicator when `skate ui` stops. Verify they pass and note what the check found. Checked against `home` on 2026-12-05: a Deployment's page showed its row, its six pods with their nodes and its applied manifest, and its logs streamed from all three nodes with each line's node; pause, resume, download (one line per received line, prefixed with the node) and changing the tail (the old stream aborted, a new one opened) worked; the pods were quiet, so no line arrived while paused and buffered resume wasn't exercised. On leaving the page the browser aborted the stream and `skate ui`'s SSH connections for it closed within 2 seconds; `ps` on the nodes wasn't possible because plain `ssh` from this machine hangs, so the node side rests on the gateway ending a request when its channel closes. Stopping `skate ui` showed the "not live" badge. Found: the gateway delivers these pods' ordinary output on stderr, so stderr is no longer coloured as a warning

## 6. Fixes from review

- [x] 6.1 Stream logs only after the user presses "Show logs", and stop on "Hide logs". Verify with a router test that the panel starts hidden with the toggle, and in a browser
- [x] 6.2 Morph refreshes instead of replacing the container (design D7), so a click overlapping a refresh still opens the page. Verify in a browser: a refresh started just before a click on a pod no longer leaves the page without its URL (reproduced before the fix), and a link element survives a refresh
