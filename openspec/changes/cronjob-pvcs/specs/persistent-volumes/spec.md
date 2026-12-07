# Spec Delta

## ADDED Requirements

### Requirement: CronJob claims are PVCs
A `claimName` in a CronJob's pod template SHALL be handled like a pod's claim. It gets an implicit PVC when it has none, and every run mounts volume `skate-<namespace>_<claim>` with the PVC's pinned UID range. The UID-base rules for pods and the PVCs applied with them SHALL apply to the CronJob's claims too.

#### Scenario: CronJob with a claim
- **WHEN** a user applies a CronJob in namespace `web` whose pod mounts `claimName: data`, and no PVC `data` exists
- **THEN** `skate get pvc -n web` lists an implicit PVC `data`, and each run mounts volume `skate-web_data` with that PVC's UID base

#### Scenario: Runs keep write access
- **GIVEN** a CronJob whose run wrote a file to its claim's volume
- **WHEN** a later run starts, after other pods were started on the node
- **THEN** the later run can read and append to that file

### Requirement: CronJobs run on their PVC's home node
A CronJob that mounts PVCs SHALL be placed on their home node. If none has a home node, it SHALL be placed normally, and its node SHALL become their home. A CronJob that can't be placed on the home node SHALL fail as a pod does. CronJobs SHALL never move volumes, and a PVC a CronJob mounts SHALL NOT be moved when another pod using it is placed.

#### Scenario: Edited CronJob stays on the home node
- **GIVEN** a CronJob using PVC `web/data` with home node `slop`
- **WHEN** the user changes its schedule and applies
- **THEN** the CronJob is recreated on `slop`

#### Scenario: First apply sets the home node
- **WHEN** a user applies a CronJob mounting a new PVC `web/data`, and it is placed on node `slim`
- **THEN** `skate describe pvc data -n web` shows home node `slim`

#### Scenario: Home node is cordoned
- **GIVEN** a CronJob using PVC `web/data` with home node `slop`, and `slop` is cordoned
- **WHEN** the user applies a changed CronJob
- **THEN** the apply reports that the CronJob can't be placed because its volume lives on cordoned node `slop`, and nothing is created on another node

### Requirement: DaemonSet claims stay bare volumes
A `claimName` in a DaemonSet SHALL NOT get a PVC. Its pods SHALL mount a podman volume named after the `claimName` and run with plain `--userns=auto`. `skate apply` SHALL print a warning for each such claim, naming the DaemonSet and the claim, and SHALL still apply the DaemonSet.

#### Scenario: DaemonSet with a claim
- **WHEN** a user applies a DaemonSet `web/agent` whose pod mounts `claimName: data`
- **THEN** the apply prints a warning naming `web/agent` and `data`, no PVC is created, and each node's pod mounts volume `data`

## MODIFIED Requirements

### Requirement: Volume lifecycle
Deleting a pod, Deployment, or scaling down SHALL NOT delete volumes. Deleting a PVC SHALL delete its volume and record, and SHALL be refused while any pod uses it, while a CronJob mounts it, or while its home node is unreachable. Deleting a namespace SHALL delete its PVCs, after the pods and CronJobs that use them.

#### Scenario: Scale down and up
- **GIVEN** a Deployment with 3 replicas, each with a volume
- **WHEN** it is scaled to 2 and then back to 3
- **THEN** replica 2 sees the data it had before the scale-down

#### Scenario: Delete a PVC in use
- **WHEN** a user deletes a PVC that a running pod mounts
- **THEN** the delete is refused with an error naming the pod

#### Scenario: Delete a PVC a CronJob mounts
- **WHEN** a user deletes a PVC that CronJob `web/backup` mounts, while no run is active
- **THEN** the delete is refused with an error naming `web/backup`

#### Scenario: Delete a PVC whose home node is unreachable
- **GIVEN** PVC `web/db-data` has home node `slop`, and `slop` is unreachable
- **WHEN** a user deletes the PVC
- **THEN** the delete is refused, naming `slop`, and the record is kept on every node

#### Scenario: Delete a namespace
- **WHEN** a user deletes namespace `web`, which has a pod mounting PVC `db-data`
- **THEN** the pod is deleted, then `db-data`'s record and volume

## REMOVED Requirements

### Requirement: DaemonSet and CronJob claims stay bare volumes
**Reason**: CronJob claims are now PVCs. DaemonSet claims keep this behavior, now under "DaemonSet claims stay bare volumes", with a warning added.
**Migration**: None for DaemonSets. A CronJob's next apply gets a new, empty `skate-<namespace>_<claim>` volume. Restore the old volume's data by hand, as UPGRADING.md describes.
