# Proposal

## Why

skate never checks a node's SSH host key. The CLI connects with
`ServerCheckMethod::NoCheck` (`src/node_client.rs`), and a node sending a volume to
another accepts any key (`AnyHostKey` in `src/skatelet/gateway/volume_send.rs`). Anyone
who can redirect a node's address (shared Wi-Fi, a compromised router, DNS) can stand in
for the node. They then receive the sudo password, which the admin path writes to stdin,
every Secret value applied, and volume data, and they can feed skate a false cluster state.
The movable-storage design (D5) noted the risk for volume data only.

## What Changes

- Each node in the cluster config gets an optional `host_key` (OpenSSH public key line).
- Every CLI connection to a node with a pinned key checks it, and a mismatch fails with
  both fingerprints and how to re-pin.
- `skate create node` reads and pins the key before its first login: an expected
  `--host-key-fingerprint`, else a key `~/.ssh/known_hosts` lists, else the user confirms
  it (accepted without asking when there's no terminal).
- New `skate cluster pin-host-keys [--node NAME] [--replace] [--host-key-fingerprint FP] [-y]`
  pins existing nodes, and re-pins a reinstalled one.
- A node without a pinned key is still reached, with a warning naming the command.
- Volume moves and transfer probes pass the target's pinned key to the source node
  (`SendTarget.host_key`), and the source refuses a target presenting another key.

## Capabilities

### New Capabilities
- `node-host-keys`: pinning node SSH host keys and checking them on every connection.

### Modified Capabilities
<!-- none -->

## Impact

- `src/host_key.rs` (new): parse, encode, fingerprint, fetch, known_hosts lookup, the pin decision.
- `src/config/config.rs`: `Node.host_key`.
- `src/node_client.rs`: pinned check on connect, clear mismatch error, `DeployEndpoint.host_key`.
- `src/deps.rs`: `SshManager::fetch_host_key` (default `None` for test doubles).
- `src/create/node.rs`: pin before first login, `--host-key-fingerprint`.
- `src/cluster.rs`: `skate cluster pin-host-keys`.
- `src/skatelet/protocol.rs`, `src/skatelet/gateway/volume_send.rs`, `src/volume_move.rs`,
  `src/transfer_probe.rs`: carry and check the target's key.
- `README.md`: "Node host keys" section.
- Protocol: optional field only, no `VERSION` bump.
