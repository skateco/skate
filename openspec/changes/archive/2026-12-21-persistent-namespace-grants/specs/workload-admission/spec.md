## MODIFIED Requirements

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

## ADDED Requirements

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
