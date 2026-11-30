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

Pods without host-identity grants run with `userns=auto`. Pods granted `privileged`, `hostPID`, `hostIPC`, `hostNetwork` or `hostUsers: true`, or mounting a hostPath read-write, run with `userns=host`. Admission returns the mode from the same classification it admits on, so the two can't disagree. A read-only hostPath stays on `userns=auto`.

The hostPath rule separates two questions. Ownership: skate never uses `:U` or idmapped mounts, so a plain bind mount never changes host files, in either mode. Usability: under `userns=auto` container root is an unprivileged host UID, so it can read world-readable host files but can't write root-owned ones. Writable hostPaths therefore need host identity, while read-only ones (e.g. `/proc` for monitoring) keep isolation. Skate's own infra (ingress, coredns) already needs `userns=host` for `hostNetwork`. `/etc/subuid` and `/etc/subgid` get a large range for the `containers` user.

#### Spike results

| Distro | Podman | Kernel | Cgroups | Result |
|---|---:|---:|---:|---|
| Ubuntu 24.04 | 4.9.3 | 6.8.0-142-generic | v2 | `kube play --userns=auto` is accepted; with `containers` ranges, UID 0 mapped to host UID 200000. |
| Fedora 44 | 5.8.1 | 6.19.10-300.fc44.aarch64 | v2 | `kube play --userns=auto` is accepted; with `containers` ranges, UID 0 mapped to host UID 200000. |

The runs used arm64 Lima VMs. On both systems `--userns=auto` failed with `no subuid ranges found for user "containers"` until a `containers` account and ranges were added. The test ranges were `containers:200000:1000000` in both `/etc/subuid` and `/etc/subgid`; they must be allocated without overlapping any existing entry. Podman allocated 1024 IDs per pod. Two simultaneous Fedora auto pods received UID maps `0 201024 1024` and `0 202048 1024`; the ranges do not overlap.

The Fedora 44 run also showed a pod with `spec.hostUsers: false` receiving a private mapping. A pod annotation `io.podman.annotations.userns: auto` also yielded a private mapping. The annotation test included `hostUsers: false`, so it did not isolate the annotation's effect. `--userns` is an invocation-wide option; skate already plays one manifest per invocation, so skatelet can select it per admitted pod. Prefer the flag and reject user-supplied Podman annotations. `hostNetwork` remains available with `--userns=host`; do not combine pods requiring different modes in one invocation.

| Volume | Ubuntu 24.04 (Podman 4.9.3) | Fedora 44 (Podman 5.8.1) | Host ownership / evidence |
|---|---|---|---|
| Named volume (PVC) | Read/write succeeded | Read/write succeeded | Data directory mode 0755; host UID:GID 165536:165536 (Ubuntu), 200000:200000 (Fedora). |
| ConfigMap | Read succeeded | Read succeeded | `configdata` read in both containers. |
| Secret | Read succeeded | Read succeeded | Secret object in kube YAML; `secretdata` read in both containers. |
| emptyDir | Read/write succeeded | Read/write succeeded | File write then read succeeded in both containers. |
| root-owned hostPath, plain | Read-only read succeeded under auto; read/write under auto failed with `sh: can't create /rw/new: Permission denied`; write under host succeeded | Read-only read failed under auto with `cat: can't open '/ro/file': Permission denied`; read/write under auto failed with `sh: can't create /rw/new: Permission denied`; write under host failed with `sh: can't create /rw/host-created: Permission denied` | Before both: dirs root:root 0755; files root:root 0644. SHA-256: ro `e8556b2a4c237957175ab9e9f63a67b39feb54b8d33b2b27f7e3c9af0d323900`; rw `0edcce0c5b186c1001c623811a47aaac103416328c59cb08da02b4f1a1ec78e0`. After: Ubuntu owners/modes and original hashes unchanged; only `host-created` was added, root:root 0644, SHA-256 `6b2276e88092877af6e2301e056519559a53ee52b2fa71afe94ed3fd45687774`. Fedora owners/modes and hashes unchanged; no files created. Fedora SELinux was enforcing. |
| root-owned hostPath, idmapped | Not expressible in tested kube API | Not expressible in tested kube API | No per-volume idmap field found/tested. |
| root-owned hostPath, `:U` | Not expressible in tested kube API | Not expressible in tested kube API | No per-volume `:U` field found/tested. |

