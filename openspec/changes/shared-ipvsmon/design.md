# Design

## Context

See proposal.md for the motivation and the load-test numbers.

Today, `ServiceController::apply` (`src/controllers/service.rs`) upserts the Service record, allocates the next VIP from `/var/lib/skate/keepalived/service-ips` (always a new one), writes `skate-ipvsmon-<svc>.{service,timer}` with the VIP baked into `ExecStart=skatelet ipvs sync <svc> <ip>`, runs `daemon-reload`, `enable --now`, `reset-failed`, and adds a DNS entry `<svc>.svc.cluster.skate -> VIP`. `delete` reverses this with another `daemon-reload`.

`skatelet ipvs sync <svc> <ip>` (`src/skatelet/ipvs.rs`) reads the Service from the db, resolves `<selector>.<ns>.pod.cluster.skate`, compares a hash of the addresses and terminating set with the last run, and if changed renders `keepalived-service.conf` to `/var/lib/skate/keepalived/<svc>.conf` and reloads keepalived. Pod deletion (`src/controllers/pod.rs`) calls `skatelet ipvs disable-ip` then `systemctl start skate-ipvsmon-<deployment>.service` to sync immediately.

`src/resources/skate-ipvsmon.{service,timer}` are the per-Service templates. Node units are declared in `NodeSpec.units` (`src/node_spec.rs`) and installed by `skatelet admin setup` (`src/skatelet/admin/setup.rs`), which `skate upgrade node` runs.

In `DefaultScheduler::apply` (`src/scheduler.rs`) the plan's ops are executed one by one. Secrets, ConfigMaps and Services are planned with one op per node and the node already set; the remote call is `apply_on_node(client, admin, resource, manifest)`, then `state.reconcile_object_creation` updates the in-memory state.

## Goals / Non-Goals

**Goals:**
- Service apply/delete cost independent of how many Services exist, and no systemd work per Service.
- Background sync cost of one process per node per 2 s, not one per Service.
- Stable per-node VIPs across re-applies.

**Non-Goals:**
- Event-driven sync (following `podman events`): skate stays daemonless.
- A cluster-wide VIP (the same IP on every node).
- Filling the CLUSTER-IP column of `skate get services` (a follow-up; the value now exists).
- Removing the `daemon-reload` per CronJob.

## Decisions

**D1. VIP in the stored manifest's `spec.clusterIP`.** `ServiceController::apply` reads the existing record first; if its `spec.clusterIP` is a valid address in the service range, it is reused, otherwise a new one is allocated from `service-ips` (under the existing lock). The applied manifest's `clusterIP` is overwritten before upsert. The Service hash label is computed by the CLI before this, so the stored VIP does not change the hash and re-applies of unchanged Services stay no-ops. Alternative: a separate table or file of VIPs. Rejected: the manifest is already the per-node record, `clusterIP` is the field Kubernetes uses, and `get -o yaml` shows it for free.

**D2. `skatelet ipvs sync-all`.** Lists Services from the db (`list_resources_by_type(Service)`), and for each runs the existing per-Service logic, refactored to take the Service record and its VIP (from `spec.clusterIP`) and return "changed" instead of reloading. A Service with no `clusterIP`, or a selector without `app.kubernetes.io/name`, is logged and skipped; it doesn't fail the run. After the loop it deletes `/var/lib/skate/keepalived/*.conf` files that match a Service name pattern (`<name>.<ns>.conf`) and have no db record (the hash/lastresult/terminating files in `/run` stay: they are keyed by selector, shared with `ipvs disable-ip`, and cleared on reboot; the change hash moves from per-selector to per-Service so Services sharing a selector each get rewritten). If anything changed or was removed, it runs one `systemctl reload keepalived`. The per-Service `ipvs sync` subcommand is removed (no back-compat, per project policy).

**D3. Shared units from the node spec.** `skate-ipvsmon.service` (oneshot, `ExecStart=/usr/local/bin/skatelet ipvs sync-all`) and `skate-ipvsmon.timer` (`OnCalendar=*-*-* *:*:0/2`, `AccuracySec=1s`) are static files added to `NodeSpec.units`; the timer enabled and started, the service neither. They replace the handlebars templates. systemd never runs two instances of the oneshot at once, so overlapping passes can't happen.

**D4. Service apply/delete trigger a sync, without systemd unit changes.** After upsert and DNS, apply runs `systemctl start --no-block skate-ipvsmon.service` so the Service's config appears without waiting for the next tick and without blocking the apply on a full pass. Delete removes the db record and DNS entry, deletes `<svc>.conf`, and triggers the same `--no-block` start (the pass's orphan sweep covers a race with a running pass). Pod deletion starts `skate-ipvsmon.service` in place of the per-deployment unit.

**D5. Migration in `skatelet admin setup`.** A new setup step, before `units`, runs only when legacy files exist: for each `/etc/systemd/system/skate-ipvsmon-*.service` (not the shared `skate-ipvsmon.service`), parse `<svc>` and `<ip>` from `ExecStart`, set `spec.clusterIP` on that Service's db record if it has none, then `systemctl stop` and `disable` the timer and service, and delete both files. One `daemon-reload` follows (the `units` step already does one when files change; the migration step marks reload as needed). The `service-ips` counter is left as is, so new VIPs never collide with migrated ones. A legacy unit whose Service has no db record is just removed. Setup output reports each migrated Service.

**D6. Concurrent broadcast ops in the scheduler.** In `DefaultScheduler::apply`, for a plan entry whose ops are all `Create`/`Clobber` with a preset node and a Secret, ConfigMap or Service resource (and not dry-run), the remote `apply_on_node` calls run together with `futures::future::join_all`; results are then printed and reconciled into `state` sequentially in node order, keeping today's output and error handling per op. Every other entry runs exactly as now. Alternative: a per-node queue across all objects. Rejected: it breaks the cross-object ordering (Secrets before workloads) and needs state locking; per-object fan-out already turns 3 sequential calls into 1 round.

**D7. `--neat` drops `clusterIP`.** `SupportedResources::Service` `unfixup` clears `spec.clusterIP` (and `clusterIPs`), so exports re-apply cleanly.

## Risks / Trade-offs

- [A sync pass gets slower as Services grow: one DNS lookup per Service every 2 s] → lookups hit the node-local resolver; at 200 Services this is still one short-lived process. If it ever exceeds 2 s, systemd skips overlapping starts rather than stacking them.
- [One bad Service (missing selector) could block all others in a single shared pass] → D2 logs and skips it per Service.
- [The orphan sweep deletes a conf of a Service being applied concurrently, before its record is written] → apply upserts the record before triggering the sync, and the sweep only deletes files without a record.
- [Migration runs on a node with a unit whose ExecStart can't be parsed] → setup reports a warning, removes the unit, and the Service gets a new VIP on its next apply (its DNS entry is rewritten then).
- [CLI and skatelet versions must match] → as with every gateway/protocol change here: upgrade nodes with the same CLI build, no fallback.

## Migration Plan

1. Build CLI and skatelet from the same commit.
2. `skate upgrade node <name>` per node: installs skatelet, setup installs the shared timer and migrates legacy units (D5).
3. Verify: `systemctl list-units 'skate-ipvsmon*'` shows only the shared timer; existing Services still answer on their old VIPs.
4. Rollback: reinstall the previous skatelet and re-apply the Services; the old version reinstalls its per-Service units (with new VIPs).
