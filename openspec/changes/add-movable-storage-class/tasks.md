# Tasks

Requires `add-local-storage-class` to be implemented first.

## 1. Class

- [x] 1.1 Add the built-in `skate-movable` class, and parse `moveMargin`, `compression` and `allowMove` from StorageClasses with `provisioner: skate-movable`. Verify with unit tests for defaults and overrides; with `allowMove: "false"` placement behaves like `skate-local`.

## 2. Scoring

- [x] 2.1 Add a `VolumeLocality` score plugin: full points for the home node, points reduced by the estimated move time (size divided by the expected rate, using the last measured rate between the nodes from the PVC record, or a conservative default) for the others. Verify with plugin unit tests.
- [x] 2.2 In `plan_pod`, for `skate-movable` PVCs, keep the home node unless the best eligible node beats it by more than `moveMargin`. Treat cordoned or `nodeSelector`-excluded home nodes as ineligible. Verify with scheduler tests: within margin stays, beyond margin moves, cordoned moves, `nodeSelector` change moves.
- [x] 2.3 Fail the pod, creating nothing elsewhere, when the home node is missing from the refreshed state. Verify with a scheduler test.
- [x] 2.4 Probe each node's transfer rate against the fastest other node (gateway `transfer-probe` and `probe-sink`), store it in the cluster config, and estimate unmeasured moves at the slower of the two nodes' rates. Probe from `skate create node`, from `skate upgrade node` when the rate is over a week old, and with `skate cluster probe-transfer`; a failed probe only warns. Verify with unit tests for the gateway ops, the reference choice, the age check, the probe's signing, and the estimate, and an e2e run of `skate cluster probe-transfer`.

## 3. Move operation

- [x] 3.1 Add a Move operation type carrying PVC, source, target, size and estimated time, and print it in `--dry-run` and apply output. Verify with scheduler output tests.
- [x] 3.2 Add a gateway volume-import operation for the deploy identity. It accepts only a PVC whose planned move targets this node, and imports a zstd stream into a new volume. Verify with gateway tests for allowed, wrong-target and malformed-stream cases.
- [x] 3.3 Add a gateway `volume-send` operation for the deploy identity: accept only PVCs whose home node is this node, export and compress the volumes, connect with russh to the target's deploy user, relay the login's one sign request to the client as an event frame and read its reply from the session input, and stream each volume to volume-import. With `check_only`, only check the target's SSH port answers. Verify with gateway tests using mocked podman and SSH.
- [x] 3.4 Add the CLI signer: answer the sign request relayed on the `volume-send` session, signing exactly once, only for a request naming the move's target and only an SSH userauth request for the deploy user with an offered key, using the deploy key from its key file or the user's ssh-agent. Verify with unit tests: second request refused, wrong target refused, non-login data refused, agent-backed key works.
- [x] 3.5 Run a move from the CLI: check the source can reach the target, stop the pod on the source, run volume-send, start the pod on the target, then update the home node on every node's PVC record and add the source to its stale copies (`skate.io/stale-copies`). On failure (including the target being unreachable), leave no partial volume on the target and restart on the source. Verify with tests using mocked node clients for success and each failure point.
- [x] 3.6 Run moves one after another after all other operations, continue past failures, and report each outcome. Verify with a scheduler test where one of three moves fails and a second run plans only that one.
- [x] 3.7 Record each move's measured rate on the PVC record. Verify with a unit test.

## 4. Stale copies

- [x] 4.1 Show stale copies, with node and age, in `skate get pvc` and `skate describe pvc`, and add a command to remove one. Verify with lister and delete tests, and document it in the README storage section.

## 5. Integration

- [x] 5.1 Add an e2e test: apply a pod with a `skate-movable` PVC, write data, cordon its node, reschedule, and check the pod runs on another node with its data writable and a stale copy listed. Verify with `cargo test --test e2e_test`.
- [x] 5.2 Document `skate-movable`, the margin, and what to expect from moves (downtime equals transfer time) in the README storage section.
