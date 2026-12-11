# Proposal

## Why

Nothing stops two people (or CI and a developer) applying the same object at once. Each client refreshes the cluster state, works out the next generation from it, and writes to the nodes; both can pick the same generation with different content, and each node keeps whichever write reached it last. The catalogue (`ClusterState::catalogue`, `src/state/state.rs`) treats copies with the same generation as identical, so the nodes disagree and nothing says so: `skate get` shows whichever node it read first, and a later apply can leave the nodes at different generations.

This change only detects and repairs the divergence. Preventing it (a cluster-wide apply lease through the gateway, and a compare-and-set on the node) is a separate change, since it needs a protocol bump.

## What Changes

- Two copies of an object at the same generation whose content hashes differ are a conflict (`ConflictReason::Diverged`), and every command that reads the catalogue warns about it, naming the nodes and suggesting the object be applied again.
- The most recently written copy is taken as the latest, so which copy `get` shows no longer depends on node order.
- Applying any of the diverged contents again keeps the shared generation: nodes holding that content are unchanged and the rest are clobbered to it. Applying new content goes to the next generation on every node. Either way the nodes end up agreeing on content and generation.

## Capabilities

### New Capabilities
- `object-consistency`: how copies of an object on different nodes are compared and reconciled.

### Modified Capabilities
<!-- none -->

## Impact

- CLI: `src/state/state.rs` (catalogue), `src/scheduler.rs` (`generation_for`).
- No protocol or skatelet change.
