# workload-isolation Specification

## Purpose

Defines how workload processes map onto host identities. Container root is never host root unless policy explicitly grants it.

## Requirements

### Requirement: Workloads run in a user namespace by default
Each pod without a granted host-identity privilege SHALL run in its own user namespace. Container UID 0 SHALL map to an unprivileged host UID, and no two pods SHALL share a mapped UID range.

#### Scenario: Container root is unprivileged on the host
- **WHEN** a pod in a namespace with no grants runs a process as UID 0 inside the container
- **THEN** that process runs on the host as a non-zero UID outside the host's regular user range

#### Scenario: Pods get distinct ranges
- **WHEN** two pods without host-identity grants run on the same node
- **THEN** their host UID ranges do not overlap

### Requirement: Host identity only when granted
A pod SHALL share the host user namespace only when it requests `privileged`, `hostPID`, `hostIPC`, `hostNetwork`, `hostUsers: true` or a read-write `hostPath`, and the namespace's policy grants every one of those requests. A pod whose only host privilege is a read-only `hostPath` SHALL run in a private user namespace.

#### Scenario: Granted infra pod uses host identity
- **WHEN** the ingress pod in the `skate` namespace requests `hostNetwork` and the policy grants `hostNetwork` to `skate`
- **THEN** the pod runs in the host user namespace

#### Scenario: Read-only hostPath keeps isolation
- **WHEN** a pod in `monitoring` mounts `/proc` read-only under a read-only grant and requests no other host privilege
- **THEN** it runs in a private user namespace

#### Scenario: Writable hostPath gets host identity
- **WHEN** a pod mounts a granted hostPath read-write
- **THEN** it runs in the host user namespace

#### Scenario: Ungranted pod never gets host identity
- **WHEN** a pod requests no host privileges
- **THEN** it runs in a private user namespace, whatever its namespace's grants

### Requirement: CronJob runs are isolated like pods
Pods started by a CronJob schedule SHALL get the same isolation as pods applied directly.

#### Scenario: Scheduled job runs in a user namespace
- **WHEN** a CronJob in a namespace with no grants fires
- **THEN** the resulting pod runs in a private user namespace

### Requirement: Granted host paths keep their ownership
Mounting a granted host path SHALL NOT change the ownership or permissions of files on the host.

#### Scenario: hostPath ownership preserved
- **WHEN** a pod with a granted `hostPath` is started and then removed
- **THEN** the owner, group and mode of every file under that host path are unchanged

### Requirement: Nodes reject unsupported runtimes
Node setup SHALL refuse to complete on a node whose container runtime or kernel cannot provide the isolation in this spec, and SHALL report the minimum supported versions.

#### Scenario: Old podman rejected
- **WHEN** an admin provisions a node whose podman version is below the supported floor
- **THEN** setup fails before any configuration is changed, and the error names the installed and minimum versions
