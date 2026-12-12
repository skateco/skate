# Design

## D1: Diverged copies come from the catalogue

The overview walks `ClusterState::quiet_catalogue` over every kind and lists each object with any conflict, `Diverged` or `LesserVersion`, sorted by namespace, kind and name, and filtered by the namespace picker like pods are. `quiet_catalogue` is `catalogue` without its `eprintln!` warnings, since the overview renders on every refresh and page load. The detail page's manifest lookup uses it too.

## D2: Unpinned nodes come from the config the UI loaded

`poll_once` records the shown cluster's nodes with no `host_key` in the snapshot on every refresh, failed ones included. The UI loads its config once, and SSH checks keys against that copy, so the warning matches what the UI actually does until it is restarted. The item says to restart `skate ui` after pinning.

## D3: Order

Refresh error, nodes that didn't connect, unhealthy nodes, diverged copies, unpinned keys, then pods. The 50-item limit is unchanged.

## D4: Lost lease

`run_object` checks the lease right before each write (restart, drain, run now, delete) and hands the watch to the scheduler for restart and drain, which then stop between operations as `skate apply` does. `api::restart` takes an optional `LeaseWatch`; `skate rollout restart` passes its lease's watch.
