# Proposal

## Why

Protocol 3 added three safety nets: pinned SSH host keys, warnings when copies of an object diverge at one generation, and a cluster write lease. The CLI prints the first two as warnings on stderr, which `skate ui` users never see, and the UI's actions take the lease but keep going if it is lost part way. `skate rollout restart` has the same gap.

## What Changes

- The overview's needs-attention list names objects whose copies disagree between nodes (diverged at one generation, or behind on some nodes), linking to the object's page and saying to apply it again.
- It names the nodes of the shown cluster that have no pinned SSH host key, and says to run `skate cluster pin-host-keys`.
- The UI reads object copies without printing the catalogue's stderr warnings on every render.
- UI actions check the write lease before each change, and restart and drain stop scheduling once the lease is lost, as `skate apply` does. `skate rollout restart` does the same.

## Capabilities

### Modified Capabilities
- `web-ui`: Needs attention, Everyday actions.

## Impact

- `src/api/overview.rs`, `src/ui.rs`, `src/ui/views.rs`, `src/ui/actions.rs`, `src/api/actions.rs`, `src/rollout.rs`, `src/state/state.rs` (`quiet_catalogue`).
- No protocol or skatelet change.
