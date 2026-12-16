# statefulsets Specification

## Purpose

Lets users run clustered apps that need a stable identity for each pod: a fixed name, hostname, DNS record and volume, with pods that start, stop and update in a fixed order.

## Requirements

### Requirement: StatefulSet resources
Skate SHALL accept `apps/v1` `StatefulSet` manifests in `skate apply`. It SHALL record each StatefulSet on every reachable node. `skate get statefulsets` (alias `sts`) and `skate describe statefulset` SHALL show it with its ready and desired replica counts. `skate delete statefulset` SHALL remove its pods and its record.

#### Scenario: Apply and list
- **WHEN** a user applies StatefulSet `db` in namespace `web` with 3 replicas
- **THEN** `skate get sts -n web` lists `db` with 3 desired replicas

#### Scenario: Delete
- **GIVEN** StatefulSet `web/db` runs 3 pods
- **WHEN** the user runs `skate delete statefulset db -n web`
- **THEN** no node has a pod of `db` or a record of `db`

### Requirement: Stable pod identity
Each pod of a StatefulSet SHALL have an ordinal from `0` to `replicas - 1`. The pod with ordinal `n` of StatefulSet `db` SHALL have the skate pod name `sts-db-<n>` and the hostname `db-<n>`. A pod that skate creates again for an ordinal SHALL keep the same name and hostname.

#### Scenario: Names and hostnames
- **WHEN** a user applies StatefulSet `db` with 2 replicas in namespace `web`
- **THEN** `skate get pods -n web` lists `sts-db-0` and `sts-db-1`, and `hostname` in the second pod prints `db-1`

#### Scenario: Recreated pod keeps its identity
- **GIVEN** StatefulSet `web/db` runs pod `sts-db-1` on node `n1`
- **WHEN** the user changes the pod template image and applies
- **THEN** the new pod is named `sts-db-1` and its hostname is `db-1`

### Requirement: DNS record for each pod
Each running pod of StatefulSet `db` in namespace `ns` SHALL be reachable at `db-<n>.db.<ns>.pod.cluster.skate` from pods and nodes. The name `db.<ns>.pod.cluster.skate` SHALL return the addresses of all running pods of the StatefulSet. A pod's records SHALL resolve only after its containers are healthy, and SHALL stop resolving when the pod is removed.

#### Scenario: Peer finds one pod
- **GIVEN** StatefulSet `web/db` runs pods `db-0` on `n1` and `db-1` on `n2`
- **WHEN** a pod on `n1` resolves `db-1.db.web.pod.cluster.skate`
- **THEN** it gets the address of `db-1` only

#### Scenario: Name for all pods
- **GIVEN** StatefulSet `web/db` runs 2 pods
- **WHEN** a pod resolves `db.web.pod.cluster.skate`
- **THEN** it gets the addresses of both pods

#### Scenario: Removed pod
- **GIVEN** StatefulSet `web/db` scales from 2 replicas to 1
- **WHEN** a pod resolves `db-1.db.web.pod.cluster.skate`
- **THEN** the name does not resolve

### Requirement: PVCs from volume claim templates
For each entry in `volumeClaimTemplates` and each ordinal `n`, skate SHALL create a PersistentVolumeClaim named `<template>-<statefulset>-<n>` in the StatefulSet's namespace, with the template's storage class, access modes and requested size. Pod `n` SHALL mount its own PVC as the volume with the template's name. A PVC that already exists SHALL be used as it is.

#### Scenario: One PVC for each pod
- **WHEN** a user applies StatefulSet `db` with 2 replicas and a volume claim template `data`
- **THEN** `skate get pvc -n web` lists `data-db-0` and `data-db-1`, and data that pod `db-0` writes is not visible to pod `db-1`

#### Scenario: Each PVC has its own home node
- **GIVEN** StatefulSet `web/db` has PVC `data-db-0` homed on `n1` and `data-db-1` homed on `n2`
- **WHEN** the user changes the pod template and applies
- **THEN** the new pod `db-0` runs on `n1` and the new pod `db-1` runs on `n2`

### Requirement: PVCs are kept
Skate SHALL NOT delete a PVC that it made from a volume claim template when the StatefulSet scales down or is deleted. A pod that skate creates again for that ordinal SHALL mount the same PVC and see its data.

#### Scenario: Scale down and up
- **GIVEN** StatefulSet `web/db` has 2 replicas, and pod `db-1` wrote a file to its PVC `data-db-1`
- **WHEN** the user scales `db` to 1 replica, and later to 2
- **THEN** `data-db-1` is listed in `skate get pvc` while `db` has 1 replica, and the new pod `db-1` can read the file

### Requirement: Ordered pod creation
With `podManagementPolicy` absent or `OrderedReady`, skate SHALL create the pods of a StatefulSet in ordinal order. It SHALL create pod `n` only after pod `n-1` is ready. A pod is ready when it runs and each of its containers runs and is healthy, or has no health check. If a pod is not ready within 5 minutes, skate SHALL report it and SHALL NOT create the pods with higher ordinals.

#### Scenario: Pods start one after the other
- **WHEN** a user applies a new StatefulSet `db` with 3 replicas
- **THEN** `sts-db-1` is created only after `sts-db-0` is ready, and `sts-db-2` only after `sts-db-1` is ready

