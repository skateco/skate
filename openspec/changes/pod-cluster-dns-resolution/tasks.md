# Tasks

## 1. Node spec

- [x] 1.1 Add `skate-dns.service` (dummy interface `skate-dns` with `169.254.53.53/32`, before `podman-restart.service`) to the node spec units and verify the snapshot tests show it
- [x] 1.2 Render `dns_servers` with the cluster DNS address in `containers.conf` and verify the snapshot tests show it
- [x] 1.3 Add `bind-dynamic` and `except-interface=skate-dns` to the dnsmasq drop-in and verify the snapshot tests show it
- [x] 1.4 Grant the `skate` namespace a read-only hostPath `/etc/resolv.conf` in the default policy and verify the policy tests pass

## 2. coredns

- [x] 2.1 Move the svc and pod zone bodies into snippets, add the `:53` blocks bound to the cluster DNS address, and add the `.:53` forward block; verify `test_should_template_coredns_manifest`
- [x] 2.2 Mount the host `/etc/resolv.conf` read-only at `/etc/host-resolv.conf` in the coredns pod and verify the manifest passes admission with the default policy in a unit test

## 3. Docs

- [x] 3.1 Describe the upgrade steps in `UPGRADING.md` and the pod DNS behaviour in the README

## 4. Integration

- [x] 4.1 Run `cargo fmt`, `cargo clippy` and `cargo test --lib`, and verify they pass
- [x] 4.2 On Lima nodes, verify from a pod on node A that a Service and a pod on node B, and a public name, resolve by name
- [x] 4.3 Restart a Lima node and verify that its pods resolve the same names after the restart
