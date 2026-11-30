# Design

## Context

See proposal.md (Why) for motivation. The current state that shapes this design:

- **The client drives nodes with shell over SSH.** `src/create/node.rs` issues about 40 separate `sudo ...` commands, each on its own exec channel (`russh`/`async-ssh2-tokio`). Other examples:
  - runtime ops pipe base64 into `sudo skatelet apply -` (`src/node_client.rs`)
  - `src/logs.rs` calls `sudo podman` directly
  - system info is collected by a shell script
- **Pods start in exactly two places.** `util::apply_play` (`podman play kube --start [--network=skate]`) and the CronJob unit (`podman kube play --replace --network skate -`).
- **skatelet runs as root with no notion of who is calling.** Several subcommands are unsafe if a deployer can reach them:
  - `ipvs sync --out <path>` writes to any path the caller chooses
  - `peers set` and `routes` rewrite host routing
  - `dns add/remove` rewrites cluster DNS
  - CronJob and Service namespace/name are interpolated into systemd unit files
- **Skate's own infra needs host privileges.** Ingress and coredns run `hostNetwork: true` with `hostPath` under `/var/lib/skate`.
- **The networking model needs routable pod IPs.** Pods sit on the `podman1` bridge, `ip route` points at peers, and IPVS/keepalived provide service VIPs. Fully rootless podman would hide pod IPs inside a per-user network namespace, which is why this design keeps rootful podman.

## Goals / Non-Goals

**Goals:**
- No credential short of the admin password yields host root.
- skatelet is the only privileged entry point. It denies by default, and every deploy-path request is audited with the deployer's identity.
- Keep skate daemonless: nothing new stays resident on the node.

**Non-Goals:**
- Running podman itself unprivileged, i.e. a rootless runtime.
- Defending against a compromised admin laptop. A keylogger plus SSH agent defeats password sudo.
- Protecting the network or service plane from a privileged workload that policy has granted.

## Decisions

### D1. Isolation: rootful podman with `--userns=auto` by default

Pods without host-identity grants run with `userns=auto`. Pods granted `privileged`, `hostPID`, `hostIPC` or `hostNetwork` run with `userns=host`. `/etc/subuid` and `/etc/subgid` get a large range for the `containers` user.

- *Alternative: rootless podman.* It breaks pod-IP routing and IPVS, needs a privileged network helper anyway, and only adds protection against bugs in podman's own privileged code.
- *Alternative: keep host UIDs and rely on admission alone.* Then any container escape (a kernel or runtime CVE) lands as root.

### D2. Admission runs on the node, in skatelet, against per-namespace grants

`classify(pod)` produces the set of host privileges the pod needs. Classification is default-deny: it walks the pod spec against an explicit table of known fields, and anything outside that table rejects the pod. The table covers:

- pod-level: `hostNetwork`, `hostPID`, `hostIPC`, `hostUsers`, `securityContext.sysctls`, `securityContext.seccompProfile`/`appArmorProfile`/`seLinuxOptions`
- container-level: `securityContext.privileged`, `capabilities.add`, `procMount`, `allowPrivilegeEscalation`, `runAsUser`/`runAsGroup` (only meaningful under `userns=host`), plus seccomp, AppArmor and SELinux overrides
- volumes: named volumes, `configMap`, `secret` and `emptyDir` are allowed by default. `hostPath` needs a grant. Every other volume type is rejected.
- annotations: every `io.podman.annotations.*` key is rejected. Podman honours these for userns, seccomp, AppArmor, SELinux labels and similar, so allowing them would bypass the field checks.

Unconfined seccomp, AppArmor or SELinux settings are treated as a host privilege that needs a grant. The gate then:

- looks up `policy.namespaces[ns]`, falling back to `policy.defaults` (no grants)
- subtracts the granted privileges from the needed ones, and rejects with a message naming the missing grant if anything is left
- canonicalises `hostPath` values before prefix matching, and treats `readOnly` as part of the grant

The client may run the same check for early feedback, but only the node's decision counts. The policy is a root-owned file, `/etc/skate/policy.yaml`, written only by the admin setup step.

- *Alternative: one "privileged" flag per namespace.* Forces read-only monitoring agents to run as full root.
- *Alternative: per-node policy.* The laptop-side scheduler would need every node's policy, otherwise pods get placed and then rejected. Deferred.

### D3. Deploy path: forced command to a socket-activated gateway, no sudo

Each deploy key's line in `authorized_keys` is `restrict,command="skatelet gateway-client --id <name>"`. The client process relays stdio to `/run/skate/gateway.sock`, which is mode 0660, owned by `root:skate-deploy`. `skate-gateway.socket` uses `Accept=yes` and spawns `skate-gateway@.service`, which runs `skatelet gateway` as root. The gateway:

- checks the caller with `SO_PEERCRED`
- reads a hello frame carrying the protocol version and deployer id
- handles exactly one request from a closed allowlist: apply, delete, get/info, logs (streaming), cordon/uncordon, create job
- writes an audit line to journald for each request

The deployer id is trustworthy only under this invariant: **no deploy-path operation ever runs caller-controlled code as the deploy UID.** `restrict` disables PTY allocation, port forwarding and agent forwarding. The forced command ignores `SSH_ORIGINAL_COMMAND` except as a request to relay. `gateway-client` performs no file operations or exec based on input. As long as that holds, the only process that can dial the socket as the deploy UID is a `gateway-client` that sshd started, carrying the `--id` from that key's line in `authorized_keys`. Any feature that breaks the invariant (for example an interactive `exec` that runs as the deploy UID) must instead switch identity to per-deployer Unix users. The id is used for audit only, so a broken invariant leaks attribution, not privilege.

