# workload-admission Specification

## Purpose


Decides on each node whether a workload may run, by comparing the host privileges it requests with the per-namespace grants in the node's root-owned policy.

## Requirements

### Requirement: Admission is enforced on the node
Every pod-creating request SHALL be admitted or rejected by the node before any container starts. This covers pods, deployments, daemonsets, cronjob definitions and job runs. A client-side check SHALL NOT be treated as authoritative.

#### Scenario: Modified client cannot bypass admission
- **WHEN** a deployer uses a client that skips local checks to apply a `privileged: true` pod into an ungranted namespace
- **THEN** the node rejects the request and no container is created

### Requirement: Ungranted host privileges are rejected
A pod SHALL be rejected if it requests any host privilege its namespace is not granted. The rejection message SHALL name the namespace, each missing grant, and the policy file.

#### Scenario: Missing hostPath grant
- **WHEN** a pod in namespace `web` mounts `hostPath: /etc` and `web` has no grant covering `/etc`
- **THEN** the request fails with an error naming `web`, `hostPath:/etc` and `/etc/skate/policy.yaml`

#### Scenario: Unconfined security profile counts as a privilege
- **WHEN** a pod in an ungranted namespace sets `seccompProfile: Unconfined`
- **THEN** the request is rejected

### Requirement: Admission is default-deny
Every pod field that can reach the container runtime SHALL be on the node's allowlist, or the pod SHALL be rejected. Fields outside the Kubernetes pod schema SHALL be discarded before admission and SHALL NOT reach the runtime. Allowed volume types by default: named volumes, `configMap`, `secret`, `emptyDir`. Any `io.podman.annotations.*` annotation SHALL cause rejection.

#### Scenario: Unknown volume type rejected
- **WHEN** a pod uses a volume type other than named volume, `configMap`, `secret`, `emptyDir` or a granted `hostPath`
- **THEN** the request is rejected and the error names the volume type

#### Scenario: Known but unlisted field rejected
- **WHEN** a pod in a namespace with no grants sets `volumeDevices` on a container
- **THEN** the request is rejected and the error names the field

#### Scenario: Field outside the pod schema never reaches the runtime
- **WHEN** a pod spec contains a field that isn't part of the Kubernetes pod schema
- **THEN** the field is dropped before admission and the pod played by the runtime doesn't contain it

#### Scenario: Podman annotation rejected
- **WHEN** a pod carries the annotation `io.podman.annotations.userns`
- **THEN** the request is rejected, whatever its namespace's grants

### Requirement: Grants are per namespace
The policy SHALL grant privileges per namespace. A namespace not named in the policy SHALL receive the defaults, which grant no host privileges.

#### Scenario: Unlisted namespace gets defaults
- **WHEN** a pod in a namespace absent from the policy requests `hostNetwork`
- **THEN** the request is rejected

#### Scenario: Grants do not leak across namespaces
- **WHEN** namespace `monitoring` is granted `hostPID` and a pod in `web` requests `hostPID`
- **THEN** the `web` pod is rejected

### Requirement: Host path grants match canonical prefixes
A `hostPath` grant SHALL cover a requested path only if the canonical form of that path (with `..` and symlinks resolved) lies under the granted prefix. A read-only grant SHALL cover only read-only mounts.

#### Scenario: Traversal does not escape a prefix
- **WHEN** namespace `skate` is granted `/var/lib/skate` and a pod requests `/var/lib/skate/../../etc`
- **THEN** the request is rejected

#### Scenario: Read-only grant refuses writable mount
- **WHEN** `monitoring` is granted `/proc` read-only and a pod mounts `/proc` without `readOnly: true`
- **THEN** the request is rejected

### Requirement: Skate infrastructure works under the shipped policy
The policy installed by node setup SHALL grant the `skate` namespace what ingress and coredns need, and nothing to any other namespace.

#### Scenario: Fresh node runs its infra
- **WHEN** a node has been provisioned with the default policy
- **THEN** the ingress and coredns daemonsets are admitted and run

### Requirement: Policy is only changed by an admin
Workload requests SHALL NOT be able to read or change the node policy. Only password-authenticated admin setup and admin Namespace operations SHALL install, replace or revoke grants. Nodes SHALL enforce this independently of client routing, including deletes, replacements and mixed requests.

#### Scenario: Deploy path cannot change policy
- **WHEN** a deployer sends any deploy-path request
- **THEN** `/etc/skate/policy.yaml` is unchanged and its content is not returned

#### Scenario: Omission cannot revoke
- **WHEN** a deploy request replaces a protected Namespace with a manifest lacking the grants annotation
- **THEN** the gateway rejects the request before mutation and audits the rejection

#### Scenario: Forged grant
- **WHEN** a deploy request embeds a Namespace granting host access in a List or a multi-document manifest
- **THEN** the node rejects the whole request before applying any document

### Requirement: Namespace annotations declare complete grants
The `admission.skate.io/grants` annotation SHALL contain one YAML mapping using the existing namespace grant fields and validation rules. The node SHALL reject malformed, null, duplicate or unknown fields and attempts to override reserved grants before changing stored or effective state. Each authorized replacement SHALL replace the complete map. Absence of the annotation on an authorized full replacement SHALL revoke all custom grants for that namespace.

#### Scenario: Grant and revoke without deleting workloads
- **WHEN** an administrator applies a read-only `/proc` grant to `monitoring`, then removes the annotation using sudo
- **THEN** only read-only mounts under that prefix are allowed by this grant between the two changes
- **AND** subsequent admissions requiring it fail after revocation while running workloads and other namespaces remain untouched

#### Scenario: Invalid edit
- **WHEN** an administrator submits a relative host path, an unknown grant or duplicate keys
- **THEN** validation fails and the last valid record and effective grants remain intact

#### Scenario: No grants on first use
- **WHEN** a new namespace has no annotation
- **THEN** it receives no host privileges
