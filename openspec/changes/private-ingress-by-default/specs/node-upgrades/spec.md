## ADDED Requirements

### Requirement: Migrate existing Ingresses on upgrade
Node upgrade SHALL warn about the change to private defaults before activation, install the effective cluster settings and regenerate all stored Ingress routes on the node. It SHALL verify activation on both ports before reporting success. Prior public reachability SHALL NOT imply an exception.

#### Scenario: Upgrade without configuration
- **GIVEN** a previously public Ingress with no explicit source ranges
- **WHEN** its node upgrades without a cluster override
- **THEN** the existing route uses the built-in private ranges without a manifest reapply

#### Scenario: Preserve explicitly public access
- **WHEN** an operator sets the cluster default to both all-address CIDRs before upgrade
- **THEN** existing routes without overrides remain public and narrower overrides remain in force

#### Scenario: Migration cannot activate
- **WHEN** the node cannot render, validate or activate the migrated configuration
- **THEN** upgrade fails with the affected node and remediation guidance and warns that previous routes may still be public

#### Scenario: An older CLI omits the ingress policy
- **WHEN** a node receives a setup spec without an ingress policy
- **THEN** it rejects the spec before changing the installed policy

#### Scenario: Reconfigure peers while ingress is unavailable
- **WHEN** routine peer reconfiguration cannot activate the desired routes
- **THEN** setup reports a warning and schedules a retry without failing the peer change
