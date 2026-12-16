# volume-moves Specification

## Purpose

Lets pods with volumes be placed on the best node, weighing the cost of moving their data, and moves the data safely when they change node.

## Requirements

### Requirement: Built-in class skate-movable
Skate SHALL provide a built-in StorageClass `skate-movable` with parameters `moveMargin`, `compression` (default `zstd`) and `allowMove` (default `true`). A StorageClass with `provisioner: skate-movable` SHALL be able to override these parameters.

#### Scenario: PVC uses skate-movable
- **WHEN** a user applies a PVC with `storageClassName: skate-movable`
- **THEN** `skate get pvc` shows class `skate-movable`

#### Scenario: Moves disabled
- **GIVEN** a class based on `skate-movable` with `allowMove: "false"`
- **WHEN** a pod using one of its PVCs is recreated
- **THEN** it is placed as if the class were `skate-local`

### Requirement: Volume-aware placement with a margin
When a pod using a `skate-movable` PVC is created or recreated, skate SHALL score every eligible node, taking into account the estimated time to move the volume there. It SHALL place the pod on a node other than the home node only if that node's score beats the home node's by more than `moveMargin`.

#### Scenario: Small score difference
- **GIVEN** a pod using a `skate-movable` PVC on node `slop`, and node `slim` scores slightly higher, within the margin
- **WHEN** the pod is recreated after an edit
- **THEN** it runs on `slop` and no move is planned

#### Scenario: Home node not eligible
- **GIVEN** a pod using a `skate-movable` PVC on node `slop`
- **WHEN** `slop` is cordoned, or the pod's `nodeSelector` no longer matches `slop`, and the user applies or reschedules
- **THEN** the pod is moved, with its volume, to the best eligible node

### Requirement: Moves are shown before they happen
For every planned move, `--dry-run` and the apply output SHALL show the PVC, the source and target nodes, the volume size and the estimated duration.

#### Scenario: Dry run
- **WHEN** a user runs `skate cluster reschedule --dry-run` with a home node cordoned
- **THEN** the output lists each move, with its size and estimated time, and nothing changes

### Requirement: A move keeps the data and never loses the only copy
A move SHALL stop the pod before copying, start it on the target with the volume's data and ownership intact, and switch the PVC's home node only after the pod runs there. Until then, the source volume SHALL NOT be modified or deleted.

#### Scenario: Successful move
- **WHEN** a pod using a 1 GB `skate-movable` PVC moves from `slop` to `slim`
- **THEN** the pod on `slim` can read and write all files from before the move, and `skate get pvc` shows home node `slim` and a stale copy on `slop`

#### Scenario: Transfer fails
- **WHEN** the connection drops during a move
- **THEN** the partial volume on the target is removed or left unused, the pod runs on the source node again (immediately or on the next apply), and the PVC's home node is unchanged

### Requirement: Volume data goes directly between nodes
A move SHALL send the volume's data directly from the source node to the target node. It SHALL NOT pass the data through the host running the CLI. The source SHALL connect to the target at the target's `peer_host` and `peer_port` (the node's `port` when `peer_port` is unset). If the source can't reach the target, the move SHALL fail and the pod SHALL stay on its home node.

#### Scenario: Nodes can't reach each other
- **GIVEN** the source node can't open an SSH connection to the target's `peer_host` and `peer_port`
- **WHEN** a move between them runs
- **THEN** the move fails with an error naming both nodes, and the pod runs on the source node

### Requirement: The deploy key never leaves the CLI host
A move SHALL authenticate the source node to the target with the cluster's deploy key without the private key being sent to, or stored on, any node, and SHALL NOT add credentials to any node. The CLI SHALL sign at most one login per move, and only an SSH public-key login for the deploy user, with a deploy key, that the source declares is for the move's target. The CLI trusts that declaration; it doesn't verify which host the login is for.

#### Scenario: After a move
- **WHEN** a move has completed or failed
- **THEN** no node holds the deploy private key, and no node's `authorized_keys` has changed

#### Scenario: A second sign request
- **GIVEN** the CLI has signed the login for a move
- **WHEN** the source asks it to sign again during that move
- **THEN** the CLI refuses

#### Scenario: A request for another node or other data
- **WHEN** the source asks the CLI to sign a login it declares is for a node other than the move's target, or data that isn't an SSH login for the deploy user
- **THEN** the CLI refuses and the move fails

#### Scenario: Deploy key in ssh-agent
- **GIVEN** the deploy key is available only through the user's ssh-agent
- **WHEN** a move runs
- **THEN** the move succeeds

### Requirement: Moves run one at a time and resume
Skate SHALL run planned moves one after another. A failed move SHALL NOT stop the remaining ones. The result SHALL list each move's outcome. Re-running the command SHALL retry only the moves that didn't complete.

#### Scenario: One of three moves fails
- **WHEN** a reschedule plans three moves and the second fails
- **THEN** the first and third complete, the output reports the second as failed, and running reschedule again plans only the second

### Requirement: Stale copies are kept until removed
After a move, the source volume SHALL be kept, marked stale, and shown by `skate get pvc` with its node and age, until the user removes it explicitly.

#### Scenario: Remove a stale copy
- **WHEN** a user removes the stale copy of `web/db-data` on `slop`
- **THEN** the volume is deleted from `slop` and the PVC no longer lists a stale copy

### Requirement: Unreachable home node blocks the pod
If a `skate-movable` PVC's home node is unreachable, skate SHALL NOT create the pod or the volume on another node, and SHALL report the PVC and node.

#### Scenario: Home node off
- **GIVEN** PVC `web/db-data` with home node `slop`, and `slop` is unreachable
- **WHEN** the user applies its pod
- **THEN** the apply fails for that pod, naming `db-data` and `slop`, and nothing is created elsewhere

### Requirement: Same behaviour across apply, reschedule and create node
Placement and moves SHALL behave the same for `skate apply`, `skate cluster reschedule` and the resources propagated by `skate create node`.

#### Scenario: New node added
- **WHEN** a node is added with `skate create node`
- **THEN** existing pods with `skate-movable` volumes move to it only if it beats their home node by more than the margin, and each move is reported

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
