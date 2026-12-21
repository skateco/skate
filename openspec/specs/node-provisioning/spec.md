# node-provisioning Specification

## Purpose


Defines how an admin installs, upgrades and reconfigures a skate node, including its policy and deploy access, with password-authenticated privilege and no passwordless sudo.

## Requirements

### Requirement: Admin operations need the sudo password
Provisioning, upgrades, peer changes and policy changes SHALL elevate with the admin account's sudo password. Skate SHALL NOT require or configure passwordless sudo for any account.

#### Scenario: Password prompted once per command
- **WHEN** an admin runs `skate create node` on a cluster with existing nodes
- **THEN** the client prompts for the sudo password once, uses it for every admin call that command makes on every node, and prompts again only if a node rejects it

#### Scenario: Wrong password changes nothing
- **WHEN** the admin enters a wrong sudo password
- **THEN** the operation fails, and no file, package or service on the node has changed

#### Scenario: No NOPASSWD configured
- **WHEN** provisioning completes
- **THEN** no sudoers entry written by skate contains `NOPASSWD`

### Requirement: The sudo password is never exposed
The client SHALL NOT place the sudo password in command lines, environment variables, logs, printed commands or files, on the client or on the node.

#### Scenario: Password absent from process list and logs
- **WHEN** provisioning runs while the node's process list and the skate logs are captured
- **THEN** the password appears in none of them

### Requirement: The skatelet binary is verified before install
Node setup SHALL verify the skatelet binary against an expected checksum before installing it. On a mismatch it SHALL refuse to install.

#### Scenario: Tampered binary refused
- **WHEN** the uploaded skatelet binary does not match its expected checksum
- **THEN** setup aborts before installing, and the existing binary, if any, is untouched

### Requirement: Setup converges idempotently
Node setup SHALL bring the node to the state described by its node specification. Running it again with the same specification SHALL make no further changes.

#### Scenario: Re-run is a no-op
- **WHEN** an admin runs node setup twice with the same configuration
- **THEN** the second run reports no changes and restarts no services

#### Scenario: Dry run
- **WHEN** an admin runs node setup in dry-run mode
- **THEN** the planned changes are listed and nothing on the node is modified

### Requirement: Setup installs the deploy access path
Node setup SHALL create the deploy account and group, restrict each configured deploy key to the gateway with a bound identity, and install the gateway socket. Deploy keys removed from the configuration SHALL lose access.

#### Scenario: Deploy key added
- **WHEN** an admin adds deploy key `ci` and re-runs setup
- **THEN** key `ci` can reach the gateway, and its requests are audited as `ci`

#### Scenario: No deploy key configured
- **WHEN** an admin runs `skate create node` on a cluster with no deploy keys and no default key
- **THEN** the command fails before changing the node and says how to configure a deploy key

#### Scenario: Deploy key revoked
- **WHEN** an admin removes deploy key `ci` and re-runs setup
- **THEN** key `ci` can no longer open sessions on the node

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

### Requirement: Setup prepares user-namespace isolation
Node setup SHALL allocate subordinate UID and GID ranges for container isolation that do not overlap any range already allocated on the node.

#### Scenario: Existing ranges preserved
- **WHEN** a node already has subordinate ranges for other users
- **THEN** setup adds a non-overlapping range for containers and leaves the existing entries unchanged

### Requirement: Admin operations cannot run unattended
Admin operations SHALL need the sudo password every time they run. Holding the deploy credential alone SHALL NOT be enough to run them.

#### Scenario: CI with deploy key cannot provision
- **WHEN** a CI job holding only the deploy key runs `skate create node`
- **THEN** the operation fails without changing the node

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
