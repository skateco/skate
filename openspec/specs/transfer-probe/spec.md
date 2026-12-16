# transfer-probe Specification

## Purpose

Defines how the skate CLI measures a node's transfer rate as part of creating or upgrading a node, so the measurement never makes those commands appear stuck and can be skipped.

## Requirements

### Requirement: Announce the transfer probe
When `skate create node` or `skate upgrade node` probes a node's transfer rate, the CLI SHALL print a line before the probe starts naming the node being probed and the node it sends to.

#### Scenario: Probe starts during node creation
- **WHEN** `skate create node --name n2 ...` reaches the transfer-rate probe against reference node `n1`
- **THEN** the CLI prints a line saying it is probing node `n2`'s transfer rate to `n1` before any data is sent

#### Scenario: Probe not needed on upgrade
- **WHEN** `skate upgrade node n2` runs and `n2`'s rate is less than a week old
- **THEN** no probe runs and no probe start line is printed

### Requirement: Bound the probe transfer during node creation and upgrade
During `skate create node` and `skate upgrade node`, the probe's data transfer SHALL be abandoned if it has not finished within 10 seconds. The command SHALL then print a warning that recommends running `skate cluster probe-transfer --node <name>` at another time, keep the node's previously saved rate (or none), and still succeed.

#### Scenario: Transfer exceeds 10 seconds
- **WHEN** the probe transfer during `skate upgrade node n2` has not completed after 10 seconds
- **THEN** the probe is stopped, a warning tells the user to run `skate cluster probe-transfer --node n2` at another time, the saved config for `n2` is unchanged, and the command exits successfully

#### Scenario: Transfer finishes in time
- **WHEN** the probe transfer during `skate create node` completes within 10 seconds
- **THEN** the measured rate is printed and saved as before

### Requirement: On-demand probe is not time-bounded
`skate cluster probe-transfer` SHALL NOT apply the 10-second bound; it runs each probe to completion or failure.

#### Scenario: Slow link with the explicit command
- **WHEN** `skate cluster probe-transfer --node n2` runs and the transfer takes 30 seconds
- **THEN** the probe completes and the measured rate is saved

### Requirement: Skip the probe on request
`skate create node` and `skate upgrade node` SHALL accept `--skip-transfer-probe`. When it is given, the command SHALL NOT probe the node's transfer rate and SHALL leave any saved rate unchanged.

#### Scenario: Create a node without probing
- **WHEN** `skate create node --name n2 ... --skip-transfer-probe` runs
- **THEN** the node is created, no probe runs, and no transfer rate is saved for `n2`

#### Scenario: Upgrade a node with a stale rate without probing
- **WHEN** `skate upgrade node n2 --skip-transfer-probe` runs and `n2`'s rate is over a week old
- **THEN** no probe runs and `n2`'s saved rate is unchanged
