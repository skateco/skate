# Design

## Context

- `skate get <kind>` reads `ClusterState::catalogue`, the manifests each node stores, and prints `ObjectListItem.manifest` as the user-facing YAML. Those manifests have been through `SupportedResources::fixup` (`src/supported_resources.rs`) and the scheduler. Fixup adds `skate.io/name`, `skate.io/namespace` and per-workload labels, plus the `io.skate` annotation. It renames Secrets to `<name>.<ns>`, qualifies Secret refs in pod specs to `<name>.<ns>`, forwards the namespace and name into pod templates, and forces StorageClasses into namespace `skate`. The scheduler adds `metadata.generation`, the `skate.io/hash` label and, on PVCs, state annotations: `skate.io/home-node`, `skate.io/uid-base`, `skate.io/uid-owner` and others.
- `fixup` is documented as not idempotent: applying stored output qualifies the Secret refs twice.
- `calc_k8s_resource_hash` ignores `skate.io/hash` and `generation`. Re-applying a manifest equal to the user's original therefore gives the same hash, and the scheduler plans no change.
- The PVC scheduler carries `uid-base`, `uid-owner` and `home-node` over from the existing record. A PVC applied without them keeps its state on the same cluster, and gets fresh state on a new cluster.
- `matches_ns_name` hides the `skate` namespace when neither a namespace nor a name is given. StorageClasses and ClusterIssuers live there.
- With no `-n`, `skate get` already lists every namespace except `skate`.
- `read_manifests` (`src/apply.rs`) reads multi-document YAML, but rejects a `kind: List`.
- `get secret --show-values` already reads Secrets over the admin path with `Refresh::refreshed_state_with_secret_values`.

## Goals / Non-Goals

**Goals:**
- One `unfixup` that is the inverse of `fixup` for every stored kind, covered by round-trip tests.
- One refresh per `get all`. With `--show-values`, a single admin connection supplies every kind.

