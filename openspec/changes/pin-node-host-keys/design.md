# Design

## Context

All CLI SSH connections go through `RealSsh::connect` (async-ssh2-tokio 0.10), for both
the deploy and admin users. Node-to-node volume sends use russh 0.52 directly in the
skatelet gateway (`RusshConnector`). Both libraries can check a server key: async-ssh2-tokio
through `ServerCheckMethod::PublicKey(base64)`, and russh through `Handler::check_server_key`.
Neither exposes the key a connection saw, so reading a key to pin it needs its own handshake.

## Goals / Non-Goals

**Goals:** every connection to a pinned node checks its key; new nodes are pinned on
creation; existing clusters keep working and can be pinned; a reinstalled node can be
re-pinned deliberately.

**Non-Goals:** SSH host certificates (a CA signing node keys); using known_hosts as the
store; checking keys for connections skate doesn't make (the user's own `ssh`).

## Decisions

### D1. Pinned in the cluster config, not known_hosts
The key is stored on the node entry (`host_key: ssh-ed25519 AAAA...`). It travels with
the config, so a developer given the config gets the keys too, and it doesn't depend on
how known_hosts entries are hashed or which port and host alias they use. known_hosts is
still consulted when pinning (D3).
- Alternative, `ServerCheckMethod::DefaultKnownHostsFile`: each developer's first
  connection decides, entries vary by alias and port, and the skatelet on a source node
  has no known_hosts for the target. Rejected.

### D2. Reading a key: a separate handshake that stops at the key
`host_key::fetch` connects with russh and a handler that records the key and returns
`false`, ending the handshake before any login. Both libraries use russh's default
preferred host-key algorithms, so the key read is the key later connections negotiate.
If the address is intercepted between the read and the login, the login's own check
refuses it, so the extra connection adds no window.

### D3. Which key to pin
`host_key::decide` is the one rule for `create node` and `pin-host-keys`:
1. Pinned and matching: keep. Pinned, different and no `--replace`: refuse.
2. With `--host-key-fingerprint`: only a key with that SHA256 fingerprint.
3. Else a key `~/.ssh/known_hosts` lists for the host is pinned without asking; a
   different listed key is refused.
4. Else the fingerprint is shown and the user confirms. `create node` without a terminal
   accepts and says so (like `StrictHostKeyChecking=accept-new`), so scripts, `sind` and
   the e2e suite keep working; `pin-host-keys` asks unless `-y`.

### D4. Unpinned nodes are warned about, not pinned implicitly
A node without `host_key` is connected as before, with one warning per node per command
naming `skate cluster pin-host-keys`. Commands don't write the config behind the user's
back, and the user chooses when (and on which network) the first read happens. Failing
hard would break every existing cluster on upgrade.
- Alternative, pin automatically on the next connection: protects users who never run
  the command, but needs every command to know and write the config path, and pins
  silently on whatever network the user happens to be on. Rejected.

### D5. Node-to-node: the CLI passes the key
`SendTarget` gains `host_key: Option<String>` (`serde(default, skip_serializing_if)`).
The CLI fills it from the target's config through `DeployEndpoint`. The source's
`PinnedHostKey` handler accepts only that key, and records a refused one's fingerprint
for the error. With no pinned key the target is accepted, matching the CLI.

No `VERSION` bump: the field is left out for unpinned targets, so old skatelets keep
working with unpinned clusters. For a pinned target an old skatelet rejects the request
with an unknown-field error (`deny_unknown_fields`), so it never silently skips the check.

### D6. Clear mismatch errors
async-ssh2-tokio reports a refused key as a generic error. When a connection to a pinned
node fails, `RealSsh::connect` reads the presented key (D2) and, if it differs, replaces
the error with one naming both fingerprints and `pin-host-keys --node NAME --replace`.

## Risks / Trade-offs

- [First contact is still trust-on-first-use] → `--host-key-fingerprint` and known_hosts
  give a way to verify; the README recommends sharing configs with keys pinned.
- [`peer_host` reaches a different sshd than `host` (eg a bastion)] → the source would see
  another key and refuse the move. Unusual, since both should reach the node's own sshd;
  the error names both fingerprints.
- [Volume move to a pinned node with an old source skatelet fails] → README notes it;
  upgrading nodes with skate is already required.
- [Warnings on every command until pinned] → intended pressure; one line per node.
