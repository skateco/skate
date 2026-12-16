# Design

## Context

Secrets are the closest existing resource. The client rewrites a pod's Secret refs to
`<name>.<ns>`. The scheduler (`plan_secret`) sends each Secret to every schedulable node.
The skatelet stores it in podman's secret store with `podman kube play`, and admission
(`admission/secrets.rs`) rejects any ref that isn't `<label>.<pod ns>`, because podman
resolves Secret refs against the whole node store.

ConfigMaps have no node-wide podman store. `podman kube play` resolves `configMapRef`,
`configMapKeyRef` and `configMap` volumes only from ConfigMaps passed with `--configmap
<file>` (or included in the played YAML). Pods are played in two places:
`util::apply_play_with_subuid` (Pods, Deployment and DaemonSet pods) and
`CronjobController`'s run path (`skatelet create job`, started by a systemd timer).
Admission already allows the ConfigMap fields and leaves their names unchecked.

## Goals / Non-Goals

**Goals:**
- Real manifests that use ConfigMaps run unmodified.
- One place that resolves a pod's ConfigMaps, used by both play paths.

**Non-Goals:**
- Updating pods live when a ConfigMap changes, for mounted files or env.
- `immutable`, `binaryData`, and ConfigMaps larger than the 1 MiB Kubernetes limit.
- Cross-namespace references.

## Decisions

### D1: Store ConfigMaps in the skatelet resource DB, not podman

The skatelet upserts each ConfigMap as a `ResourceType::ConfigMap` row (name and namespace
unqualified, with a manifest and a `skate.io/hash`). `system info` already reports DB rows,
so `get`, `refresh`, the scheduler's catalogue, `delete namespace`, node propagation and
export pick it up without a podman query. This needs no migration, because `resource_type`
is a varchar.

Alternative: on-disk YAML under `/var/lib/skate/configmaps/`. Rejected: a second source of
truth that `system info`, namespace delete and export would each have to learn.

### D2: Resolve refs at play time with `--configmap`, from the pod's namespace only

A new helper, `configmap_args(db, pod, ns)`, does the following:
1. Collects every ConfigMap name the pod references (containers and initContainers:
   `envFrom.configMapRef` and `env.valueFrom.configMapKeyRef`; plus `volumes.configMap`),
   with whether each ref is optional.
2. Looks each one up as `(ConfigMap, name, ns)`. If a required one is missing, it returns
   `configmap "<name>" not found in namespace "<ns>"`. Missing optional ones are skipped.
3. Writes each ConfigMap found to a temp file, with `metadata.name` set to the unqualified
   name, and returns `--configmap <file>` arguments. The files go in a fresh 0700 temp
   directory, which is removed after the play whether it succeeds or fails. Temp files were
   chosen over `/dev/fd` pipes, because `ShellExec` passes only args and stdin, and over
   adding the ConfigMaps to the played YAML, which would change the manifest that gets
   hashed and exported.

Both `apply_play_with_subuid` and the CronJob run path call it. Isolation is structural,
because only the pod's own namespace is ever looked up. That makes ref rewriting and an
admission rule unnecessary.

Alternatives:
- Qualify refs to `<name>.<ns>` like Secrets. Rejected: it adds fixup, un-qualify
  (`--neat`) and admission code for no isolation gain, since podman doesn't share
  ConfigMaps across plays.
- Append the ConfigMap documents to the played YAML. Possible, but `--configmap` keeps the
  pod manifest (which gets hashed, stored and exported) untouched.

Since `apply_play` currently takes only an execer, the play paths need DB access. The
controllers that call it already have `deps.get_db()` (Deployment, DaemonSet, CronJob), and
the PodController gains a DB handle.

### D3: Scheduling mirrors Secrets

`plan_configmap` copies `plan_secret`, without the redaction check: Create, Clobber or
Unchanged per schedulable node by hash, and Delete on unschedulable nodes. `apply_rank`
puts ConfigMap with Secret, before workloads. The `create/node.rs` static propagation and
`cluster.rs` reschedule add `ResourceType::ConfigMap`. ConfigMaps go through the deploy
gateway like Services, since they hold no secret values.

### D4: Changing a ConfigMap doesn't touch pods

This matches Kubernetes for env, and is simpler than its eventual-consistency volume
updates. The pod hash doesn't include ConfigMap content, so re-applying a Deployment after
a ConfigMap change is a no-op. Users run `skate rollout restart`. This is documented in
the README.

### D5: `binaryData` is rejected at apply

Whether podman supports `binaryData` through `--configmap` isn't verified. It's rejected
with a clear error so that it can't fail silently. It can be lifted later if podman handles
it.

## Risks / Trade-offs

- [The `configMap` volume ends up as a podman volume that outlives the pod, or gets stale
  content on replay] → The e2e checks that a `skate rollout restart` after an update shows
  the new file contents. If podman caches the volume, the skatelet removes it before the
  play.
- [A pod restarted by podman (`podman-restart.service` on reboot) keeps the env and files
  from creation time] → This is acceptable, and matches D4.
- [Large ConfigMaps go through ssh/stdin per node] → The same as Secrets. The 1 MiB
  Kubernetes limit is enforced at apply.
- [A required ConfigMap is missing when it's applied in a separate, later `skate apply`]
  → The pod fails with a clear error, and re-applying works. The same apply orders
  ConfigMaps first (D3).

## Migration Plan

This is additive. Nodes need the new skatelet (`skate upgrade node`) before ConfigMaps can
be applied. An old skatelet rejects the unknown kind, and the client surfaces that error.
