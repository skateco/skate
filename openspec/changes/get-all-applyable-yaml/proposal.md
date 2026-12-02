# Proposal

## Why

There is no way to dump a cluster's resources so they can be re-applied, for a backup, a migration to a new cluster, or a git snapshot. `skate get <kind> -o yaml` prints the manifests skate *stored*, not the ones the user applied. `skate apply` rewrote them: Secret refs in `env`, `envFrom` and `secret` volumes became `<name>.<ns>`, Secrets were renamed to `<name>.<ns>`, and skate labels, annotations, hashes and generations were added. Re-applying that output qualifies the refs a second time (`db.web.web`), and the admission check then rejects or misroutes them. The output is also a `kind: List` document, which `skate apply` cannot read.

## What Changes

- New `skate get all` subcommand. It lists every user resource kind skate stores: Deployment, DaemonSet, CronJob, Service, Ingress, Secret, PersistentVolumeClaim, StorageClass and ClusterIssuer.
- New `-A` / `--all-namespaces` flag on `skate get`. It lists every user namespace. Skate's internal resources in the `skate` namespace stay hidden, except the cluster-scoped kinds a user applies (StorageClass, ClusterIssuer).
- With `-o yaml`, `get all` prints a multi-document YAML stream (`---`-separated).
- New `--neat` flag on `skate get`. With it, manifests are cleaned of what `apply` added, and each document can be applied with `skate apply -f`. Without it, `-o yaml|json` prints the stored record as before, and `get all` hints at `--neat` on stderr. Cleaned manifests: Secret refs lose the `.<ns>` suffix, Secret names lose the `.<ns>` suffix, and skate's labels and annotations, `metadata.generation`, and the forwarded pod-template namespace and name are removed. The forced `skate` namespace on StorageClasses is removed too. Applying the export and then exporting again gives the same output.
- Secrets are redacted by default. `get all --show-values` reads them over the admin credential, which asks for sudo, as `get secret --show-values` already does. Without it, the export prints a warning to stderr that the Secrets hold placeholder values.
- `skate apply` also accepts a `kind: List` document and applies each item. `skate get <kind> -o yaml --neat` output can then be applied as well.
- `skate apply` schedules resources by kind dependency (StorageClass, PVC, Secret, ClusterIssuer, Service, workloads, Ingress), whatever the input order. Today only StorageClasses and PVCs are ordered, so a Deployment that comes before its Secret can fail to start.
- Pods and Nodes are not exported: Pods belong to their workloads, and bare pods are not stored as manifests.

## Capabilities

### New Capabilities

- `resource-export`: Exporting cluster resources as YAML that `skate apply` accepts again (the `get all` selection, all-namespaces scope, how manifests are cleaned of apply-time changes, Secret value handling, and List input to apply).

### Modified Capabilities

None.

## Impact

- `src/get.rs`: new `All` subcommand, `-A` flag on `GetObjectArgs`, multi-document YAML output.
- `src/supported_resources.rs`: new `unfixup` (the inverse of `fixup`), unit-tested to round-trip with `fixup`.
- `src/get/lister.rs` / `ClusterState::catalogue`: an all-namespaces mode that keeps cluster-scoped kinds stored in `skate`.
- `src/apply.rs`: `read_manifests` expands `kind: List`.
- `src/scheduler.rs`: the sort in `DefaultScheduler::schedule` uses one kind rank.
- README: documents `get all -A -o yaml` and `--show-values`.
- No change to the node protocol or stored data.
