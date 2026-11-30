# Proposal

## Why

Holding the skate SSH key currently grants root on every node. Three things cause this. Node setup assumes `sudo NOPASSWD:ALL`. Manifests are applied by rootful podman without any validation, so a `privileged: true` or `hostPath: /` pod is root on the host. Containers run with host UID 0, so any container escape lands as root. Skate has no API server, so the deploy credential and the root credential are the same thing. That makes CI tokens, laptops and individual workloads single points of total compromise.

## What Changes

- **BREAKING** Workloads run in rootful podman with `--userns=auto` by default, so container root maps to an unprivileged host UID range. Workloads with root-owned existing volumes lose write access. Clusters are expected to be recreated; there is no migration path.
- **BREAKING** A node-side admission gate checks every pod field and annotation that can affect host identity or confinement against a root-owned `/etc/skate/policy.yaml`, and rejects anything not granted. The checked fields include `privileged`, `hostNetwork`, `hostPID`, `hostIPC`, `hostUsers`, `hostPath` and other non-named volume types, added capabilities, devices, `procMount`, `sysctls`, and unconfined seccomp, AppArmor or SELinux settings.
  - Admission is default-deny. Fields and `io.podman.annotations.*` annotations the gate does not explicitly understand are rejected.
  - Grants are per namespace and allowlist-only.
  - The `skate` namespace is granted what ingress and coredns need.
- **BREAKING** Admin and deploy credentials are split:
  - Admin: provisioning, upgrades, peers and policy. Uses password-protected `sudo`. `NOPASSWD` is never used.
  - Deploy: apply, delete, get, logs, cordon and job creation. Has no sudo. A `restrict`ed forced command relays the session to a socket-activated, root `skatelet gateway` (one process per connection, no resident daemon).
- **BREAKING** All remote access goes through skatelet. The client stops sending shell pipelines and stops calling `sudo podman` directly. The gateway speaks a versioned, framed protocol, and mismatched client/node versions are rejected at handshake.
- **BREAKING** Node provisioning moves into an idempotent `skatelet admin setup` that consumes a declarative node spec. It runs under a single `sudo -S` elevation per node, with the password fed over stdin. The skatelet binary is checksum-verified before install.
- **BREAKING** Deploy-path responses (`get`/`info`) redact Secret values. Secrets can be written and listed, but not read back over the deploy path.
- Every manifest-derived value that reaches a systemd unit file, a file path or a command argument is validated and escaped. Resource names (namespace and name) must be DNS-1123.
- Internal-only skatelet subcommands (`oci`, `ipvs sync`, `routes`, `peers`, `dns`) become unreachable from the deploy path.
- The minimum podman version is raised to whatever user-namespace support requires (determined by a spike).

## Capabilities

### New Capabilities
- `workload-isolation`: how pods are mapped onto host identities (user namespaces by default, host identities only when granted).
- `workload-admission`: classifying the host privileges a pod requests and admitting or rejecting it against the per-namespace node policy.
- `node-access`: the credentials, entry points and protocol by which clients reach a node. Covers the split between admin and deploy, the gateway, and audit.
- `node-provisioning`: how a node is installed, upgraded and configured, including the policy, under a single password-authenticated elevation.

### Modified Capabilities
<!-- none: no existing specs in openspec/specs/ -->

## Impact

- **Code**:
  - `src/create/node.rs` (provisioning rewritten into skatelet)
  - `src/node_client.rs` (structured requests, sudo password over stdin, admin vs deploy credentials)
  - `src/util.rs` `apply_play` and `src/controllers/cronjob.rs` (admission plus `--userns`)
  - `src/logs.rs` (no direct podman)
  - `src/skatelet/skatelet.rs` (new `gateway`, `gateway-client` and `admin` subcommands; internal subcommands fenced off)
  - `src/skatelet/ipvs.rs` (`--out` path no longer caller-controlled)
  - `src/controllers/service.rs` (name validation before unit templating)
  - `src/skatelet/system.rs` (Secret redaction in system info)
  - `src/config/config.rs` (admin user/key alongside the deploy user/key)
- **Node footprint**:
  - new `skate-gateway.socket` and `skate-gateway@.service` units
  - `skate-deploy` group and user
  - `/etc/skate/policy.yaml`
  - `/etc/subuid` and `/etc/subgid` entries for `containers`
  - `/run/skate/gateway.sock`
- **Dependencies**: a higher podman version floor. Possibly kernel requirements for idmapped mounts.
- **Users**: existing clusters must be recreated. CI can no longer perform admin operations. Admins are prompted for the sudo password.
- **Out of scope**: fully rootless podman, per-node policy differences, `pam_ssh_agent_auth`, and per-deployer policy (deployer identity is audited only).
