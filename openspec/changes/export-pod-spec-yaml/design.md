# Design

## Context

See proposal.md for the motivation and `specs/pod-export/spec.md` for the output contract. `PodLister` (`src/get/pod.rs`) serializes a `Pod` converted from `PodmanPodInfo`; that conversion fills metadata and container names but not container images or other spec fields. `PodmanPodInfo` reaches the CLI inside each node's `system_info`, so adding container configuration changes the skatelet-to-CLI payload. `get_pod` also disables `--neat` (`src/get.rs`). Each node's SQLite `resources` table is already sent in `system_info.resources` and indexed in the cluster state catalogue. It has a Pod resource type, but applying a standalone Pod does not write its manifest there. Deployment, DaemonSet, and CronJob controllers do persist their manifests, which contain Pod templates. Stored manifests are post-fixup: Secret references are qualified to `<name>.<ns>` and `skate.io/*` labels are added; `SupportedResources::unfixup` (#335) inverts this.

## Goals / Non-Goals

**Goals:**
- Generate the regular Pod view from runtime-observed data, filled out from the Pod's original source.
- Preserve and retrieve original standalone Pod manifests and resolve workload-created Pods to their stored template.
- Keep `--neat` output free of runtime and skate-generated fields and re-applyable by `skate apply`.

**Non-Goals:**
- Make the regular (non-neat) Pod output re-applyable.
- Change table output or other resource kinds' `--neat` behavior.
- Include Pods in `skate get all`.
- Report fields that are neither observable from the runtime nor declared in the original source.

## Decisions

- **One source resolver feeds both outputs.** Resolve a Pod's original source once:
  - A standalone Pod resolves to its stored Pod record.
  - A Pod with a `skate.io/deployment`, `skate.io/daemonset`, or `skate.io/cronjob` label resolves to that workload's stored manifest in the Pod's namespace, projected to a Pod: the template's metadata and spec, with `metadata.name` and `metadata.namespace` taken from the running Pod. Do not copy the full workload object as a Pod.
  - Apply `SupportedResources::unfixup` to the result so Secret references and metadata match what the user applied.
  - Read stored manifests from the cluster state catalogue, which already aggregates every node's `resources` table; no new read path is needed.
- **The source must be current, tracked by a template hash.** A workload's `metadata.generation` cannot be used: it bumps on every apply, even an unchanged one, and would also bump on replica-only changes that do not recreate Pods, while unchanged Pods are skipped and keep their labels. Instead, like Kubernetes' `pod-template-hash`:
  - When planning a Deployment, DaemonSet, or CronJob, compute the hash of its `spec.template` (for a CronJob, its job's Pod template) once, store it on the workload as a `skate.io/template-hash` annotation, and stamp the same value on each Pod it generates as a `skate.io/template-hash` label.
  - The Pod label is excluded from the Pod hash, like `skate.io/hash`, so adding it never restarts a Pod.
  - At read time, compare the Pod's label with the stored workload's annotation; nothing is rehashed. The source is current when they are equal. A missing label or annotation, or a mismatch (for example a Pod left over from a rollout), means the source is unavailable.
  - The value is derived from the template alone, so nothing is carried across applies and replica-only changes do not affect it. `unfixup` already strips `skate.io/*`, so `--neat` output does not include the annotation.
  - A standalone Pod's stored record is current when its `skate.io/hash` equals the running Pod's `skate.io/hash` label.
  - This avoids recomputing the full Pod hash from the template, which depends on claim binding, replica labels, and other cluster state.
- **The live view is runtime data merged over the source.** Extend `PodmanContainerInfo` to carry the inspected container configuration (image, command, args, env, mounts, ports, working directory where Podman reports them). Build the live Pod from that, then fill any field the runtime left empty from the current source. Runtime values win. Containers are matched by name; a container present in only one side is kept as is. With no current source, emit runtime data alone.
- **Wire compatibility with older skatelets.** New `PodmanContainerInfo` fields are optional with serde defaults, so a CLI reading an older skatelet's `system_info` parses it and shows that Pod from the source only. Keep the added configuration to the fields above so the `system_info` size grows by a bounded amount per container; every command that loads cluster state pays for it.
- **Persist directly applied Pod manifests in the existing resource store.** Upsert the Pod record on the node that runs it, on successful apply, using the existing Pod resource type and manifest column. Remove it on successful deletion so stale manifests are not returned. Because the records are stored like other resources, node add/remove rescheduling (`propagate_existing_resources`) now reschedules standalone Pods too (unchanged Pods are left alone; a Pod on a removed node is recreated elsewhere), and namespace deletion removes their records. This is intended.
- **`--neat` returns the current source only.** It never falls back to the live view; with no current source it reports that the original is unavailable.

Alternatives considered: keep the live and source representations strictly separate, which leaves the live view missing fields the runtime cannot report; use SQLite alone for both outputs, which cannot represent runtime changes; reconstruct both from Podman, which cannot recover the original declarations; or add a new persistence table, which duplicates the existing resource manifest store.

## Risks / Trade-offs

- [Podman inspection represents some fields differently from Kubernetes (for example env from Secrets resolved to values, or mounts as host paths)] → Map only fields with a faithful Kubernetes form. Leave the rest empty so the source fills them, and never place resolved Secret values in the live view.
- [Merged output can mix a runtime value with source values of a different shape] → Merge at field granularity within each container, and cover a container whose image differs from the source in tests.
- [Ownership labels, workload records, or hashes may be missing or stale] → Treat the source as unavailable: the live view shows runtime data only and `--neat` returns the unavailable error.
- [Adding the annotation changes each workload's `skate.io/hash` once, on its first apply after upgrade] → Pods are planned by their own hash, so this restarts nothing; cover it in tests along with unchanged re-apply, replica-only change, and template change.
- [Persisted standalone Pod records can outlive a crash during deletion] → Keep persistence updates on the successful apply/delete paths. The hash check keeps a leftover record from being returned for a different Pod.
- [Larger `system_info` payload] → Bound the inspected fields as above and measure payload size for a node with many containers.

## Migration Plan

No schema migration is required because the existing resource table supports Pod records. Workloads applied before this change have no `skate.io/template-hash` annotation until their next apply, and workload Pods created before this change have no `skate.io/template-hash` label. Because the label is excluded from the Pod hash, they are not restarted to add it: they show runtime data only and `--neat` reports the original unavailable until their template next changes and they are recreated. Standalone Pods applied before this change have no stored record: their live view shows runtime data only and `--neat` reports the original unavailable until they are reapplied. Nodes running an older skatelet show Pods from their source only until upgraded.