**Non-Goals:**
- Exporting Pods (a bare pod's manifest is rebuilt from podman and is not faithful), Nodes, Namespaces (`apply` of a Namespace is still `todo!()`), or skate's built-in StorageClasses.
- Exporting volume data. Only the PVC objects are exported.
- `-o name` for `get all`. It prints the same per-kind tables as the default output.

## Decisions

### D1: `SupportedResources::unfixup`, next to `fixup`
Put the inverse beside the code it inverts, so a change to one shows up next to the other. It takes the stored resource and returns the one the user applied:
- Secret refs (`env[].valueFrom.secretKeyRef`, `envFrom[].secretRef`, `volumes[].secret.secretName`, in containers and initContainers): remove a trailing `.<ns>`, where `ns` is the resource's namespace. Strip it only when the name ends with it, so an unqualified ref (an old record) is left as is. Secret `metadata.name` gets the same treatment.
- Metadata on the object and on its pod template: remove every label and annotation whose key starts with `skate.io/`, the `io.skate` annotation, and `generation`. Remove a `labels`/`annotations` map that ends up empty.
- Pod templates: remove `metadata.namespace`. Remove `metadata.name` when it equals the workload's name, because fixup fills it in exactly then. If the user set the template name to that same value, dropping it changes nothing on re-apply.
- StorageClass: remove `metadata.namespace`.
- ClusterIssuer: keep the namespace. The user has to set it to `skate`.

*Alternative:* store the user's original manifest next to the fixed-up one on each node. Rejected: it changes the node store and skatelet protocol, and records that already exist would still need this inverse.

### D2: Cleanup behind `--neat`
`--neat` is a flag on `GetObjectArgs`, so every `get` subcommand and `get all` accept it. Only when it is set do the manifest-producing listers (Deployment, DaemonSet, CronJob, Service, Ingress, Secret, PVC) and `get all` run each manifest through one `export_manifest(&Value) -> Value`. Without it, the stored manifest prints unchanged, as before this change. The flag has no effect on Pods, Nodes or table output. It parses the value into `SupportedResources`, runs `unfixup` and serializes the result. If parsing fails, the manifest prints unchanged and a warning goes to stderr. With `--neat`, `get deployment -o yaml` and `get all` agree, and either output can be applied. The table columns still read the stored manifest, so status columns are unchanged.

*Alternative:* clean by default. Rejected: it changed the existing `get -o yaml` output, which scripts and debugging rely on to see the stored record (hash, generation, qualified names). `get all` follows the same rule, so one flag means the same thing everywhere. The cost is that the backup command needs `--neat`, so D6 hints at it.

With `--neat`, every `skate.io/` key is stripped, not a fixed list of the keys skate adds today: the prefix is reserved for skate, and a fixed list would leak any bookkeeping key added later (a leaked `skate.io/home-node` would pin a restored PVC to a node that may not exist).

### D3: `get all` assembles typed sections
`GetCommands::All(GetAllArgs)`, where `GetAllArgs` flattens `GetObjectArgs` and adds `--show-values`. The command refreshes state once: through `refreshed_state_with_secret_values` with `SecretValues::Include` on the admin path when `--show-values` is set, otherwise through the deploy path. It then runs the existing listers in the dependency order the spec gives. Output:
- table (default or `-o name`): one titled table per non-empty kind;
- `-o yaml`: every cleaned manifest, joined as YAML documents with `---`;
- `-o json`: one `{"apiVersion":"v1","kind":"List","items":[...]}`.

Skip implicit PVCs (label `skate.io/implicit=true`). Applying the workload that uses one recreates it, and exporting it would turn it into an explicit PVC on restore. A positional name is rejected for `get all`.

### D4: `-A/--all-namespaces` on `GetObjectArgs`
Clap marks the flag `conflicts_with = "namespace"`. Namespace-scoped kinds already get the "all but `skate`" behavior from an empty namespace, so `-A` is mostly kubectl-familiar sugar. The exception is the cluster-scoped kinds: StorageClass and ClusterIssuer are listed by querying the catalogue with namespace `skate`. `get all` does this whenever `-n` is absent.

### D5: `read_manifests` expands `kind: List`
When a document has `kind: List` and an `items` sequence, each item is pushed through `SupportedResources::try_from`. Nested Lists are not supported. Apply then accepts both output shapes. Expansion is only parsing: a List, a `---` stream and several `-f` files all become the same flat `Vec<SupportedResources>`, and D7 orders that list.

### D7: The scheduler orders by kind
`DefaultScheduler::schedule` already stable-sorts StorageClass (0) before PVC (1) before everything else (2). Admission checks only the form of a Secret reference, not whether the Secret exists, so a workload scheduled before its Secret can fail when podman creates its pods. Replace the three-bucket key with one rank function, `SupportedResources::apply_rank`. It ranks StorageClass, then PersistentVolumeClaim, Secret, ClusterIssuer, Service, then the workloads (Pod, Deployment, DaemonSet, CronJob), then Ingress, then Namespace last. The sort stays stable, so input order holds within a kind. `get all` emits documents in the same rank order, so the export reads in the order it applies, but correctness does not depend on that.

*Alternative:* rely on the export's document order. Rejected: it protects only `get all` output, not hand-written files, several `-f` files, or a single-kind List.

### D6: Warn on redacted exports
When `get all -o yaml|json` runs without `--show-values` and prints at least one Secret, a line goes to stderr: `warning: Secret values are redacted; re-run with --show-values for an export you can apply`. When `get all -o yaml|json` runs without `--neat`, another stderr line says the output is the stored record and to add `--neat` for manifests apply accepts. stdout stays clean, so redirecting it to a file is safe.

## Risks / Trade-offs

- [`fixup` gains a field and `unfixup` does not] → A property-style test runs a fixture of each kind through `unfixup(fixup(x)) == x`, and checks that `fixup(unfixup(stored))` has the same hash as `stored`.
- [A Secret whose real name ends in `.<ns>`] → Not possible: `validate_resource_names` checks the `skate.io/name` label (the original name) as a DNS-1123 label, which allows no dots. The suffix is always skate's, and `unfixup` can take the Secret's name from that label.
- [Redacted Secrets applied by mistake would overwrite real values with `<redacted>`] → Already handled: `DefaultScheduler::plan_secret` refuses any Secret holding a `<redacted>` value, so applying a redacted export fails on those Secrets and applies the rest. The warning in D6 says so up front.
- [Removing hash/generation from `get -o yaml` breaks someone's script] → Low risk: those are internal fields. Mentioned in the README change.
- [An export taken while records conflict across nodes] → `catalogue` already picks the newest generation, and the export uses the same pick.

## Migration Plan

No data migration. This only changes the CLI. Rolling back restores the old `get -o yaml` output.
