# Proposal

## Why

`skate-local` (from `add-local-storage-class`) pins each pod to its volume's node, so cordoning that node, or wanting a pod somewhere better, leaves it stuck. For planned moves the old node is still up, so skate can copy the volume. That lets volume location be one scheduling factor among several, not a hard pin.

## What Changes

- Add a built-in `skate-movable` StorageClass. Its parameters are `moveMargin` (how much better another node must score), `compression` (default `zstd`) and `allowMove` (default `true`).
- Add a `VolumeLocality` scheduler score. Whenever a pod using a `skate-movable` PVC is recreated (edit, crash, reschedule, `nodeSelector` change, cordon), every eligible node is scored. The home node gets a bonus, and every other node pays a penalty that grows with the estimated move time. The pod moves only if another node beats the home node by more than `moveMargin`. A home node that is cordoned or excluded by `nodeSelector` isn't eligible, so the pod moves.
- A planned move: stop the pod, stream the volume, compressed, directly from the home node to the target over SSH, import it there, start the pod there, and switch the PVC's home node. The source copy is kept, marked stale, until removed with `skate delete` on the stale copy or by a later gc.
- Moves run one at a time. `--dry-run` and the apply output list each move with its volume size and estimated time.
- If the home node is unreachable, the pod isn't created elsewhere. Apply refuses, naming the PVC and its node.
- Applies to `skate apply`, `skate cluster reschedule` and `skate create node`, which all plan pods through the same scheduler.

## Capabilities

### New Capabilities
- `volume-moves`: volume-aware placement scoring, the move margin, the planned move procedure and its failure handling, and the `skate-movable` class.

### Modified Capabilities

## Impact

- Code: the scheduler plugins (new score), `plan_pod` (move operations), a move operation orchestrated by the CLI, a signer in the CLI, a gateway volume-send operation that streams a volume to another node over russh, a gateway volume-import operation, `get` and `describe` for stale copies.
- Depends on `add-local-storage-class`: cluster-wide UID bases make a plain export and import correct, and the PVC record holds the home node.
- The source node authenticates to the target's `skate-deploy` user with the deploy key. The source's gateway relays the login's one sign request to the CLI over the CLI's deploy session, and the CLI signs it. The deploy key never leaves the CLI host, and no node gets a lasting credential for another node. The CLI trusts the source to use the signature for the target it names (design D5).
- Nodes must be able to reach each other over SSH on their `peer_host`. If they can't, the move fails and the pod stays on its home node. There's no relay through the CLI.
- The gateway gains volume-send and volume-import operations.
