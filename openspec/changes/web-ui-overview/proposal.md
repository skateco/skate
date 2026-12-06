# Proposal

## Why

The UI has no single place to see whether a cluster is healthy. Headlamp opens on an overview, with usage gauges, counts and recent problems. Skate already collects enough for this on every refresh, but only shows it per node or per kind.

## What Changes

- **Overview at `/`.** `/` becomes an overview page, listed first in the sidebar's Cluster group. Until now `/` redirected to Nodes (`web-ui-layout`).
- **Usage gauges.** Gauges for CPU, memory and root disk, summed across the reachable nodes from each node's system info.
- **Counts.**
  - Nodes: ready out of total, plus how many are cordoned or unreachable.
  - Pods: by status.
  - Workloads: Deployments, DaemonSets and CronJobs.
- **"Needs attention" list.** It stands in for events, which skate doesn't have. It lists nodes that are unhealthy or unreachable, the latest refresh error, and pods that have failed or exited. Each item links to its detail page.
- **Updates.** The overview updates live from the same snapshot events as the other pages.
- **Out of scope:**
  - Usage history and sparklines, because the UI keeps only the latest snapshot.
  - Kubernetes-style events.
  - New data collected from the nodes.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `web-ui`: adds the overview page and changes what `/` shows.

## Impact

- **`src/ui.rs` and `src/ui/views.rs`:** an overview view model built from `ClusterState`, the `/` route, and a fragment for the overview.
- **Templates:** a new overview template.
- **SCSS:** new `components/_gauge.scss` and `_card.scss` partials.
- **JSON:** an `/api/overview` JSON endpoint, to match the other pages.
- **Depends on `web-ui-layout`.**
