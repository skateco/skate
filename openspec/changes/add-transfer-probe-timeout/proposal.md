# Proposal

## Why

`skate create node` and `skate upgrade node` probe the node's transfer rate at the end, silently. On a slow or stalled link the 32 MiB transfer can take a long time, and the command just appears to hang with no hint of why. The probe is only an estimate for volume moves, so it shouldn't hold up provisioning.

## What Changes

- Before probing during `skate create node` / `skate upgrade node`, print a line saying the transfer-rate probe is starting (which node, against which reference).
- Bound the transfer part of that probe to 10 seconds. On timeout, print a warning that the probe was abandoned and suggest running `skate cluster probe-transfer --node <name>` later; the node keeps its previous rate (or none) and the command still succeeds.
- Add `--skip-transfer-probe` to both `skate create node` and `skate upgrade node` to skip the probe entirely.
- `skate cluster probe-transfer` is unchanged: no timeout, since running it is the explicit request to measure.

## Capabilities

### New Capabilities
- `transfer-probe`: how and when the CLI measures a node's transfer rate during node creation and upgrade, including progress reporting, the time bound and opting out.

### Modified Capabilities
<!-- none: node-upgrades covers skatelet version matching only -->

## Impact

- `src/transfer_probe.rs`: start message, optional timeout around the transfer, timeout message.
- `src/create/node.rs`, `src/upgrade.rs`: new `--skip-transfer-probe` flag; pass the 10 s bound.
- `src/cluster.rs`: unchanged behaviour (no bound).
- `README.md`: document the time bound and the flag.
