# Proposal

## Why

`skate ui` can show everything in a cluster but can't change anything, so the common
fixes still mean switching to a terminal: draining a node for maintenance, restarting a
stuck Deployment, running a CronJob by hand, removing something. This is the plan's
everyday actions phase, without apply, which gets its own change because its preview is
the hard part.

## What Changes

- **Actions:**
  - Nodes tab: **Cordon** or **Uncordon** on each node.
  - Deployment and DaemonSet pages: **Restart** (rollout restart).
  - CronJob pages: **Run now**, which starts a job from it.
  - Deployment, DaemonSet, CronJob, Service, Ingress, ConfigMap and PVC pages:
    **Delete**. Pods, Secrets and nodes can't be deleted from the UI.
- **Graded confirmation:** every action shows a confirm step naming the object and the
  cluster. Delete also makes you type the object's name, and the server checks it.
- **Safety:**
  - Each action runs against the cluster the page showed. If the UI switched cluster
    since, the action is refused.
  - One action runs at a time.
  - Leaving the page doesn't cancel an action that has started.
  - Actions are `POST`s under the existing token and same-origin checks.
- **Feedback:** the page shows the outcome (done, or the error per node), and the UI
  refreshes at once so the effect shows without waiting for the next tick.
- Not in this change: apply, and admin actions.

## Capabilities

### New Capabilities

(none)

### Modified Capabilities

- `web-ui` (introduced by `add-web-ui-shell`, not yet archived): the UI can now change the
  cluster, through the four actions above.

## Impact

- Client: `ui.rs` (action routes and runner), `ui/views.rs`, templates, `ui/ts/ui.ts`,
  `ui/css/skate.css`, README.
- Uses the `api` action functions from `web-ui-api-actions`. No new dependencies. No
  change to the skatelet or the nodes.
- Stacked on `web-ui-api-actions`.
