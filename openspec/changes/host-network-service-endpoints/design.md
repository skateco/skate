# Design

## D1: The node address in a file

The DNS hook runs as `skatelet dns add` from the OCI poststart hook and has no node spec. Setup writes the address to `/var/lib/skate/node_address`, next to the `dns` directory. The existing `peer_host` file stays empty when `peer_host` equals `host`, because `skatelet routes` reads empty as "single network card". A separate file keeps that meaning.

## D2: Host network from the infra container

A host-network pod still has an infra container. Its `HostConfig.NetworkMode` is `host`, and it has no `skate` network. The hook already writes records only for the infra container, so the record tag, `enable` and `remove` work unchanged.

## D3: The peer address, not the host address

IPVS on every node sends traffic to the backend address. On a node with two network cards, only `peer_host` is reachable from the other nodes.

## Verified on a 3-node cluster

With a record added by hand for node exporter on one node and a Service on port 9100, the node itself, the other nodes, and pods on all three nodes (also on the backend's node) reached the backend through the Service IP.
