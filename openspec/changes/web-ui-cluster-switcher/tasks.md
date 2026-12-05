# Tasks

## 1. Refresh the chosen cluster

- [x] 1.1 Make `api::refreshed_state` and `api::refreshed_state_per_node` use the connected cluster's name for the cached state and reconcile, and make `Config::active_cluster` prefer an explicit name over the current context, which it ignored (design D1). Verify with a test where `--context` names a cluster other than the current context and the refreshed nodes are that cluster's

## 2. Switchable cluster

- [x] 2.1 Add `Snapshot.cluster`, the active-cluster watch channel, the poller following it, and dropping refreshes of a cluster that's no longer active (D2). Verify with poller tests: a switch resets the snapshot and notifies, the next poll refreshes the new cluster, and a stale result is dropped
- [x] 2.2 Add `POST /cluster` (D3) and pass the active cluster to log streams (D4). Verify with router tests: switch with and without `HX-Request`, 404 for an unknown cluster, 403 cross-origin, 401 without a cookie, and (the UI has no code path that writes the config file) a log stream started before a switch keeping its cluster
- [x] 2.3 Add the header's cluster menu, and name the snapshot's cluster in the title, the header and JSON (D5). Verify with router tests of the menu, the selected option and JSON after a switch

## 3. Docs and checks

- [x] 3.1 Update the README's Web UI section for the switcher. Verify by reading it against the spec
- [x] 3.2 Run `cargo fmt --check`, `cargo clippy --all-targets` and `cargo test` (inside `devenv shell` with `SQLX_OFFLINE=1`), and switch in a browser between `home` and an unreachable test cluster in a temporary config. Verify they pass and note what the check found. Checked on 2026-12-05 with a temporary config of `home` and a TEST-NET cluster: choosing `unreachable` on the Workloads tab reloaded it as `skate · unreachable`, showed "Waiting for the first refresh of unreachable…" with none of `home`'s pods, then the connection timeout; choosing `home` again brought its pods back; the config file's current context stayed `home`
