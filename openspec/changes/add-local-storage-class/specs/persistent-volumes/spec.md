# Spec Delta

## Purpose

Lets workloads keep data in volumes that skate tracks, places on a node, and keeps writable across pod recreation, through PersistentVolumeClaim and StorageClass resources.

## ADDED Requirements

### Requirement: PersistentVolumeClaim and StorageClass resources
Skate SHALL accept `PersistentVolumeClaim` and `StorageClass` manifests in `skate apply`. It SHALL record each PVC on every reachable node, and SHALL show it in `skate get pvc` and `skate describe pvc` with its class, home node, UID base and requested size.

#### Scenario: Apply a PVC
- **WHEN** a user applies a PVC `db-data` in namespace `web` with no storage class
- **THEN** `skate get pvc -n web` lists `db-data` with class `skate-local` and no home node yet

#### Scenario: A PVC's class can't change
- **GIVEN** PVC `web/db-data` exists with class `skate-local`
- **WHEN** the user applies it again with `storageClassName: fast`
- **THEN** the apply fails for the PVC, naming both classes, and the record keeps class `skate-local`

#### Scenario: PVC record survives its home node being down
- **GIVEN** PVC `web/db-data` has home node `slop`
- **WHEN** `slop` is unreachable and the user runs `skate get pvc -n web`
- **THEN** `db-data` is listed with home node `slop`

### Requirement: Built-in default class skate-local
Skate SHALL provide a built-in StorageClass `skate-local`, which is the default unless another StorageClass has the annotation `storageclass.kubernetes.io/is-default-class: "true"`. PVCs without a `storageClassName` SHALL use the default class.

#### Scenario: Another class is marked default
- **WHEN** a StorageClass `fast` with `is-default-class: "true"` exists and a PVC without `storageClassName` is applied
- **THEN** the PVC's class is `fast`

### Requirement: Implicit claims
When a pod references a `claimName` that has no PVC in the applied manifests or the cluster, skate SHALL create an implicit PVC with that name in the pod's namespace, using the default class, and mark it as implicit.

#### Scenario: Existing manifest without a PVC
- **WHEN** a user applies a Deployment whose pod mounts `persistentVolumeClaim: {claimName: data}` and no PVC `data` exists
- **THEN** the apply succeeds and `skate get pvc` lists an implicit PVC `data` in the Deployment's namespace

### Requirement: Volumes are namespaced per claim and replica
Each PVC SHALL be backed by its own podman volume named `skate-<namespace>_<claim>`, distinct from same-named claims in other namespaces. Each replica of a Deployment SHALL get its own volume for a claim, named `skate-<namespace>_<claim>_<ordinal>`. The parts SHALL be separated by `_`, which no Kubernetes name may contain, so each volume name belongs to exactly one namespace, claim and ordinal.

#### Scenario: Volume names
- **WHEN** a pod in namespace `web` mounts `claimName: data` and a Deployment with 2 replicas in `web` mounts `claimName: logs`
- **THEN** the pod mounts volume `skate-web_data` and the replicas mount `skate-web_logs_0` and `skate-web_logs_1`

#### Scenario: Same claim name in two namespaces
- **WHEN** pods in namespaces `web` and `blog` both mount `claimName: data` on the same node
- **THEN** a file written by the `web` pod is not visible to the `blog` pod

#### Scenario: Deployment replicas
- **WHEN** a Deployment with 2 replicas mounts `claimName: data`
- **THEN** each replica has its own volume, and data written by replica 0 is not visible to replica 1

### Requirement: Placement on the volume's home node
For a PVC of class `skate-local`, the first pod that uses it SHALL be scheduled normally and its node SHALL become the PVC's home node. Every later pod that uses the PVC SHALL be created only on the home node.

#### Scenario: Pod is recreated after an edit
- **GIVEN** a pod using PVC `web/db-data` with home node `slop`
- **WHEN** the user changes the pod's image and applies
- **THEN** the new pod runs on `slop`

#### Scenario: Home node is cordoned
- **GIVEN** PVC `web/db-data` has home node `slop`, and `slop` is cordoned
- **WHEN** a pod using it needs to be created
- **THEN** the apply reports that the pod can't be placed because its volume lives on cordoned node `slop`, no pod or volume is created on any other node, and a pod already running for it is left running

#### Scenario: Home node is unreachable
- **GIVEN** PVC `web/db-data` has home node `slop`, and `slop` is unreachable
- **WHEN** the user applies a pod using it
- **THEN** the apply fails for that pod with an error naming `db-data` and `slop`, and no volume is created on any other node

### Requirement: Volume data stays writable across pod recreation
A pod that mounts a PVC SHALL be able to read and write every file that earlier pods using that PVC created, regardless of how many other pods started or stopped on the node in between.

