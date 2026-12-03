# Proposal

## Why

ConfigMap is in nearly every real application's manifests, and in most Helm charts. Skate's
pitch is "deploy the manifests from your day job", but `skate apply` rejects `kind:
ConfigMap`, and a pod that references one through `envFrom.configMapRef`,
`valueFrom.configMapKeyRef` or a `configMap` volume is admitted but fails when podman can't
find it. Users have to rewrite their config as Secrets or bake it into images.

## What Changes

- `skate apply` accepts `v1/ConfigMap` and replicates it to every schedulable node, as it
  does Secrets. It's applied before workloads in the same apply.
- Each skatelet stores ConfigMaps in its resource database. When it plays a pod (a directly
  applied Pod, a Deployment or DaemonSet pod, or a CronJob run), it gives podman every
  ConfigMap the pod references from the pod's own namespace (`podman kube play
  --configmap`). A pod can only read ConfigMaps in its own namespace.
- A pod that references a ConfigMap missing from its node, without `optional: true`, fails
  to play with an error naming the ConfigMap and namespace.
- `skate get configmap(s)|cm [name] [-n ns] [-o yaml|json] [--neat]`,
  `skate delete configmap <name> -n <ns>`, `skate describe configmap`, and ConfigMaps in
  `skate get all` exports and `skate delete namespace`.
- `skate create node` copies existing ConfigMaps to the new node, and
  `skate cluster reschedule` re-applies them.
- As in Kubernetes, changing a ConfigMap doesn't restart the pods that use it. They see the
  new values the next time they're created (for example after `skate rollout restart`).

## Capabilities

### New Capabilities

- `configmaps`: storing ConfigMaps on the cluster, making them available to pods in the same
  namespace, and listing, exporting, deleting and propagating them.

### Modified Capabilities

(none)

## Impact

- Client: `supported_resources.rs` (parse, fixup, export, apply rank), `scheduler.rs`
  (plan for every node), `get.rs`, `get/all.rs`, a new `get/configmap.rs`, `delete.rs`,
  `describe.rs`, `create/node.rs` (propagation), `cluster.rs` (reschedule).
- Skatelet: a new `controllers/configmap.rs`, `skatelet/apply.rs`, `skatelet/delete.rs`,
  the gateway's resource handling, `util::apply_play` and the CronJob play path (resolving
  `--configmap` files), and a `ResourceType::ConfigMap` row type. No schema migration,
  because `resource_type` is a text column.
- Admission: ConfigMap refs stay unqualified, and isolation comes from the skatelet only
  resolving ConfigMaps in the pod's namespace.
- Docs: README "You can deploy" list.
