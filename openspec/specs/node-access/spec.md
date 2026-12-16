# node-access Specification

## Purpose

Defines who can reach a node, through which entry points and with what authority. Deploy credentials manage workloads but can never reach host root.

## Requirements

### Requirement: Separate admin and deploy credentials
Cluster configuration SHALL distinguish an admin credential from a deploy credential. The client SHALL use the deploy credential for workload operations and the admin credential only for provisioning, upgrades, peer changes and policy changes.

#### Scenario: Apply uses the deploy credential
- **WHEN** a user runs `skate apply` against a cluster configured with both credentials
- **THEN** the client connects with the deploy credential

#### Scenario: Provisioning uses the admin credential
- **WHEN** a user runs `skate create node`
- **THEN** the client connects with the admin credential

### Requirement: Deploy credential has no sudo
The deploy account SHALL have no sudo rights and no interactive shell. An SSH session for a deploy key SHALL only reach the skatelet gateway.

#### Scenario: Shell access refused
- **WHEN** a deploy key opens an SSH session requesting a shell or an arbitrary command
- **THEN** no shell runs, and the command is handled only as a gateway request (which fails if it isn't one)

#### Scenario: Sudo refused
- **WHEN** any process running as the deploy account runs `sudo`
- **THEN** sudo denies it

#### Scenario: Forwarding refused
- **WHEN** a deploy key session requests port forwarding, agent forwarding or a PTY
- **THEN** sshd refuses the request

### Requirement: Gateway accepts only deploy operations
The gateway SHALL accept only these operations: apply, delete, get/info, logs, cordon, uncordon, and create job. Anything else SHALL be rejected with an error.

#### Scenario: Internal operation unreachable
- **WHEN** a deploy session asks the gateway to set peers, change routes, sync IPVS, edit DNS records or run an OCI hook
- **THEN** the request is rejected and no host state changes

### Requirement: The skate namespace is admin-only
The gateway SHALL reject apply, delete and create-job requests that target the `skate` namespace, in any document of a manifest, pod template label or Namespace object. Resources in `skate` SHALL be applied through the admin path.

#### Scenario: Multi-document apply touching skate
- **WHEN** a deploy session applies a manifest where one document targets namespace `skate`
- **THEN** the whole request is rejected and audited, and nothing in it is applied

#### Scenario: Cluster manifests use the admin path
- **WHEN** an admin applies a ClusterIssuer in namespace `skate`
- **THEN** the client sends it through the password-authenticated admin path, not the gateway

### Requirement: Deploy commands report rejection
A deploy command SHALL exit non-zero when any node rejects or fails any of its operations, after printing each failure.

#### Scenario: Admission rejection fails the command
- **WHEN** `skate apply` sends a pod that a node's admission rejects
- **THEN** the rejection is printed and `skate apply` exits non-zero

### Requirement: Idle deploy sessions end promptly
A deploy SSH session that sends no gateway request SHALL end with an error within a bounded time rather than holding a connection.

#### Scenario: Login without a request
- **WHEN** a client connects as the deploy user and sends nothing
- **THEN** the session ends within seconds with a message that a skate client was expected, and no gateway connection is opened

### Requirement: No deploy operation yields host root
No combination of gateway operations SHALL let the caller run arbitrary commands as root, write arbitrary host files, change host routing, or change cluster DNS outside skate's own management of admitted resources.

#### Scenario: Resource name cannot inject unit content
- **WHEN** a deployer applies a CronJob or Service whose name contains a newline or systemd directive text
- **THEN** the request is rejected before any unit file is written

#### Scenario: Output paths are not caller-controlled
- **WHEN** a deploy request includes any file path parameter
- **THEN** the node ignores it or rejects the request; it never writes to a caller-chosen path

### Requirement: Resource names are validated
The node SHALL reject any namespace or resource name that is not a valid DNS-1123 label or subdomain.

#### Scenario: Invalid name rejected
- **WHEN** a manifest's `metadata.name` contains `/`, whitespace, uppercase letters or control characters
- **THEN** the request is rejected with an error naming the invalid field

### Requirement: Secret values are not readable on the deploy path
Responses to deploy-path requests SHALL NOT contain Secret `data` or `stringData` values. Secret names, keys and change detection SHALL keep working.

#### Scenario: Get secret omits values
- **WHEN** a deployer lists or gets a Secret
- **THEN** the response includes its name and keys, with every value empty

#### Scenario: Unchanged secret not reapplied
- **WHEN** a deployer applies a Secret identical to one already on the node
- **THEN** the change is detected as unchanged, as before

### Requirement: Deploy requests are audited with deployer identity
Every gateway request SHALL produce an audit record on the node. The record SHALL contain the deployer identity bound to the SSH key used, the operation, the target resources and the outcome.

#### Scenario: Rejected request is audited
- **WHEN** deployer `ci` applies a pod that admission rejects
- **THEN** the node's journal holds a record naming `ci`, the operation, the pod and the rejection

### Requirement: Protocol version mismatch fails clearly
A client and gateway with incompatible protocol versions SHALL fail at the start of the session, with an error naming both versions. No operation SHALL run.

#### Scenario: Old client against new node
- **WHEN** a client from before this change connects to an upgraded node
- **THEN** the session fails immediately with an error telling the user to upgrade the client

### Requirement: No resident privileged daemon
Nodes SHALL NOT run a long-lived skate process. Privileged gateway processes SHALL exist only while serving a connection.

#### Scenario: Idle node has no gateway process
- **WHEN** no client is connected to a node
- **THEN** no skatelet gateway process is running on it
