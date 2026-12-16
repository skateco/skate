# Proposal

## Why

Skate cannot run a `StatefulSet`. Clustered apps (databases, queues, consensus stores) need a stable name and a DNS record for each pod, so that each peer can find one specific peer. A Deployment gives each replica a stable name, but its DNS record is shared by all replicas. All replicas of a Deployment also share one PVC home node, so a Deployment cannot spread replicas with volumes over the nodes.

## What Changes

- `skate apply` accepts `apps/v1` `StatefulSet` manifests. `skate get statefulsets` (alias `sts`), `skate describe statefulset`, `skate delete statefulset`, `skate get all`, `skate rollout restart statefulset/<name>`, namespace deletion, drain and the web UI handle them.
- Each pod of StatefulSet `db` has a stable ordinal from `0` to `replicas - 1`. Its skate pod name is `sts-db-<ordinal>` and its hostname is `db-<ordinal>`. A recreated pod keeps its ordinal, name and hostname.
- Each pod gets its own DNS record `db-<ordinal>.db.<namespace>.pod.cluster.skate`. The name `db.<namespace>.pod.cluster.skate` returns all pods of the StatefulSet, as it does for a Deployment.
- `volumeClaimTemplates` make one PVC for each template and ordinal, named `<template>-db-<ordinal>`, as in Kubernetes. Each PVC has its own home node, so pod `db-1` stays with its own volume. Skate keeps these PVCs when the StatefulSet scales down or is deleted.
- With the default `podManagementPolicy: OrderedReady`, skate creates pods in ordinal order. It creates pod `n` only after pod `n-1` is ready. Scale-down removes pods from the highest ordinal down, one at a time. `podManagementPolicy: Parallel` turns the ordering off.
- `updateStrategy: RollingUpdate` (the default) replaces changed pods from the highest ordinal down. It waits for each pod to be ready before it replaces the next. `rollingUpdate.partition` keeps ordinals below the partition unchanged. `updateStrategy: OnDelete` creates missing or lost pods but does not replace changed ones that still run.
- `dns enable` waits until each container is healthy before a pod's DNS record resolves. Today a bug makes it enable the record at the first check. This also changes Deployment pods.
- **BREAKING**: the skatelet protocol gets a new resource kind, a container health field and a pod filter for info requests. Upgrade the CLI and all skatelets together.

Out of scope: headless Services (`clusterIP: None`), `persistentVolumeClaimRetentionPolicy` (skate always retains), `minReadySeconds`, `ordinals.start`, and spreading StatefulSet pods with `--rebalance`.

## Capabilities

### New Capabilities
- `statefulsets`: the StatefulSet kind: stable pod names and hostnames, per-pod DNS records, per-pod PVCs from `volumeClaimTemplates`, ordered pod management, and update strategies.

### Modified Capabilities
- `resource-export`: `skate get all` lists StatefulSets, and the apply order puts StatefulSets in the workload group.
- `node-drain`: drain reschedules StatefulSet pods, without the StatefulSet's ordering.
- `namespace-deletion`: deleting a namespace removes its StatefulSets.
- `web-ui`: the UI lists StatefulSets on their own page, shows their detail pages and logs, and offers restart and delete on them.

## Impact

- Resource kind plumbing: `src/supported_resources.rs`, `src/skatelet/database/resource.rs`, `src/skatelet/protocol.rs` (kind, `InfoScope` pod filter), `src/object_list_item.rs`, `src/util.rs` (`SkateLabels`), `src/validation.rs`, `src/admission/`, `src/test_helpers/objects.rs`.
- Planning and execution: `src/scheduler.rs` (new `plan_statefulset`, PVCs from templates, ordered execution with a readiness wait), `src/state/state.rs`.
- Skatelet: new `src/controllers/statefulset.rs`, `src/controllers/pod.rs`, `src/skatelet/apply.rs`, `src/skatelet/delete.rs`, `src/skatelet/gateway.rs` (template check, logs), `src/skatelet/services/dns.rs`, `src/skatelet/system/podman.rs` (container health, `PodParent`).
- CLI: `src/get/` (new `statefulset.rs`, `all.rs`, `pinned.rs`), `src/get.rs`, `src/describe.rs`, `src/delete.rs`, `src/logs.rs`, `src/rollout.rs`, `src/skate.rs`, `src/api/` (`drain.rs`, `workloads.rs`, `actions.rs`, `overview.rs`, `pod_source.rs`, `manifest.rs`), `src/ui/`.
- coredns: `manifests/coredns.yaml` and `src/create/node.rs`, only if task 2.4 finds that denials stay in the cache.
- Docs: `README.md`, `UPGRADING.md`, an example in `examples/`.