#### Scenario: A pod does not become ready
- **GIVEN** the containers of pod `db-1` never become healthy
- **WHEN** a user applies a new StatefulSet `db` with 3 replicas
- **THEN** the apply fails naming `sts-db-1`, `sts-db-0` and `sts-db-1` exist, and `sts-db-2` is not created

#### Scenario: Apply again after a pod did not become ready
- **GIVEN** an earlier apply of StatefulSet `db` stopped because pod `db-1` was not ready, and `db-1` is still not healthy
- **WHEN** the user applies the same StatefulSet again
- **THEN** skate waits for `sts-db-1` again, the apply fails naming `sts-db-1`, and `sts-db-2` is not created

#### Scenario: Scale up waits for the existing pods
- **GIVEN** StatefulSet `web/db` runs pod `sts-db-0`, which is not ready yet
- **WHEN** the user applies it with 2 replicas
- **THEN** `sts-db-1` is created only after `sts-db-0` is ready

### Requirement: Ordered scale-down
With `podManagementPolicy` absent or `OrderedReady`, scale-down SHALL remove pods from the highest ordinal down. Skate SHALL remove pod `n` only after pod `n+1` is gone.

#### Scenario: Scale down from 3 to 1
- **GIVEN** StatefulSet `web/db` runs 3 pods
- **WHEN** the user applies it with 1 replica
- **THEN** `sts-db-2` is removed before skate starts to remove `sts-db-1`, and `sts-db-0` keeps running

### Requirement: Parallel pod management
With `podManagementPolicy: Parallel`, skate SHALL create and remove the pods of a StatefulSet without the ordering and without the readiness wait.

#### Scenario: Parallel creation
- **WHEN** a user applies a new StatefulSet `db` with 3 replicas and `podManagementPolicy: Parallel`
- **THEN** skate creates all 3 pods without waiting for any of them to be ready

### Requirement: Rolling update
With `updateStrategy` absent or `RollingUpdate`, a change to the pod template SHALL replace the changed pods from the highest ordinal down, one at a time. Skate SHALL remove the old pod before it creates its replacement, and SHALL replace pod `n` only after the replacement of pod `n+1` is ready. Pods with an ordinal below `rollingUpdate.partition` SHALL stay unchanged.

#### Scenario: Image change
- **GIVEN** StatefulSet `web/db` runs 3 pods
- **WHEN** the user changes the image and applies
- **THEN** skate replaces `sts-db-2`, then `sts-db-1`, then `sts-db-0`, and each replacement is ready before the next pod is removed

#### Scenario: Partition
- **GIVEN** StatefulSet `web/db` runs 3 pods
- **WHEN** the user changes the image and sets `rollingUpdate.partition: 2`
- **THEN** only `sts-db-2` is replaced, and `sts-db-0` and `sts-db-1` keep the old image

#### Scenario: Rollout restart
- **GIVEN** StatefulSet `web/db` runs 3 pods
- **WHEN** the user runs `skate rollout restart statefulset/db -n web`
- **THEN** skate replaces the pods as a rolling update does

### Requirement: OnDelete update strategy
With `updateStrategy: OnDelete`, a change to the pod template SHALL NOT replace pods that run on a schedulable node and have no container whose health check reports `unhealthy`. Skate SHALL create the missing pods, and replace with the new template the pods that do not run, whose node is not schedulable, or that have such a container. A health check that is still `starting` SHALL NOT cause a replacement.

#### Scenario: Pod removed by the user
- **GIVEN** StatefulSet `web/db` with `updateStrategy: OnDelete` runs 2 pods, and the user changed its image and applied
- **WHEN** the user deletes pod `sts-db-1` and applies again
- **THEN** the new `sts-db-1` has the new image, and `sts-db-0` keeps the old image

#### Scenario: Unhealthy pod
- **GIVEN** StatefulSet `web/db` with `updateStrategy: OnDelete` runs 2 pods, and the health check of `sts-db-1` reports `unhealthy`
- **WHEN** the user changes the image and applies
- **THEN** `sts-db-1` is replaced with the new image, and `sts-db-0` keeps the old image

#### Scenario: Starting pod
- **GIVEN** StatefulSet `web/db` with `updateStrategy: OnDelete` runs 2 pods, and the health check of `sts-db-1` is still `starting`
- **WHEN** the user changes the image and applies
- **THEN** both pods keep the old image

### Requirement: Unsupported fields are rejected
Skate SHALL reject a StatefulSet that sets `ordinals.start` to a value other than `0`, sets an unknown `podManagementPolicy` or `updateStrategy.type`, or has a name too long for the hostname `<name>-<n>` (63 characters), and SHALL name the field. Skate SHALL show a warning for `persistentVolumeClaimRetentionPolicy` with a `Delete` value, and SHALL keep the PVCs.

#### Scenario: Unknown update strategy
- **WHEN** a user applies a StatefulSet with `updateStrategy: {type: Blue}`
- **THEN** the apply fails for the StatefulSet, naming `updateStrategy.type`, and no pod is created

#### Scenario: Name too long for a hostname
- **WHEN** a user applies a StatefulSet with a 62-character name and 10 replicas
- **THEN** the apply fails for the StatefulSet, naming `metadata.name`, and no pod is created
