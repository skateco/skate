# Spec Delta

## Purpose

Let operators manage shared source networks on the cluster and see which policy each Ingress uses.

## ADDED Requirements

### Requirement: Manage cluster-wide source policies
Skate SHALL support apply, get, edit and delete for cluster-scoped `networking.k8s.io/v1` IngressClass resources. Each class MUST use `spec.controller: skate.io/ingress` and supply a nonempty comma-separated list of IPv4 or IPv6 CIDRs in `metadata.annotations["skate.io/allow-source-ranges"]`. Skate SHALL reject invalid policies before changing stored or active policy.

#### Scenario: Manage a custom class
- **WHEN** an administrator applies class `vpn` with `10.13.13.0/24` and edits it to include `fd00::/64`
- **THEN** every node stores the edited class and `skate get ingressclass` shows its name, both ranges and only internal as default

#### Scenario: Invalid policy
- **WHEN** the controller is unsupported or the ranges are missing, empty or contain an invalid entry
- **THEN** the operation fails with the offending field identified and any previous valid policy remains unchanged

### Requirement: Bootstrap and protect system classes
Skate SHALL create editable classes `internal` and `external` on first node provisioning or explicit cluster resource creation, preserve edits across provisioning and upgrades, and reject every deletion of either name even when unused. The initial `internal` ranges SHALL be `127.0.0.0/8`, `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `::1/128` and `fc00::/7`. The initial `external` ranges SHALL be `0.0.0.0/0` and `::/0`.

#### Scenario: Repeated provisioning
- **WHEN** an operator narrows both classes and reruns cluster resource creation
- **THEN** both classes retain their edited ranges

#### Scenario: Protected deletion
- **WHEN** a caller attempts to delete either protected class by name or manifest with no dependent routes
- **THEN** Skate rejects the operation without deleting a copy or recording a tombstone

#### Scenario: A node joins
- **GIVEN** edited system classes and a custom class used by a route
- **WHEN** a node joins the cluster
- **THEN** it receives the current classes before activating dependent Ingresses and never serves those routes using temporary bootstrap ranges

### Requirement: Delete only unreferenced custom classes
Skate SHALL allow deletion of a custom class only after verifying no Ingress in any namespace references it. A failed reference check SHALL prevent deletion.

#### Scenario: A reference remains
- **WHEN** an operator deletes a class still selected by an Ingress in another namespace
- **THEN** deletion fails and identifies the dependent Ingress

#### Scenario: Last reference removed
- **WHEN** the last dependent Ingress is reassigned and the operator deletes the custom class
- **THEN** the class disappears from all nodes and subsequent attempts to select it fail

### Requirement: Select one class per Ingress
An Ingress SHALL select `spec.ingressClassName` when supplied and otherwise always select `internal`. Class default annotations SHALL be preserved without affecting selection. The CLASS column of `skate get ingress` SHALL show that selection. Skate SHALL reject an explicit empty or unknown class and SHALL NOT grant access via a substitute policy when a class is missing or invalid.

#### Scenario: Implicit and explicit classes
- **WHEN** three Ingresses omit the class, select `external` and select `vpn` respectively
- **THEN** their rows show `internal`, `external` and `vpn` and all their hosts and paths use the corresponding class ranges

#### Scenario: Unresolved reference
- **WHEN** a new Ingress selects an absent class or an existing route loses its stored policy
- **THEN** the new apply fails or the unresolved stored route denies application access, respectively, without falling back to another class

#### Scenario: Divergent class versions
- **WHEN** nodes disagree on the selected class generation or manifest hash
- **THEN** Skate rejects the Ingress apply and identifies the differing nodes

### Requirement: Only class ranges authorize application traffic
Skate SHALL ignore `nginx.ingress.kubernetes.io/whitelist-source-range` on Ingresses, reject the removed cluster setting `ingress.defaultAllowSourceRanges` and perform no automatic conversion of either. Class changes SHALL leave `ingress.metrics` policy independent.

#### Scenario: Legacy override
- **WHEN** an Ingress has a legacy all-address override and its class permits only a LAN
- **THEN** only that LAN is allowed and the override creates no new class

#### Scenario: Removed configuration
- **WHEN** the CLI reads a cluster with `ingress.defaultAllowSourceRanges`
- **THEN** it instructs the operator to delete the unsupported field without importing the ranges

### Requirement: Enforce class updates on all nodes
Skate SHALL reconcile all dependent routes on every node after a class edit without requiring an Ingress reapply or node upgrade. It SHALL check the TCP peer against the selected ranges before application redirects or proxying on ports 80 and 443, ignore forwarded addresses and return 403 for denied peers. HTTP-01 challenges SHALL remain separate.

#### Scenario: Narrow a shared class
- **WHEN** an edit removes IPv6 and permits only one IPv4 subnet
- **THEN** every dependent route rejects excluded peers before redirect or proxy even with forged forwarding headers, allows the subnet and leaves unrelated classes unchanged

#### Scenario: Partial activation
- **WHEN** a node is unreachable or cannot activate the updated policy
- **THEN** Skate identifies the affected node, warns that previous access may persist and does not report cluster-wide success

#### Scenario: Certificate validation
- **WHEN** a denied peer requests a valid HTTP-01 token on port 80
- **THEN** the challenge can succeed without granting access to the application

### Requirement: Safe initialization and replication
Skate SHALL require all configured nodes to advertise ingress-classes-v1 before class writes, Ingress apply or provisioning cluster resources. Seed only when every node has no classes. Show the resulting class and ranges for stored routes before seeding and require correction or explicit acknowledgement of unresolved names.

#### Scenario: Inconsistent peers
- **WHEN** a node joins and existing peers disagree on classes or cannot be reached
- **THEN** provisioning stops before copying policy or activating routes

#### Scenario: Stored class becomes active
- **WHEN** an existing site references external
- **THEN** initialization shows its public ranges before activation

#### Scenario: Unattended initialization
- **WHEN** setup runs with `--accept-ingress-classes` and stored routes
- **THEN** Skate prints the preview without prompting and verifies it again under the write lease before writing

#### Scenario: Legacy node file
- **WHEN** reconciliation reads old node settings before setup replaces them
- **THEN** it ignores obsolete ranges and denies routes with missing classes

### Requirement: Recover failed changes
Skate SHALL validate class policy before storage and staged configuration before activation. With a running proxy Skate SHALL reject failed staged validation before committing a class edit. Skate SHALL retry pending activation even on identical reapply and check references on all nodes before any custom deletion.

#### Scenario: Proxy unavailable
- **WHEN** a node with existing routes accepts a valid class edit while its proxy is stopped
- **THEN** it stores the desired policy, reports pending activation and retries staged validation and activation when the proxy returns

#### Scenario: Partial delete or reload
- **WHEN** a node fails after successful preflight
- **THEN** the command reports the node and retry after repair converges all nodes
