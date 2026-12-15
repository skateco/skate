# Tasks

## 1. Local route for the virtual IP range

- [x] 1.1 In `src/skatelet/ipvs.rs`, make `sync_all` check the local route for `10.30.0.0/16` and add it on `lo` when it is missing; verify with unit tests that a missing route is added and a present route is left alone
- [x] 1.2 Make a failure of the route commands log an error and not stop the keepalived sync; verify with a unit test that uses a failing `ip`

## 2. The `skate-services` nftables table

- [x] 2.1 Make the node-port table code a shared function that applies any skate-owned table; verify that the existing node-port tests pass unchanged
- [x] 2.2 Render the `skate-services` tables (marks in prerouting and output, masquerade in postrouting, and the ARP drop) and apply them each sync when it changed or is missing; verify with unit tests for the rendered text, for a missing table and for a failing `nft`
- [x] 2.3 Exclude `10.30.0.0/16` from the node-port mark rules; verify with the updated node-port render test

## 3. Docs

- [x] 3.1 Document in `README.md` how pods reach Services, the new tables, the mark bits, and which address the backends see
- [x] 3.2 Add an `UPGRADING.md` section with the change and the rollback commands

## 4. Integration checks on Lima

- [x] 4.1 Build the aarch64 skatelet with `hack/lima-build` and create a two-node cluster with `DRIVER=lima hack/clusterplz create`
- [x] 4.2 From a pod on node A, connect to Services with backends on node B only, on node A only, and on both; verify each succeeds and that repeated requests reach several backends
- [x] 4.3 Verify that the node and the ingress reach a Service, and that a NodePort Service still works
- [x] 4.4 Verify that pod access works after a node reboot and after a Service delete and create
- [x] 4.5 Delete the VMs and stop the builder VM
