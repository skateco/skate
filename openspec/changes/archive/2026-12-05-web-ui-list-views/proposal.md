# Proposal

## Why

`skate ui` shows only nodes. A developer opening it to see what's running, or what's
broken, still has to switch to `skate get` for every other kind. The `api` summaries
from `web-ui-api-groundwork` now cover every kind `skate get` lists, so the UI can show
them, and keep them current without each tab polling on its own clock.

## What Changes

- The page gets tabs: **Nodes** (as today), **Workloads** (Deployments, DaemonSets,
  CronJobs and pods), **Networking** (Services and Ingresses), **Storage** (PVCs) and
  **Config** (ConfigMaps, and Secrets by name and key, never values).
- A namespace filter in the header applies to every tab. The tab and namespace are in the
  URL, so a view can be reloaded or bookmarked.
- The snapshot keeps the whole refreshed cluster state, not just node summaries, and every
  tab renders from it through the `api` list functions.
- The server pushes a `snapshot` event over server-sent events (`/events`) after each
  refresh, and the visible tab re-fetches its fragment on it, instead of polling every
  5 seconds. Each tab shows the time of its snapshot. A "not live" indicator needs a few
  lines of client script, so it comes with live logs and TypeScript.
- `htmx-ext-sse` joins htmx as an npm dependency, copied into the binary at build time the
  same way. No TypeScript yet: the build step for it arrives with live logs, the first
  change with hand-written client code.
- JSON for each tab at `/api/<kind>` (for example `/api/pods?namespace=web`), alongside
  the existing `/api/nodes`.
- Not in this change: detail views, logs, the cluster switcher (the next two changes in
  the stack), and any action.

## Capabilities

### New Capabilities

(none)

### Modified Capabilities

- `web-ui` (introduced by `add-web-ui-shell`, not yet archived): adds requirements for the
  resource tabs, the namespace filter, pushed updates over SSE and the per-kind JSON.

## Impact

- Client: `ui.rs` (snapshot, routes, SSE), `ui/templates/` (page shell with tabs, a
  fragment per tab), `ui/css/skate.css`, `package.json` and `build.rs` (the SSE
  extension).
- Dependencies: `htmx-ext-sse` from npm. On the Rust side, axum's built-in SSE support;
  nothing new.
- No change to the CLI, the skatelet, the gateway protocol or the nodes.
- Stacked on PR #342 (`web-ui-api-describe-logs`).
