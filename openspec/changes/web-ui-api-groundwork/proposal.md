# Proposal

## Why

The web UI's read-only views need a typed list of every resource kind, but today only nodes
have one (`api::NodeSummary`, from `add-web-ui-shell`). The other `skate get` listers build
their rows from the clap argument struct and `tabled` display types, so the UI can't call
them without depending on CLI parsing and table formatting. This is the rest of the plan's
groundwork phase for `get`; `describe` and `logs` follow in their own change.

## What Changes

- The `api` module gains a typed summary and a list function for each resource kind
  `skate get` lists: pods, deployments, daemonsets, cronjobs, services, ingresses, PVCs,
  secrets and configmaps. Each takes the cluster state and a plain filter (namespace,
  name, all namespaces) instead of `GetObjectArgs`.
- Secret summaries carry names and keys only. Reading secret values stays on the CLI's
  admin path and is not part of `api`.
- Each `skate get <kind>` builds its rows from these summaries, one resource kind at a time.
  `skate get all` builds its sections from them too.
- No output changes: tables, `-o yaml` and `-o json` print exactly as before. Each kind
  gets a test that pins its current table and JSON before it moves.
- No UI changes. The UI starts using these lists in the read-only views change.

## Capabilities

### New Capabilities

(none)

### Modified Capabilities

(none). This is a refactor with no change in behaviour, so the change sets
`skip_specs: true`.

## Impact

- Client: `api.rs` (or an `api/` module split per resource kind), `get.rs`,
  `get/{pod,deployment,daemonset,cronjob,service,ingress,pvc,secret,configmap}.rs`,
  `get/all.rs` and `get/lister.rs`.
- No new dependencies. No change to the skatelet, the gateway protocol, the nodes or the UI.
- Stacked on PR #339 (`add-web-ui-shell`).
