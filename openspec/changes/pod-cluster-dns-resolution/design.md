# Design

## Context

- The coredns DaemonSet runs with `hostNetwork` in the `skate` namespace. Its Corefile is the same on every node. `src/create/node.rs` renders it from `manifests/coredns.yaml`.
- The `svc.cluster.skate:5053` and `pod.cluster.skate:5053` blocks bind `lo` only. The host reaches them through the systemd-resolved or dnsmasq drop-in.
- The skate network has `dns_enabled: false`, so aardvark-dns does not run. netavark creates the `podman1` bridge and the gateway address (`20.x.0.1`) only when the first container joins the network. It removes them when the last container leaves.
- systemd-resolved listens on `127.0.0.53:53` and `127.0.0.54:53`. A standalone dnsmasq listens on the wildcard address unless it uses `bind-interfaces` or `bind-dynamic`.

## Goals / Non-Goals

**Goals:**
- One resolver address that every pod on every node can use.
- The same Corefile and the same container configuration on all nodes.
- coredns can bind its address at boot, before any pod is on the skate network.

**Non-Goals:**
- A DNS search domain. Short names such as `web.demo` stay unresolved.
- Changes to the host's own resolution of `cluster.skate`.

## Decisions

### D1: A fixed link-local address on a dummy interface

Each node gets `169.254.53.53/32` on a dummy interface `skate-dns`. The oneshot `skate-dns.service` creates it. The unit runs before `podman-restart.service`, so the address exists before coredns starts at boot. `skate-dns.timer` runs the unit again every 10 seconds. If the address goes, coredns cannot bind it and exits, also on port 5053, so the timer adds the address again. A pod sends a packet to this address through its default route, the node's gateway. The node delivers it locally, because the address is a local address.

Alternatives:
- Bind coredns to the pod gateway `20.x.0.1`. The gateway is different on each node, but the Corefile is the same on all nodes. The gateway also exists only while a container is on the skate network, so coredns cannot bind it at boot without `net.ipv4.ip_nonlocal_bind`.
- Bind coredns to `0.0.0.0:53`. This conflicts with systemd-resolved on `127.0.0.53:53` and with dnsmasq.
- Put the address on `lo`. Recent NetworkManager versions manage `lo`, and the coredns `bind lo` blocks would then also listen on it.

The address does not conflict with cloud metadata (`169.254.169.254`) or with resolved and dnsmasq loopback addresses. Kubernetes NodeLocal DNSCache uses the same method.

### D2: coredns serves the cluster zones on port 53 of that address

The svc and pod zone bodies move into snippets. Both the `:5053` blocks (bind `lo`) and the new `:53` blocks (bind `169.254.53.53`) import them, so the answers are the same. A new `.:53` block forwards other names to `/etc/host-resolv.conf`. This is the host's `/etc/resolv.conf`, mounted read-only. On a systemd-resolved host it names `127.0.0.53`, which coredns can reach on the host network. This uses the host's real upstream, so LAN names resolve too, and there is no fixed `8.8.8.8`.

The `.:5053` block keeps `forward . 8.8.8.8`. It cannot forward to the host resolver, because the host resolver sends `cluster.skate` back to port 5053, which makes a loop.

Alternative: forward to the coredns container's own `/etc/resolv.conf`. With D3, podman can write the cluster address into that file, which makes a loop.

### D3: `dns_servers` in containers.conf

`[containers] dns_servers = ["169.254.53.53"]` applies to every container that podman creates, `podman kube play` included, and does not depend on aardvark-dns. The network's `network_dns_servers` applies only when `dns_enabled` is true. A `--dns` flag would need a change in each place that runs `kube play`.

Host-network pods (ingress, coredns) also get the address. They can reach it because it is a local address.

### D4: Policy and dnsmasq

The default policy grants the `skate` namespace a read-only hostPath `/etc/resolv.conf`. The node spec carries the policy, so `skate upgrade node` installs it. The dnsmasq drop-in adds `bind-dynamic` and `except-interface=skate-dns`. Then dnsmasq binds per address and leaves port 53 on `skate-dns` free.

## Risks / Trade-offs

- [All pod DNS goes through the local coredns] → The DaemonSet restarts on failure. This is the same as Kubernetes.
- [The host's `/etc/resolv.conf` changes after coredns starts] → coredns reads the file at start. A restart of the coredns pod reads it again. A systemd-resolved host always names `127.0.0.53`, so the content does not change there.
- [The nodes get the new policy after `skate create cluster-resources` runs] → Admission refuses coredns on a node with the old policy. UPGRADING.md tells users to upgrade every node first.
- [Existing pods keep the old resolver] → UPGRADING.md tells users to create the pods again.
- [Between `skate upgrade node` and `skate create cluster-resources`, new containers have no resolver] → UPGRADING.md tells users to do the two steps together.
- [`dns_servers` applies to all podman containers on the node] → The README states it.
- [Another process on wildcard port 53 stops coredns, and with it the host's `cluster.skate` names] → The README states it.

## Migration Plan

1. Run `skate upgrade node <name>` on every node. Setup writes the unit, `containers.conf`, the policy and the dnsmasq drop-in, and starts `skate-dns.service`.
2. Run `skate create cluster-resources` to apply the new coredns manifest.
3. Create the existing pods again, so that podman writes the new resolver configuration.

Rollback: install the old skatelet and run setup, then apply the old coredns manifest. The `skate-dns` interface stays until a reboot or `ip link del skate-dns`.
