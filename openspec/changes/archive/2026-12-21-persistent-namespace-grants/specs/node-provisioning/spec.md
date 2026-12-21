## MODIFIED Requirements

### Requirement: Setup installs the policy
Node setup SHALL write the workload policy as a root-owned file that is not writable by any other account. It SHALL combine the shipped infrastructure policy with admin-approved grants in persistent Namespace records and preserve those records across upgrades and peer changes.

#### Scenario: Policy file ownership
- **WHEN** setup completes
- **THEN** `/etc/skate/policy.yaml` is owned by root and writable only by root

#### Scenario: Admin adds a grant
- **WHEN** an admin adds a read-only `/proc` grant to Namespace `monitoring` with sudo and re-runs setup
- **THEN** pods in `monitoring` mounting `/proc` read-only are still admitted on that node

### Requirement: Admin config cannot weaken the reserved policy
Namespace grants SHALL NOT override the shipped `skate` grants or default-deny policy. Setup SHALL reject obsolete client-supplied policy fields before changing installed state. The upgraded CLI SHALL reject a legacy local policy map with migration instructions.

#### Scenario: Reserved entries rejected
- **WHEN** the cluster config's `policy` section sets grants for `skate` or `defaults`
- **THEN** node setup is refused with an error naming the entry, before anything changes on the node

#### Scenario: Older client
- **WHEN** an old client sends a setup specification containing a generated policy
- **THEN** the upgraded node refuses it before replacing any installed policy

## ADDED Requirements

### Requirement: Bootstrap and join with persistent namespaces
Initial setup SHALL persist `default` and the protected `skate` Namespace. Joining nodes SHALL install a verified inventory of all live Namespaces and their grants before accepting workload writes. Missing authoritative state or conflicting policy copies SHALL block the join.

#### Scenario: Join after migration
- **WHEN** a node joins a cluster with an empty namespace and a granted namespace
- **THEN** both records and the effective grants are present before the first workload is accepted

### Requirement: Preserve installed grants on first upgrade
The first upgraded setup SHALL preserve valid installed custom grants as local Namespace records, backfill names visible in existing local resources and mark the conversion complete. Subsequent setup SHALL never import legacy grants again. Invalid or unrepresentable policy SHALL stop migration with an actionable diagnostic.

#### Scenario: Operator has no local policy map
- **WHEN** a node with a valid custom grant upgrades from a client config without grants
- **THEN** that grant remains effective until explicitly changed by an admin

#### Scenario: Revocation survives upgrade
- **WHEN** setup runs again after an administrator revokes a migrated grant
- **THEN** the old grant remains absent
