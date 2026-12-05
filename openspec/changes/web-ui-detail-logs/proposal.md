# Proposal

## Why

The list tabs show what's running, but the plan's goal is getting from "something is
broken" to the failing pod's logs in under a minute. In the UI today that still means
switching to `skate describe` and `skate logs`. The `api` describe and log stream from
`web-ui-api-describe-logs` make both possible in the browser.

## What Changes

- **Detail pages.** Each Deployment, DaemonSet, CronJob, pod, Service, Ingress, PVC and
  ConfigMap in a list links to a detail page showing:
  - its manifest as applied (`get -o yaml --neat`)
  - for workloads, the pods behind it and the node each runs on
  - for a PVC, the pods that mount it and its home node
  Secrets get no detail page: their list row already shows everything the UI may show.
- **Live logs.** Pod, Deployment, DaemonSet and CronJob detail pages get a Logs view that
  streams logs over server-sent events, like `skate logs -f`:
  - choose how many recent lines to start with
  - pause and resume following
  - see which node each line came from
  - download what's been received
  The stream closes when the page does.
- **TypeScript.** The log view is the first hand-written client code. It is written in
  TypeScript, compiled by `tsc` from npm during the build, and embedded in the binary like
  htmx. It is also where the deferred "not live" indicator lands: the page shows when its
  event stream drops, and clears that when it reconnects.
- **Refresh interval.** `--refresh-interval` defaults to 5 seconds instead of 15.
- **Limits.** The server caps the number of concurrent log streams, since each one holds
  SSH sessions to every node.
- Not in this change: the cluster switcher (the next change), actions, and copying YAML to
  the clipboard (an action in the plan's next phase).

## Capabilities

### New Capabilities

(none)

### Modified Capabilities

- `web-ui` (introduced by `add-web-ui-shell`, not yet archived): adds requirements for
  detail pages, live logs, the connection indicator and the 5-second default refresh.

## Impact

- Client:
  - `ui.rs` (detail and log routes, the log-stream limit)
  - `ui/views.rs`, plus new templates and `ui/ts/` sources
  - `build.rs` and `package.json` (the TypeScript build)
  - `hack/lima-build`, which needs to ship the built script to its VM
  - `api` (a workload's pods, and the neat manifest export moved from `get`)
  - `deps.rs` (`SshManager` becomes `Send`, so a log stream can run in its own task)
- Dependencies: `typescript` from npm, used at build time only. Building still needs
  Node.js and npm; the binary doesn't.
- No change to the CLI's output, the skatelet, the gateway protocol or the nodes.
- Stacked on PR #343 (`web-ui-list-views`).
