# Proposal

## Why

Pods on the `skate` network cannot resolve `<svc>.<ns>.svc.cluster.skate` or `<name>.<ns>.pod.cluster.skate`. Podman copies the host's upstream resolver into each pod, because the network has `dns_enabled: false` and the host uses systemd-resolved. coredns serves the cluster zones only on `127.0.0.1:5053` of the host, and a pod cannot reach that address. A Grafana pod could not reach `prometheus.monitoring.svc.cluster.skate` for this reason.

## What Changes

- Each node gets a fixed cluster DNS address, `169.254.53.53`, on a dummy interface `skate-dns`. A new oneshot unit, `skate-dns.service`, adds the interface and the address at boot, before podman starts the pods.
- coredns also listens on `169.254.53.53:53`. It answers `svc.cluster.skate` and `pod.cluster.skate` with the same answers as port 5053. It forwards all other names to the resolvers in the host's `/etc/resolv.conf`, which it mounts read-only.
- `containers.conf` sets `dns_servers = ["169.254.53.53"]`, so every new container, on the skate network or the host network, uses coredns.
- The default admission policy lets the `skate` namespace mount `/etc/resolv.conf` read-only.
- The dnsmasq drop-in adds `bind-dynamic` and `except-interface=skate-dns`, so a dnsmasq on the node does not hold port 53 on the cluster DNS address.
- A pod `dnsConfig.nameservers` list comes after the cluster address. Podman adds it to the `containers.conf` servers.

## Capabilities

### New Capabilities
- `cluster-dns`: how pods and nodes resolve cluster names (`*.cluster.skate`) and public names.

### Modified Capabilities

None.

## Impact

- Node spec: `src/node_spec.rs`, `src/resources/containers.conf`, new `src/resources/skate-dns.service`, `testdata/node-spec/*.json`.
- coredns manifest: `manifests/coredns.yaml`, `src/create/node.rs` (`template_coredns_manifest`).
- Policy: `src/resources/default-policy.yaml`, `src/admission/policy.rs` tests.
- Docs: `UPGRADING.md`, README DNS section.
- Existing nodes converge with `skate upgrade node`, then `skate create cluster-resources`. Existing pods keep the old resolver until podman creates them again.
