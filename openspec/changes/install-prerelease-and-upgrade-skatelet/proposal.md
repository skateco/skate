# Proposal

## Why

Contributors and operators need to try Skate prereleases without manually locating release assets. When using a prerelease CLI, nodes should be upgradeable to the skatelet built for that same release so the cluster can exercise matching client and node code.

## What Changes

- Provide a documented way to select and install a prerelease Skate release using the existing release distribution flow.
- Let `skate upgrade node` select the skatelet asset for the running CLI's release, including prereleases, while retaining a clear path to the stable release behavior when appropriate.
- Report missing or incompatible release assets as actionable errors rather than silently installing a mismatched skatelet.

## Capabilities

### New Capabilities

- `release-installation`: Select and install stable or prerelease Skate releases.
- `node-upgrades`: Upgrade a node's skatelet to a release compatible with the invoking Skate CLI.

### Modified Capabilities

None.

## Impact

This affects `hack/install-skate.sh` and `hack/install-skatelet.sh`, GitHub release lookup in `src/github.rs` and `src/node_client.rs`, the `skate upgrade node` flow in `src/upgrade.rs`, and release installation and upgrade documentation. The existing explicit local skatelet binary option remains useful for development builds.
