# Tasks

## 1. Service VIP in spec.clusterIP (D1, D7)

- [ ] 1.1 `ServiceController::apply` reuses the stored record's `spec.clusterIP` when it is a valid address in the service range, otherwise allocates from `service-ips`; the applied `clusterIP` is overwritten before upsert. Verify: unit tests "first apply stores an allocated clusterIP", "re-apply keeps the clusterIP and DNS entry", "applied clusterIP is replaced".
- [ ] 1.2 Service `unfixup` clears `spec.clusterIP`/`clusterIPs`. Verify: unit test that `try_export_manifest` of a stored Service has no `clusterIP`.

## 2. Shared sync (D2, D3)

- [ ] 2.1 Refactor the per-Service sync in `src/skatelet/ipvs.rs` into a function taking the Service record and VIP and returning whether it changed, without reloading keepalived. Verify: existing ipvs tests pass against the new function.
- [ ] 2.2 Add `skatelet ipvs sync-all`: syncs every db Service, skips (and logs) ones without `clusterIP` or selector, removes `<name>.<ns>.conf` files and cache files with no db record, reloads keepalived once only if something changed. Remove `ipvs sync`. Verify: unit tests with a temp keepalived dir: "no change → no reload", "one changed → one reload", "bad Service skipped, others synced", "orphan conf removed and reload".
- [ ] 2.3 Replace the handlebars `skate-ipvsmon.{service,timer}` templates with static shared units in `NodeSpec.units` (timer enabled+started, service neither). Verify: node_spec tests list both units; `cargo test node_spec`.

## 3. Service apply/delete without systemd units (D4)

- [ ] 3.1 `ServiceController::apply` no longer writes units or runs `daemon-reload`/`enable`/`reset-failed`; it runs `systemctl start --no-block skate-ipvsmon.service`. Verify: unit test asserting the exec calls contain no `daemon-reload` and exactly the `--no-block` start.
- [ ] 3.2 `ServiceController::delete` removes the db record, DNS entry, `<svc>.conf` and cache files, then the `--no-block` start; no unit stop/disable/rm/daemon-reload. Replace the timer-order test from #373 accordingly. Verify: unit test of the exec calls and that the conf file is gone.
- [ ] 3.3 Pod deletion starts `skate-ipvsmon.service` instead of `skate-ipvsmon-<deployment>.service`. Verify: pod controller test.

## 4. Migration in setup (D5)

- [ ] 4.1 Setup step that migrates `/etc/systemd/system/skate-ipvsmon-<svc>.service` units: parse `<svc>` and `<ip>` from `ExecStart`, set `spec.clusterIP` on the db record if missing, stop/disable timer and service, delete both files, mark daemon-reload needed; unparseable units are removed with a warning; the shared `skate-ipvsmon.service` is never touched. Verify: setup tests in `src/skatelet/admin/tests.rs` for "migrates IP and removes units", "no legacy units → unchanged", "unparseable unit warns and is removed".

## 5. Concurrent broadcast ops (D6)

- [ ] 5.1 In `DefaultScheduler::apply`, run the `apply_on_node` calls of a plan entry concurrently when every op is Create/Clobber with a preset node and a Secret/ConfigMap/Service resource and not dry-run; print and reconcile results in node order. Verify: scheduler test with a node client mock that records call start/end showing overlap for a Service on 3 nodes, and a test that one failed node is reported while the others reconcile.

## 6. End-to-end check

- [ ] 6.1 Build CLI + x86_64 skatelet from the same commit, `skate upgrade node` slop, slim, flim; verify only the shared timer exists, `server.homepage` still serves on its old VIP, and its stored `spec.clusterIP` equals the old unit's IP.
- [ ] 6.2 Re-run `hack/loadtest run home` (Mac kept awake, no `skate ui` running) and compare apply-per-deployment with the 2026-12-07 baseline; record results in the PR.

## Workflow follow-up

- Archive the change and sync the new specs after merge.
