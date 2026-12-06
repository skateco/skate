# Proposal

## Why

The UI has no single place to see whether a cluster is healthy. Headlamp opens on an overview, with usage gauges, counts and recent problems. Skate already collects enough for this on every refresh, but only shows it per node or per kind.

## What Changes

- **Overview at `/`.** `/` becomes an overview page, listed first in the sidebar's Cluster group. Until now `/` redirected to Nodes (`web-ui-layout`). `/?tab=` URLs still redirect to their kind page.
- **Usage gauges.** Gauges for CPU, memory and root disk, summed across the nodes that reported their system info on the latest refresh.
- **Counts.**
  - Nodes: healthy out of total, plus how many are cordoned or unhealthy.
  - Pods: by status.
  - Workloads: Deployments, DaemonSets and CronJobs.
- **"Needs attention" list.** It stands in for events, which skate doesn't have. It lists unhealthy nodes, the latest refresh error and nodes that didn't connect, and pods that have failed, are degraded, or have stopped outside a CronJob. Each item links to its page.
- **Namespace.** Pod and workload counts, and the pods in the list, follow the namespace filter. Nodes and usage are cluster-wide.
- **Updates.** The overview updates live from the same snapshot events as the other pages.
- **JSON.** The overview's figures are served at `/api/overview`, like the kind pages.
- **Out of scope:**
  - Usage history and sparklines, because the UI keeps only the latest snapshot.
  - Kubernetes-style events.
  - New data collected from the nodes.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `web-ui`: adds the overview page and its JSON, changes what `/` shows, and adds Overview to the sidebar.

## Impact

- **`src/api/`:** a new `overview` module that computes the figures from `ClusterState`.
- **`src/ui.rs` and `src/ui/views.rs`:** an `Overview` list page at `/`, its fragment, and `/api/overview`.
- **Templates:** a new `overview.hbs`.
- **SCSS:** new `components/_overview.scss`, `_gauge.scss`, `_stat.scss` and `_attention.scss` partials.
- **Depends on `web-ui-layout`**, which has merged.
