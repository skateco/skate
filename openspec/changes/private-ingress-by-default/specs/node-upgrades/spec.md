## ADDED Requirements

### Requirement: Verify stored routes during node upgrade
Node upgrade SHALL warn that stored Ingress class names take effect, regenerate application routes from node-held policies and verify activation before reporting success. It SHALL NOT import legacy allowlists.

#### Scenario: Missing class on upgrade
- **WHEN** a node upgrades before its classes have been provisioned
- **THEN** unresolved sites deny application traffic until their policies are installed

#### Scenario: Activation fails
- **WHEN** the node cannot render, validate or activate the regenerated configuration
- **THEN** upgrade fails with the affected node and remediation guidance and warns that previous routes may still be public

#### Scenario: An older CLI omits the ingress policy
- **WHEN** a node receives a setup spec without an ingress policy
- **THEN** it rejects the spec before changing the installed policy

#### Scenario: Reconfigure peers while ingress is unavailable
- **WHEN** routine peer reconfiguration cannot activate the desired routes
- **THEN** setup reports a warning and schedules a retry without failing the peer change
