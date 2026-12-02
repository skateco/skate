# node-upgrades Specification

## Purpose

Lets operators upgrade a node's skatelet to the version distributed with the Skate CLI they are using, including matching prerelease builds.

## Requirements

### Requirement: Upgrade node skatelet to the running CLI version
When no local skatelet binary is supplied, node upgrade and node creation SHALL download and install the skatelet asset for the running Skate CLI's exact release version.

#### Scenario: Upgrade using a prerelease CLI
- **GIVEN** a published prerelease matching the running CLI version has a skatelet asset for the node platform
- **WHEN** an operator upgrades a node without specifying a local skatelet binary
- **THEN** the node receives the skatelet asset from that matching prerelease

#### Scenario: Matching release or asset is unavailable
- **WHEN** no published release or platform asset matches the running CLI version
- **THEN** the upgrade fails with an actionable error and does not silently install a skatelet from a different release

#### Scenario: Create a node using a prerelease CLI
- **GIVEN** a published prerelease matching the running CLI version has a skatelet asset for the node platform
- **WHEN** an operator creates a node without specifying a local skatelet binary
- **THEN** the node is provisioned with the skatelet asset from that matching prerelease

### Requirement: Use an explicitly supplied local skatelet binary
When an operator supplies a local skatelet binary, node upgrade SHALL install that binary instead of downloading a release asset.

#### Scenario: Upgrade with a local binary
- **WHEN** an operator upgrades a node with a local skatelet binary path
- **THEN** the node receives the supplied binary regardless of the running CLI release version
