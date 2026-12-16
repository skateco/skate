# Tasks

## 1. Node address

- [x] 1.1 Add `NodeSpec::node_address` and make setup write `/var/lib/skate/node_address`; verify with the setup tests for one and two network cards

## 2. DNS record

- [x] 2.1 Use the node address for a pod whose infra container has `NetworkMode` `host`; verify with unit tests for a skate pod, a host-network pod and a pod on another network
- [x] 2.2 Read the node address next to the dns directory; verify with a unit test for a missing and a present file

## 3. Docs

- [x] 3.1 Document host-network backends in `README.md` and the upgrade steps in `UPGRADING.md`

## 4. Cluster check

- [x] 4.1 On a 3-node cluster, with a record added by hand, reach a host-network backend through a Service IP from every node and from pods on every node
- [ ] 4.2 After the release, check that the hook writes the record, move Home Assistant to the host network and reach it through its Ingress