The hostPath rule holds on Ubuntu. The Fedora 44 VM ran SELinux enforcing, and there the unlabelled host directories were blocked in both userns modes. That's an SELinux labelling effect, not a userns one. Skate's node setup sets SELinux to permissive on Fedora and FCOS (`remove_kernel_security` in `src/create/node.rs`), so on a provisioned skate node the Ubuntu behaviour applies. Running nodes with SELinux enforcing would need `:z`/`:Z` relabelling of hostPaths and is out of scope for this change. FCOS stable was not tested.

Set the tested package floor to Podman 4.9.3 and kernel 6.8 for the tested Ubuntu 24.04 environment; Fedora's tested package/kernel are newer. This is a provisional compatibility floor: this spike tested only those package versions and did not determine the oldest supported kernel or Fedora release.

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

The unit is deliberately not sandboxed. The gateway starts containers with `podman kube play`, and conmon and the containers inherit the unit's mount namespace and no_new_privs: `ProtectSystem`, `PrivateTmp` or `ProtectHome` would give every container a read-only host view and a private `/tmp`, and `NoNewPrivileges` would break setuid inside images. Isolation instead comes from the socket permissions, the `SO_PEERCRED` check, the operation allowlist and default-deny admission. Internal subcommands are not routable from the gateway.

- *Alternative: sandbox the gateway and hand container starts to a separate unsandboxed unit (e.g. `systemd-run`).* More moving parts for little gain: the gateway is root either way. A spoofable `ipvs sync --out` is replaced by a path the gateway derives itself.

- *Alternative: `NOPASSWD` for one fixed gateway command.* Rejected for consistency with the no-NOPASSWD rule.
- *Alternative: sudoers argument allowlists.* Wildcard matching is leaky.
- *Alternative: `SUDO_USER` checks inside each subcommand.* Easy to forget on new subcommands.

### D4. Wire protocol

Length-prefixed JSON frames. A hello carries `{version, id}`. A request is a tagged enum. Responses are a stream of `{stdout|stderr|event}` frames followed by a final status frame. Manifests travel as frame payloads instead of base64 inside a shell string. A protocol version mismatch is a hard error at hello. Requests without fields are empty struct variants (`GetInfo {}`), not unit variants, because serde ignores `deny_unknown_fields` on unit variants of an internally tagged enum.

A session with no hello ends promptly: `gateway-client` waits 10s for it before connecting to the gateway, and the gateway sets a 30s per-read timeout on the socket. Nothing times out after the hello, so `logs -f` can stream indefinitely. Client and nodes are upgraded together, so this change carries no compatibility layer.

### D5. Admin path: one password-authenticated elevation per node

The client uploads a staging directory into the admin's home directory with mode 0600: the skatelet binary, its sha256, and a declarative `node-spec.json`. The spec covers packages, containers.conf, hooks, resolved/dnsmasq, rsyslog, subuid, units, policy, the deploy user and group, and `authorized_keys`. The client then runs a single command:

```
sudo -S -p '' sh -c '<verify sha256> && install -m0755 ... && skatelet admin setup --spec ...'
```

The password is prompted on the client, written once to channel stdin, held only in memory and zeroised afterwards. It never appears in argv, the environment, logs or `print_cmd` output.

`skatelet admin setup` is idempotent Rust that converges the node to the spec, replacing the shell steps in `create/node.rs`. Upgrades, peer changes and policy changes are admin operations and reuse the same path: existing nodes learn a new peer by re-running setup with their regenerated spec, and upgrade stages, verifies and installs the new binary before running setup.

The password is prompted once per CLI command and cluster, held in a `Zeroizing` value for that command, and reused for every admin call it makes (`sudo -k -S`, password on the first stdin line). If a node rejects it the client prompts again. Before a call that also sends a payload on stdin (an admin apply/delete), the password is checked with a call that sends nothing, so a wrong password is never followed by manifest lines that sudo would read as further attempts.

