# Design

## Context

See proposal.md for why. Today each `get` kind has a list item (`DeploymentListItem`,
`SecretListItem` and so on) that does two jobs at once: it is the table row (`Tabled`, with
display strings such as `"2/3"` and `"5m"`), and it serializes as the stored manifest for
`-o yaml|json` (`#[serde(flatten)] manifest`, with every other field skipped). Listers take
`GetObjectArgs`, the clap struct. `add-web-ui-shell` set the pattern for nodes:
`api::NodeSummary` holds typed values, and `NodeListItem` is built from it.

## Goals / Non-Goals

**Goals:**
- One typed list function per kind in `api` that the UI can call with only a
  `ClusterState` and a filter.
- `get` keeps the exact same output, proven by tests written before each kind moves.

**Non-Goals:**
- `describe`, `logs` and `get pod --neat` (the original-manifest export). These come in the
  next change.
- Reading secret values, which needs the admin path.
- A public crate API. `api` stays `pub(crate)` until something outside the crate uses it.

## Decisions

### D1. Summaries hold typed values; list items do the formatting

Each kind gets a summary (`PodSummary`, `DeploymentSummary` and so on) with raw values:
counts as numbers, `created_at` as a timestamp, and the node name as a string. The list item
is built from the summary and keeps all display formatting (`age()`, `"ready/total"`).
Alternative: have the UI use the list items directly. That was rejected because their
fields are preformatted strings and their serde form is the manifest, so the UI would have
to parse strings back into values.

### D2. Summaries carry the stored manifest

Each summary keeps the stored `manifest: serde_yaml::Value`, so `-o yaml|json` and
`--neat` keep working through the list item, and the UI can show YAML later. The summary's
own `Serialize` (used by UI JSON) gives the typed fields and leaves the manifest out. The
list item's serde form doesn't change.

### D3. A plain filter replaces `GetObjectArgs`

`api::Filter { namespace: Option<String>, name: Option<String> }`, with
`From<&GetObjectArgs>`. The matching rules move unchanged, including hiding the `skate`
namespace when no namespace or name is given, and `NameFilters` delegates to it. There is
no all-namespaces field: `get -A` already lists the same objects as giving no namespace.

### D4. `api` becomes a directory grouped by UI screen

`api/mod.rs` keeps the refresh functions. `api/nodes.rs`, `api/workloads.rs` (pods,
deployments, daemonsets, cronjobs), `api/network.rs` (services, ingresses),
`api/storage.rs` (PVCs) and `api/config.rs` (secrets, configmaps). Each UI screen in the
plan then reads from one file. Alternative: one file per kind. That was rejected as too
many small files for summaries of 10 to 30 lines.

### D5. Pin output first, then move one kind at a time

For each kind, a test first pins its current table (with a fixed `created_at`, or the AGE
column dropped) and its JSON. Then the kind moves onto its summary, and the same test must
still pass. `get all` gets the same treatment last, since it reuses every kind's list
item.

## Risks / Trade-offs

- [Pod rows come from both runtime info (`PodmanPodInfo`) and the stored manifest
  (`pod_source.rs`, about 500 lines), so this kind is the most likely to drift] → Move pods
  last of the workloads, with pinned tests for a running pod, a pod with no stored source
  and a cronjob pod.
- [AGE depends on the current time, so pinned tests could flake] → Build test objects with
  a fixed `created_at` and compare everything except AGE, or compute the expected AGE with
  the same `age()` call.
- [Each PR in the stack needs a rebase when the one below it changes] → Keep this change a
  refactor that touches no UI files, so rebases onto #339 stay mechanical.

## Migration Plan

None: this is internal, with no change in output or config.
