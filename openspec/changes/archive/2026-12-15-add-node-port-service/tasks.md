# Tasks

## 1. Scheduler: types, validation and allocation

- [x] 1.1 In `plan_service`, reject a Service type other than none, `ClusterIP` and `NodePort`, and reject a non-TCP port on a NodePort Service. Verify with unit tests in `src/scheduler.rs` for `LoadBalancer`, `ExternalName` and a UDP port.
- [x] 1.2 Collect the node ports of all other Services on all nodes, and copy this Service's stored node ports (matched by `name`, else by `port`) into ports without a `nodePort`. Do this before hashing. Verify with a unit test: an unchanged re-apply is Unchanged on every node.
- [x] 1.3 Give each remaining port the lowest free port in `30000-32767`, and reject an out-of-range port, a port that another Service uses, a duplicate port and a full range. Verify with unit tests for each case and for an error that names the other Service.
- [x] 1.4 Warn, and name the node, when a NodePort Service goes to a node whose skatelet does not list `node-ports` in `SystemInfo.features`. Verify with a unit test for a mixed-version cluster.
- [x] 1.5 Keep `type` and `nodePort` in the `--neat` export and in the manifest hash. Verify with a test in `src/supported_resources.rs` that the export has `nodePort` and no `clusterIP`.

## 2. skatelet: keepalived and nftables

- [x] 2.1 Add a `virtual_server fwmark <0x4000 | (port - 30000)>` block for each node port to `keepalived-service.conf`, with the same real servers as the cluster IP. Include the node ports in the change hash. Verify with unit tests in `src/skatelet/ipvs.rs`: a node-port change rewrites the file and reloads once, and no change does not reload.
- [x] 2.2 Render the `ip skate-nodeports` table (prerouting and output mark rules, postrouting masquerade) from all stored Services. Verify with a snapshot unit test of the rendered text for zero, one and two node ports.
- [x] 2.3 In `sync_all`, apply the table with `nft -f` when its hash changes or `nft list table` fails, and delete the table when no node port is left. Log an error and keep the keepalived sync when `nft` fails. Verify with unit tests on the recorded `ShellExec` commands.
- [x] 2.4 Verify with a unit test that deleting a Service, or changing it to `ClusterIP`, removes its node-port block and its rule at the next sync.

## 3. Node packages

- [x] 3.1 Add `nftables` to the apt and dnf install lists in `src/node_spec.rs`. Verify with the existing node spec unit tests.

## 4. CLI output

- [x] 4.1 Add the type, the node ports and the protocols to `ServiceSummary`, and add a `TYPE` column with `port:nodePort/TCP` to `skate get services`. Verify with unit tests in `src/api/network.rs` and `src/get/service.rs`.

## 5. Docs

- [x] 5.1 Describe NodePort Services, the port range, the source-address change, the firewall ports and the mark bits in `README.md`. Describe the `nftables` package and the rollback step in `UPGRADING.md`. Add a NodePort example to `hack/test-service.yaml`.

## 6. Integration checks

- [x] 6.1 Run `cargo fmt`, `cargo clippy` and `cargo test --lib`, and fix any failures.
- [x] 6.2 On a 2-node sind or lima cluster, apply a NodePort Service whose only pod runs on node B. Verify that a client outside the cluster gets a reply through node A's address, and that the port closes after a change to `ClusterIP`.
