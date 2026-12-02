# Tasks

## 1. Pinned ID region on nodes

- [x] 1.1 Add the cluster's pinned region (base and size) to the cluster config, chosen above every node's existing subuid/subgid entries when it's unset. Verify with unit tests on the choice using sample `/etc/subuid` contents from several nodes.
- [x] 1.2 Carry the region in the node spec, and have node setup (`skatelet/admin/setup.rs`) append `skate-pinned:<base>:<size>` to `/etc/subuid` and `/etc/subgid`, refusing on overlap. Verify with unit tests for append, already-present and overlap cases, and update node spec snapshot tests.

## 2. PVC and StorageClass resources

- [x] 2.1 Add `PersistentVolumeClaim` and `StorageClass` to `SupportedResources` and to the skatelet database resource types. Verify with parsing tests and a `ResourceType::from_str` test.
- [x] 2.2 Plan PVCs onto every node, like Secrets. The record holds class, home node, UID base and size. Verify with a scheduler test that a PVC produces one create per node and an unchanged result when re-applied.
- [x] 2.3 Resolve the class: `storageClassName`, otherwise the StorageClass annotated `is-default-class`, otherwise the built-in `skate-local`. Verify with unit tests for each case.
- [x] 2.4 Add `skate get pvc` and `skate describe pvc`, showing class, home node, UID base, size and implicit. Verify with lister tests, and document the commands in the README storage section.

## 3. Claims, naming and UID bases

- [x] 3.1 Plan an implicit PVC for each `claimName` with no PVC in the applied set or the state, labelled `skate.io/implicit`. Verify with a scheduler test applying a Deployment with only an inline claim.
- [x] 3.2 Allocate a UID base for a new PVC: the base of the PVCs a pod mounts it with, if they have one, otherwise the lowest 1024 block in the pinned region not used by any PVC record in the refreshed state. Refuse, naming both, when a pod mounts existing PVCs with different bases. Verify with unit tests covering gaps, a full region, records from several nodes, shared bases for new and existing PVCs in one pod, and the refusal.
- [x] 3.3 Rewrite `claimName` to `skate-<ns>_<claim>`, or `skate-<ns>_<claim>_<ordinal>` for Deployment replicas (`_` because no Kubernetes name contains it), and label the volume with `skate.io/uid-base`. Leave DaemonSet and CronJob claims bare. Verify with scheduler tests on the generated pod manifests.
- [x] 3.4 Play pods that mount a PVC with `--userns=auto:uidmapping=0:B:1024,gidmapping=0:B:1024`. Pods with host-identity grants keep `--userns=host`. Pods without volumes keep `--userns=auto`. The node refuses a UID base that isn't a block of its `skate-pinned` region. Verify with `util.rs` argument tests for all three cases and the refusals.

## 4. Placement

- [x] 4.1 In `plan_pod`, create a pod that uses a PVC with a home node on that node. The first pod is scored normally and sets the home node on the PVC record on every node. Verify with scheduler tests: edit-recreate stays on the home node, first use sets it.
- [x] 4.2 Fail the pod's operation, with an error naming the PVC and node, when the home node is cordoned or missing from the refreshed state, and create nothing elsewhere. Verify with scheduler tests for both cases, and check the error text.

## 5. Lifecycle

- [x] 5.1 Keep volumes when pods or Deployments are deleted or scaled down, and reuse them on scale-up. Verify with scheduler and delete tests.
- [x] 5.2 `skate delete pvc` removes the record on every node and the volume on its home node, and refuses while a pod mounts it. Namespace delete includes its PVCs. Verify with delete tests, and document it in the README.

## 6. Upgrading from v1.0

- [x] 6.1 Document in UPGRADING.md that v1.0 volume data isn't carried over, and how to restore it by hand: `podman volume export` the old volume, `podman volume import` it into `skate-<ns>_<claim>` on the PVC's home node, and shift ownership to the UID base `skate describe pvc` shows. Check the commands against the code; don't run them on a host.

## 7. Integration

- [x] 7.1 Add an e2e test: apply a pod with a PVC, write a file, start and stop other pods on the node, recreate the pod by editing it, and check it can append to the file. Verify with `cargo test --test e2e_test`.
- [x] 7.2 Add an e2e test that cordoning the home node makes the apply fail with the PVC-specific error. Verify with `cargo test --test e2e_test`.
