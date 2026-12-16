# Tasks

## 1. Keys and checks

- [x] 1.1 Add `src/host_key.rs`: parse, encode, fingerprint, fetch, known_hosts lookup, `decide`; unit tests for each acceptance rule
- [x] 1.2 Add `Node.host_key` to the config and carry it through `with_cluster_defaults`
- [x] 1.3 Check the pinned key in `RealSsh::connect`, replace a refused key's error with both fingerprints, warn once for unpinned nodes; test against a local russh server

## 2. Pinning

- [x] 2.1 Add `SshManager::fetch_host_key` (default `None`), real implementation in `RealSshManager`
- [x] 2.2 Pin in `skate create node` before the first login, with `--host-key-fingerprint`
- [x] 2.3 Add `skate cluster pin-host-keys` with `--node`, `--replace`, `--host-key-fingerprint`, `-y`; unit tests with a key-presenting `SshManager`

## 3. Node to node

- [x] 3.1 Add `SendTarget.host_key` (optional, omitted when unset) and `DeployEndpoint.host_key`; fill them in volume moves and transfer probes
- [x] 3.2 Replace `AnyHostKey` with `PinnedHostKey`; tests that a matching, an unpinned and a different target key behave as specified

## 4. Docs and checks

- [x] 4.1 README "Node host keys" section
- [x] 4.2 `cargo test --lib`, `cargo clippy --all-targets` (no new warnings), `cargo fmt`
- [ ] 4.3 e2e on `sind`: create a cluster, check `host_key` is pinned, apply, and run a volume move
