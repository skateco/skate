# Spec Delta

## ADDED Requirements

### Requirement: CronJobs move with their volumes
A CronJob that mounts `skate-movable` PVCs SHALL be placed with the same volume-aware scoring and `moveMargin` as a pod. To move it, skate SHALL suspend the CronJob on the source, which also stops any active run, then copy the volumes, remove it from the source and create it on the target. If the move fails before the removal, the CronJob SHALL be resumed on the source. If it fails after, the CronJob SHALL be created on the source again.

#### Scenario: Home node cordoned
- **GIVEN** a CronJob `web/backup` using a `skate-movable` PVC with home node `slop`, and `slop` is cordoned
- **WHEN** the user applies a changed `web/backup`
- **THEN** the apply shows the move, with its size and estimate. Afterwards `web/backup` runs on the target node, its runs see the data they wrote before, and `slop` has no `web/backup` timer.

#### Scenario: A run is active
- **GIVEN** a run of CronJob `web/backup` is writing to its volume on `slop`
- **WHEN** a move of `web/backup` to `slim` starts
- **THEN** the run is stopped before the copy begins, and no later run starts on `slop`

#### Scenario: Copy fails
- **WHEN** the copy for a move of CronJob `web/backup` from `slop` fails
- **THEN** `web/backup` is resumed on `slop`, the PVC keeps home node `slop`, and the apply reports the failure

### Requirement: CronJobs sharing a PVC block its move
A PVC SHALL NOT be moved while a pod or CronJob other than the one being placed mounts it. The pod or CronJob being placed SHALL then stay on the home node, or fail if the home node can't take it. A CronJob's own active run SHALL NOT count as another user.

#### Scenario: Pod and CronJob share a movable PVC
- **GIVEN** pod `web/db` and CronJob `web/backup` both mount `skate-movable` PVC `data` with home node `slop`, and node `slim` scores far higher
- **WHEN** `web/db` is recreated
- **THEN** it stays on `slop` and no move is planned