#### Scenario: Other pods take the old ID range
- **GIVEN** pod `a` wrote a file to its PVC and was deleted
- **WHEN** other pods start on the node and pod `a` is created again
- **THEN** pod `a` can append to the file it wrote earlier

### Requirement: Volume ownership is the same on every node
All pods using a PVC SHALL run under the same host UID and GID range on every node. A pod runs in one range, so PVCs mounted by the same pod SHALL share a range: a newly allocated PVC mounted by a pod SHALL take the range already used by that pod's other PVCs. Otherwise no two PVCs in the cluster SHALL share a range. A pod that mounts existing PVCs with different ranges SHALL be refused with an error naming each of them and its range.

#### Scenario: Two PVCs used by different pods
- **WHEN** PVCs `web/a` and `web/b` are used by pods on different nodes
- **THEN** `skate describe pvc` shows different UID bases for `a` and `b`

#### Scenario: Two new PVCs mounted by one pod
- **WHEN** a user applies a pod that mounts new claims `a` and `b`
- **THEN** the pod runs, and `skate describe pvc` shows the same UID base for `a` and `b`

#### Scenario: New PVC mounted with an existing one
- **GIVEN** PVC `web/a` has UID base `B`
- **WHEN** a user applies a PVC `web/c` and a pod that mounts `a` and `c`
- **THEN** `c` gets UID base `B` and the pod runs

#### Scenario: Existing PVCs with different ranges
- **GIVEN** PVCs `web/a` and `web/b` have different UID bases
- **WHEN** a user applies a pod that mounts both
- **THEN** the apply fails for the pod, naming `a` and `b` and their UID bases, and no pod is created

### Requirement: Nodes only accept pinned UID ranges
A node SHALL play a pod that mounts PVC volumes only if the pod's UID base is a whole, aligned 1024-ID block inside the node's `skate-pinned` region, and SHALL refuse it otherwise, including when the node has no such region. This holds for manifests sent to the node directly, not only those planned by the CLI.

#### Scenario: Base outside the pinned region
- **WHEN** a pod that mounts a PVC volume with label `skate.io/uid-base: "0"` is sent to a node
- **THEN** the node refuses the pod, naming the base and its pinned region, and doesn't start it

### Requirement: DaemonSet and CronJob claims stay bare volumes
A `claimName` in a DaemonSet or CronJob SHALL NOT get a PVC. Its pods SHALL mount a podman volume named after the `claimName` and run with plain `--userns=auto`. This is a known limitation: such volumes don't get a stable owner.

#### Scenario: DaemonSet with a claim
- **WHEN** a user applies a DaemonSet whose pod mounts `claimName: data`
- **THEN** no PVC is created, and each node's pod mounts volume `data`

### Requirement: Pinned ID ranges are reserved on nodes
`skate create node` and `skate upgrade node` SHALL reserve the cluster's pinned ID region in `/etc/subuid` and `/etc/subgid`, and SHALL fail without changing the node if an existing entry overlaps it.

#### Scenario: Overlapping subuid entry
- **WHEN** a node's `/etc/subuid` has an entry that overlaps the cluster's pinned region
- **THEN** `skate create node` fails, naming the overlapping entry, and leaves the node unchanged

### Requirement: Volume lifecycle
Deleting a pod, Deployment, or scaling down SHALL NOT delete volumes. Deleting a PVC SHALL delete its volume and record, and SHALL be refused while any pod uses it or while its home node is unreachable. Deleting a namespace SHALL delete its PVCs, after the pods that use them.

#### Scenario: Scale down and up
- **GIVEN** a Deployment with 3 replicas, each with a volume
- **WHEN** it is scaled to 2 and then back to 3
- **THEN** replica 2 sees the data it had before the scale-down

#### Scenario: Delete a PVC in use
- **WHEN** a user deletes a PVC that a running pod mounts
- **THEN** the delete is refused with an error naming the pod

#### Scenario: Delete a PVC whose home node is unreachable
- **GIVEN** PVC `web/db-data` has home node `slop`, and `slop` is unreachable
- **WHEN** a user deletes the PVC
- **THEN** the delete is refused, naming `slop`, and the record is kept on every node

#### Scenario: Delete a namespace
- **WHEN** a user deletes namespace `web`, which has a pod mounting PVC `db-data`
- **THEN** the pod is deleted, then `db-data`'s record and volume

### Requirement: Volumes from earlier versions are left untouched
Skate SHALL NOT migrate, rename or delete podman volumes created for a bare `claimName` by earlier versions. After upgrading, a pod using that claim SHALL get an implicit PVC and a new, empty namespaced volume.

#### Scenario: v1.0 volume
- **GIVEN** a node running a v1.0 pod with `claimName: data` and data in volume `data`
- **WHEN** the cluster is upgraded and the manifest is applied again
- **THEN** the pod mounts a new, empty volume `skate-<namespace>_data`, and volume `data` still exists with its data
