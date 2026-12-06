# Design

## Context

- `web-ui-layout` gave each kind a page under a sidebar. `Listing` (in `views.rs`) names each list page, its group and its paths, and `/` redirects to `/cluster/nodes`.
- Each refresh stores a `Snapshot`: the `ClusterState`, its time, the refresh error and the nodes that didn't connect. Pages re-fetch their fragment on each `sse:snapshot` and morph it in.
- `api::node_summaries` already gives each node's status, cordon state, CPU percent and count, memory and root disk. `api::pods` gives each pod's status and node, and `api::deployments`, `daemonsets` and `cronjobs` list the workloads.
- Podman pod statuses are Created, Running, Stopped, Exited, Dead, Degraded and Error. CronJob pods normally end as Exited.

## Goals / Non-Goals

**Goals:**
- One page that answers "is the cluster healthy?", built only from the snapshot that exists.
- The same live update, namespace filter and JSON as the kind pages.
- Works without JavaScript, apart from the live update.

**Non-Goals:**
- Usage history, sparklines or charts over time.
- Events, alerts or notifications.
- Collecting anything new from the nodes.

## Decisions

### D1. The overview is a `Listing`

- `Listing::Overview` is first in `Listing::ALL`, in `Group::Cluster`, so the sidebar gets its link and current marking with no new code.
- Its `path()` is `/`, and `url(ns)` is `/?namespace=ns`. Its fragment is `/fragments/overview`.
- `root` renders the overview instead of redirecting. `/?tab=` still gets its 308.
- `Listing::parse` doesn't accept `/cluster/overview`, so the overview has one URL.
- **Alternative considered:** a separate route outside `Listing`. It would need its own sidebar link and current-page logic.

### D2. Figures are computed in `api::overview`

- A new `src/api/overview.rs` holds `Overview` and `overview(state, filter, refresh)`, where `refresh` carries the snapshot's error and connect errors. It's `Serialize`, and `/api/overview` returns it, with the snapshot's cluster and time as the other JSON does.
- **Usage**, from `node_summaries`, over nodes with figures:
  - CPU: the mean of each node's percent weighted by its CPU count, and the total CPU count.
  - Memory: used and total MiB, summed.
  - Disk: used (total minus available) and total MiB, summed.
  - `reporting` and `total` node counts.
- **Nodes:** total, healthy (status `Healthy`), unhealthy (any other status) and cordoned.
- **Pods:** total and a count per status, in a fixed order (Running, Created, Degraded, Error, Dead, Stopped, Exited), skipping zeros. Filtered by namespace.
- **Workloads:** Deployment, DaemonSet and CronJob counts, filtered by namespace.
- **Needs attention**, in this order:
  - the refresh error, if any
  - the nodes that didn't connect, if any
  - each unhealthy node with its message, linking to the Nodes page
  - each pod with status Error, Dead or Degraded, or Exited or Stopped without a CronJob label, linking to its detail page
  - It's capped at 50 items, with the number left out.
- The UI's view model in `views.rs` turns these into strings, percentages and tones, so the template stays logic-free and the JSON keeps raw numbers.

### D3. Gauges

- Each gauge is a `<meter>` inside `.gauge`, with a text line such as "4.0 of 16.0 GiB · 2 of 2 nodes". The meter gives the value to screen readers and shows a bar with no CSS.
- Its tone is decided in Rust: `good` under 70%, `warn` from 70% and `bad` from 90%. It's set as `data-tone` on `.gauge`, which the SCSS reads, as state goes in attributes (layout D4).
- `_gauge.scss` resets the meter's appearance and styles its bar pseudo-elements. These are vendor-prefixed, so that partial disables `selector-no-vendor-prefix` for those selectors only.
- **Alternative considered:** a `<div>` with an inline `style="--value: 42%"`. It needs inline styles and has no meaning without CSS.

### D4. Layout of the page

- A responsive grid of cards: the three gauges in a row, then Nodes, Pods and Workloads as stat cards, then Needs attention across the full width. Cards stack below the `md` breakpoint.
- New partials, one block each, following the layout change's D4 rules: `components/_overview.scss` (the grid), `_gauge.scss`, `_stat.scss` and `_attention.scss`. New tokens: the `display` font size and the `meter` and `gauge` sizes.
- The overview has no actions.

## Risks / Trade-offs

- **[Weighted CPU hides a hot node.]** → The Nodes page still shows each node; the overview links there.
- **[Exited pods of non-CronJob workloads may be expected.]** → They're rare in skate, where Deployments restart; listing them is the safer default.
- **[`<meter>` styling differs between engines.]** → The fallback is the browser's own bar, which still reads correctly.

## Migration Plan

A single PR stacked on the archive of `web-ui-layout`. Bookmarks of `/` now land on the overview instead of Nodes. Rolling back means reverting it.