- *Alternative: one Unix user per deployer, with identity taken from `SO_PEERCRED`.* The kernel would enforce identity, but provisioning has to manage a user per key. Deferred until identity drives authorisation rather than only audit.

The unit is hardened with `NoNewPrivileges`, `PrivateTmp`, `ProtectSystem=strict` and explicit `ReadWritePaths`. Internal subcommands are not routable from the gateway. A spoofable `ipvs sync --out` is replaced by a path the gateway derives itself.

- *Alternative: `NOPASSWD` for one fixed gateway command.* Rejected for consistency with the no-NOPASSWD rule.
- *Alternative: sudoers argument allowlists.* Wildcard matching is leaky.
- *Alternative: `SUDO_USER` checks inside each subcommand.* Easy to forget on new subcommands.

### D4. Wire protocol

Length-prefixed JSON frames. A hello carries `{version, id}`. A request is a tagged enum. Responses are a stream of `{stdout|stderr|event}` frames followed by a final status frame. Manifests travel as frame payloads instead of base64 inside a shell string. A protocol version mismatch is a hard error at hello. Client and nodes are upgraded together, so this change carries no compatibility layer.

### D5. Admin path: one password-authenticated elevation per node

The client uploads a staging directory into the admin's home directory with mode 0600: the skatelet binary, its sha256, and a declarative `node-spec.json`. The spec covers packages, containers.conf, hooks, resolved/dnsmasq, rsyslog, subuid, units, policy, the deploy user and group, and `authorized_keys`. The client then runs a single command:

```
sudo -S -p '' sh -c '<verify sha256> && install -m0755 ... && skatelet admin setup --spec ...'
```

The password is prompted on the client, written once to channel stdin, held only in memory and zeroised afterwards. It never appears in argv, the environment, logs or `print_cmd` output.

`skatelet admin setup` is idempotent Rust that converges the node to the spec, replacing the shell steps in `create/node.rs`. Upgrades, peer changes and policy changes are admin operations and reuse the same path.

`Cluster` config gains `admin-user` and `admin-key` alongside the existing (deploy) `default-user` and `default-key`. Node-level overrides work the same way.

- *Alternative: interactive PTY sudo per command.* About 40 prompts, and awkward across nodes in parallel.
- *Alternative: `pam_ssh_agent_auth`.* Not available by default on every target distro, and needs agent forwarding. Kept as a possible later option.

### D6. Validation and escaping at the boundary

The gateway rejects any namespace or name that isn't DNS-1123 before scheduling-side code, unit templating or path construction sees it. The client validates too, for early feedback.

Beyond names, every manifest-derived value placed into a systemd unit (`ExecStart`, `Description`, timer schedules), a file name or a command argument goes through a type-specific validator and is escaped for its destination:

- systemd specifier and quoting rules for unit content
- no `/`, `..` or NUL in path components
- arguments passed as argv, never through a shell

Templates switch to a non-HTML escaping mode with explicit escape helpers, so that no value reaches a unit file raw. Today `handlebars` HTML-escapes by default, which is the wrong escaping for unit files.

### D7. Secret values are write-only on the deploy path

`skatelet system info` currently runs `podman secret inspect --showsecret` and returns full Secret manifests (`src/skatelet/system.rs`). On the deploy path, the gateway strips `data` and `stringData` values, keeping the keys, before responding. Change detection keeps working because it compares the `skate.io/hash` label, not the values. Admins who need to read values do so on the node.

- *Alternative: drop Secrets from `info` entirely.* Breaks `get secret` and listing for no security gain.

## Risks / Trade-offs

- [`podman kube play` may lack `--userns=auto` or `hostUsers`/idmap support on the target distros] → A spike runs first. If `kube play` support is missing, fall back to per-pod podman annotations that only skatelet sets (user-supplied ones are rejected, D2). If neither works, raise the podman floor or ship fixed distro packages (e.g. the fcos-skate image). The spike is done when it has produced:
  - a table of the supported podman and kernel versions per target distro (Ubuntu 24.04, Fedora 42/43, FCOS stable), which becomes the new version floor
  - the exact behaviour under `userns=auto` for each allowed volume type: named volume, `configMap`, `secret`, `emptyDir`, granted `hostPath`
  - a decision on whether `:U` (recursive chown) is ever applied to a granted `hostPath`. The proposed default is never: granted hostPaths use idmapped mounts, or are mounted unmapped under `userns=host` only.
  - a subuid/subgid allocation for `containers` that doesn't overlap ranges already in `/etc/subuid`. Each node is independent, so no cross-node coordination is needed.
- [Volume ownership under userns: root-owned named volumes and hostPaths become unwritable] → Breaking-change release note. Prefer idmapped mounts where the kernel and podman support them, otherwise `:U`. The admin docs explain the trade-off.
- [The gateway is a root process parsing attacker-controlled input] → Typed frames only, no shell, strict size limits, one request per connection, hardened unit, and fuzz tests on the frame and manifest decoders.
- [A granted privileged namespace is still root] → This is by design. Audit lines record who applied it, and the policy is visible in one file.
- [Losing the admin password locks out admin operations] → Documented. Recovery is console or root access to the node.
- [Password typed on a compromised laptop] → Out of scope (see Non-Goals).
- [The single elevation makes `admin setup` a big blast-radius step] → Idempotent convergence, plus a `--dry-run` that prints the planned changes before anything is applied.

## Migration Plan

None. This is a breaking change and existing clusters are recreated with the new version. Rollback means reinstalling the previous skate and skatelet and recreating the cluster.
