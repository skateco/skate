# Spec Delta

## MODIFIED Requirements

### Requirement: Streaming and body requests end their session
A request that reads further input or streams until stopped (logs, volume import, volume send, transfer probe, lease) SHALL be the last request of its session.

#### Scenario: Logs after an apply
- **WHEN** a session sends an apply and then a logs request
- **THEN** both are handled and the session ends after the logs request

#### Scenario: Lease
- **WHEN** a session sends a lease request
- **THEN** the session holds the lease until it ends, and nothing it sends is read as a request

### Requirement: Protocol version
The hello SHALL carry protocol version 3. A gateway SHALL reject a hello with another version, and the CLI SHALL report it, as for any version mismatch today.

#### Scenario: Old CLI, new node
- **WHEN** a CLI speaking version 2 connects to an upgraded node
- **THEN** the request fails with a protocol version mismatch naming both versions