Namespace grants come from an optional `policy` section in the cluster config, merged with the shipped `skate` grants into the spec. Setting `skate` or `defaults` there is rejected.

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

`skatelet system info` currently runs `podman secret inspect --showsecret` and returns full Secret manifests (`src/skatelet/system.rs`). It now strips `data` and `stringData` values by default, keeping the keys. Change detection keeps working because it compares the `skate.io/hash` label, not the values.

One operation needs the values. Skate copies every Secret to every schedulable node, and podman resolves a pod's Secrets from the node's local store only. So when `skate create node` adds a node, `propagate_static_resources` copies all Secrets onto it from existing nodes. For that, `system info --include-secret-values` returns the values. Only the propagation path passes it, and it is an admin operation: the admin is already root on the node. The gateway never exposes the flag to deployers.

- *Alternative: drop Secrets from `info` entirely.* Breaks `get secret` and listing for no security gain.
- *Alternative: never read values back; re-apply Secrets from source manifests whenever a node is added.* Adds a manual step to adding a node, and gains nothing against an admin who already has root.
- *Alternative: copy Secrets only to the nodes whose pods reference them.* Would need the scheduler to track Secret references. Out of scope.

### D8. Processes started for a gateway connection must outlive it

Each gateway connection is its own short-lived systemd unit (`Accept=yes`), and systemd kills everything left in a unit's cgroup when its main process exits. Two things ran into this on a real cluster:

- podman inherited systemd's `INVOCATION_ID` from the gateway, took itself to be a unit's main process and left conmon in the gateway's cgroup, so every pod started through the gateway died when the connection closed. skatelet now removes `INVOCATION_ID` from every command it runs.
- The OCI poststart hook spawns `skatelet dns add` in the background; it was killed the same way, so pods got no DNS entries. Background work now runs as its own transient unit via `systemd-run --no-block --collect`.

Any new code that starts long-lived work from a gateway request has to do the same.

### D9. Service VIPs route over the peer network

Nodes can have separate host (SSH) and peer (node-to-node) addresses. Host-originated traffic to a service VIP otherwise leaves via the default route with the host address as source, and replies from backends on other nodes come back over the peer network and are lost. Setup records the node's peer address and `skatelet routes` adds `ip route replace <service CIDR> dev <peer interface> src <peer address>`, skipping it when host and peer addresses are the same.

## Risks / Trade-offs

- [The minimum supported podman and kernel versions are not established] → The spike tested only Ubuntu 24.04 (podman 4.9.3, kernel 6.8) and Fedora 44 (podman 5.8.1, kernel 6.19), with volume behaviour recorded in D1. Use podman 4.9.3 and kernel 6.8 as the floor; older versions are unsupported rather than proven broken. Allocate a non-overlapping range to `containers` in both subuid files. The kube API path exposes neither idmap nor `:U`, and skate uses neither. Read-write hostPaths run on `userns=host` (see D1). FCOS stable remains untested.
- [Existing root-owned data becomes unwritable under userns] → Named volumes podman creates are owned by the pod's mapped UID and work. Data created by older versions, owned by host root, is not writable by `userns=auto` pods. This is a breaking change: clusters are recreated. `:U` is never used.
- [The gateway is a root process parsing attacker-controlled input] → Typed frames only, no shell, strict size limits, one request per connection, a socket only root and `skate-deploy` can reach, and fuzz tests on the frame and manifest decoders.
- [A granted privileged namespace is still root] → This is by design. Audit lines record who applied it, and the policy is visible in one file.
- [Losing the admin password locks out admin operations] → Documented. Recovery is console or root access to the node.
- [Password typed on a compromised laptop] → Out of scope (see Non-Goals).
- [The single elevation makes `admin setup` a big blast-radius step] → Idempotent convergence, plus a `--dry-run` that prints the planned changes before anything is applied.

## Migration Plan

None. This is a breaking change and existing clusters are recreated with the new version. Rollback means reinstalling the previous skate and skatelet and recreating the cluster.
