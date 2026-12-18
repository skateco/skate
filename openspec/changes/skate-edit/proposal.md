# Proposal

## Why

To change one resource, users must export it with `skate get -o yaml --neat`, edit the file, and apply it again. `kubectl edit` does these steps in one command. Skate has no such command.

## What Changes

- Add `skate edit <kind> <name> [-n <namespace>]`, which also accepts `<kind>/<name>`.
- The command reads the resource from the cluster, opens it in `$KUBE_EDITOR`, `$EDITOR` or `vi`, and applies the saved file through the same path as `skate apply`.
- A Secret shows its real values, base64-encoded in `data`. The command reads them over the admin credential.

## Capabilities

### New Capabilities
- `resource-edit`: Edit one stored resource in an editor and apply the result.

### Modified Capabilities

## Impact

- Adds `src/edit.rs` and one `Commands` variant in `src/skate.rs`.
- Editing a Secret asks for the sudo password, as `skate get secret --show-values` does.
- No change to the skatelet or to the node protocol.
