# Design

## Context

- Builds on `add-local-storage-class`. A PVC record on every node holds the home node and a cluster-wide UID base. The spike showed that with the same base, a plain `podman volume export` on one node and `import` on another leaves the files writable.
- The scheduler scores nodes with plugins (`scheduler/plugins.rs`, `LeastPods`). `plan_pod` only re-plans pods that changed or aren't running; unchanged pods stay where they are.
- The CLI already holds SSH connections to every node. Nodes don't trust each other.
- Deploy access is `skate-deploy` with `restrict,command="skatelet gateway-client --id <id>"` keys (`skatelet/admin/setup.rs`). The gateway authorises each operation. The deploy private key exists only on the CLI host, possibly in ssh-agent or on hardware.
- Nodes reach each other on `peer_host` (pod routes depend on it).

## Transfer measurements (home cluster, 2026-12-01, 1 GiB random data, slop → slim)

| Path | Rate |
|---|---|
| Local disk read on slop | 283 MB/s |
| Relay through the CLI (slop → Mac → slim) | 2.3 MiB/s |
| Relay + `zstd -1` | 2.4 MiB/s (random data doesn't compress; no CPU cost visible) |
| Direct slop → slim over SSH | 2.4 MiB/s |

All nodes were on RTL8188EUS 2.4 GHz USB Wi-Fi dongles, so the link was the limit in every case. On gigabit Ethernet (all nodes have gigabit NICs) the direct path is expected to reach about 110 MB/s. A relay would be capped by the CLI host's own link, and would stop if the CLI host slept.

## Goals / Non-Goals

**Goals:** pods using `skate-movable` volumes go to the best node, taking move cost into account; planned moves never lose the only copy; moves are visible before they happen.

**Non-Goals:** surviving the home node's loss, live migration, relaying data through the CLI, replicated storage.

## Decisions

### D1. `VolumeLocality` score with a margin

For each eligible node, `VolumeLocality` returns full points for the home node. For any other node it returns points reduced in proportion to the estimated move time, from size divided by the expected rate. The expected rate is the rate of the last move between those nodes, stored on the PVC record. Before a move between them was measured, it's the slower of the two nodes' probed rates, else a conservative default (2 MiB/s).

Probed rates: each node has one rate, not one per pair, since a node's own link is usually the bottleneck and probing every pair would take up to 90 probes at 10 nodes. The node sends 32 MiB of pseudo-random data (so nothing compresses it) to one reference node through the gateway's `transfer-probe` operation, over the path a move takes (D5: the source logs in to the target's deploy user with the one signature the CLI gives it), and the target's `probe-sink` discards it. The reference is the other reachable node with the fastest rate so far, so a slow reference doesn't drag the measurements down; a reference without a rate gets the same one until it's probed itself. Rates are stored per node in the cluster config (`transfer_rate`: rate, reference, time). `skate create node` probes the new node, `skate upgrade node` probes the node if its rate is missing or over a week old, and `skate cluster probe-transfer` probes on demand. A failed probe prints a warning and never fails the command. The scheduler moves the pod only if the best node's total score beats the home node's total by more than the class's `moveMargin`. That stops pod-count noise from causing moves.

- Alternative, moving only for forced causes (cordon, `nodeSelector`): simpler, but never rebalances. Rejected: the user wants the best node, with volume cost as one factor.

### D2. The move procedure: orchestrated by the CLI, data sent node to node

0. Before anything stops, the CLI asks the source's gateway for a `volume-send` with `check_only`: the source opens a TCP connection to the target's `peer_host` and `peer_port` and completes a key exchange, without logging in. The CLI also loads the deploy public key(s) (key file or ssh-agent). If either fails, the move fails and nothing changes.
1. Stop and remove the pod on the source node. Writes stop.
2. Write the target node's PVC record with `skate.io/move-target: <target>`, so its gateway accepts the import.
3. The CLI runs the gateway's `volume-send` operation on the source over its existing deploy session (D5). The source exports each volume (`podman volume export`), compresses it with zstd, and streams it over one SSH connection to the target's deploy user, one `volume-import` exec channel per volume. There the gateway's volume-import operation writes it into a new volume. The source reports the bytes sent.
4. Start the pod on the target with the same UID base.
5. Once the pod's apply on the target has succeeded, update the PVC record's home node on every node, record the measured rate, and add the source to the record's stale copies (D6).

On any failure before step 5, including the source being unable to reach the target: restart the pod on the source and report the failure. A transfer that breaks off leaves nothing on the target: the import only completes on the stream's end chunk, and removes its partial volume otherwise; the source never sends the end chunk if its export or compression failed. A volume imported completely whose pod then fails to start stays on the target unused, and the next import to that node replaces it. The source volume isn't touched until it's marked stale. Stale copies are listed by `skate get pvc` and removed explicitly.

- Alternative, relaying through the CLI: needs no node-to-node reachability, but it's capped by the CLI host's link and stops if that host sleeps. Rejected. Nodes are required to reach each other, and there's no fallback.

### D5. The source signs in to the target through the CLI, trusting the target it names

The source connects with russh to the target's deploy user (`skate-deploy`, whose key is `restrict` with the forced command `skatelet gateway-client`). It offers the deploy public key(s) the CLI sent; russh probes each key and asks for a signature only for one the target accepts. That one sign request goes back to the CLI, which signs with the deploy key, from its own key file or the user's ssh-agent. The data then flows directly, and the CLI is only involved in the handshake.

**The channel for the sign request.** It rides on the session the CLI already has to the source: the deploy gateway session that runs `volume-send`. The source's gateway sends the request to the CLI as a `sign-request` event frame (target node, public key, RSA hash, data to sign), and reads the CLI's `SignReply` frame (signature blob or refusal) from the session's input, which the CLI keeps open for this operation. Nothing new is installed, no SSH agent forwarding is used, and no admin or sudo session is needed: a move runs on the deploy path like an apply.

- Alternative, OpenSSH agent forwarding: none of the CLI's existing sessions can carry an agent channel. The deploy session is `restrict` with a forced command, async_ssh2_tokio doesn't expose agent forwarding, and the admin path runs through sudo, which drops `SSH_AUTH_SOCK`. It would also hand the source an agent socket rather than one answer. Rejected.
- Alternative, a side process (`skatelet volume send`) on the admin session: needs the sudo password for every move and the admin credential. Rejected in favour of the gateway operation, which the deploy identity can already be trusted with: it can already apply pods that mount any volume.

**What the CLI checks before signing:** it signs once per move and refuses any second request; the request must name the move's target; the key must be one it offered; and the data must be an SSH public-key userauth request (RFC 4252: session id, `SSH_MSG_USERAUTH_REQUEST`, the target's deploy user, `ssh-connection`, `publickey`, the offered key). So a node can't get arbitrary data signed with the deploy key, or a login for another user.

**What it can't check:** which host the login is for. The signed data carries the SSH session id, but an SSH agent sign request doesn't identify the host, and russh 0.52 doesn't expose the key-exchange signature that OpenSSH's `session-bind@openssh.com` would need to tie the session id to the target's host key. So the CLI trusts the source's declared target. The deploy private key still never leaves the CLI host, and the signature can't be replayed for another session.

**The threat accepted:** root on a compromised source can use the one signature to log in as the deploy user to a node other than the target, for one SSH session, limited to what the gateway allows the deploy identity. It gets no lasting credential. This is weaker than verifying the target, but root on a node already holds that node's data, and the deploy identity can already deploy to every node through any CLI that holds the key.

The target's host key isn't checked by the source, as the CLI doesn't check node host keys either (`ServerCheckMethod::NoCheck`). Someone able to intercept source-to-target traffic could receive the volume data; they can't log in to the target with the signature, which covers their own session id, not the target's.

The gateway authorises volume import for the deploy identity like any other operation. The import accepts only a volume of a PVC whose record on the target names it as the planned move target and doesn't already live there. The send accepts only PVCs whose record on the source names the source as home.

- Alternative, sending the deploy private key to the source in memory: simpler, but root on the source could read it from memory and gain deploy access to every node until the key is rotated. It also can't work for agent or hardware keys. Rejected.
- Alternative, a throwaway key added to the target's `authorized_keys` for the move: limited exposure, but every move writes to and cleans up the target, and a crashed CLI leaves keys behind. Rejected: this design changes nothing on the target.
- Alternative, forwarding the user's own SSH agent: it exposes every key in the agent, not just the deploy key. Rejected.
- Alternative, verifying the target with `session-bind@openssh.com`: not possible with russh 0.52 (above). It can replace the declared-target trust if russh exposes the exchange hash signature.

### D3. One move at a time, visible in the plan

The scheduler emits a Move operation carrying the source, target, size and estimated time. `--dry-run` prints it. Moves run one after another after the other operations. A failed move doesn't stop the remaining moves. The final report lists every move's outcome, and re-running apply resumes, because moved pods now count as already being on their home node.

### D4. An unreachable home node blocks the pod

If the PVC record names a home node that isn't in the refreshed state, the pod's operation fails and isn't created elsewhere. This is the same rule as `skate-local`.

### D6. Decisions made while implementing

- **Stale copies on the PVC record, not a volume label.** The record's `skate.io/stale-copies` annotation maps each node holding a stale copy to when it went stale. Podman volume labels can't be changed after creation, and the record is already on every node, so `skate get pvc` lists stale copies without asking each node. `skate delete stale-copy -n <ns> <pvc> --node <node>` removes the volumes on that node and the entry.
- **Scoring numbers.** `VolumeLocality` gives the home node 100 points and any other node 100 minus one point per 6 seconds of estimated move time, so a ten-minute move costs all 100. The estimate is the PVCs' requested sizes (1 GiB for a PVC requesting none) over the last measured rate between the two nodes, or 2 MiB/s before one is measured (below the slowest link measured, so unmeasured moves look costly). The default `moveMargin` is 200: the other scores rank nodes by pod count and free resources and one extra pod can swing them by up to 200 points, so by default a pod moves only when its home node can't take it (cordoned, unhealthy, `nodeSelector`). Lower margins let pods rebalance.
- **The measured rate** is the bytes sent on the wire (compressed) over the move's whole duration (stop, copy, start).
- **Shared PVCs don't move.** A pod doesn't move while other pods mount the same PVC (eg a Deployment's other replicas): it stays on the home node, or fails if the home node can't take it.
- **The target identifies itself.** Node setup writes the node's cluster name to `/var/lib/skate/node_name`, which the gateway compares with the record's move target and home node. Node setup also installs `zstd`.
- **Data framing.** After the `volume-import` request, data follows as length-prefixed chunks (big-endian u32, at most 1 MiB) ending with an empty chunk, so a stream that stops early is distinguishable from a complete one.
- **Nodes connect to each other on `peer_port`.** A node's `port` is its SSH port as the CLI sees it, which differs from what other nodes reach when the CLI goes through NAT, port forwarding or a bastion (sind maps 127.0.0.1:2221 to each container's port 22). Each node in the cluster config has an optional `peer_port`, set with `skate create node --peer-port`, defaulting to `port` (and 22 when that's unset). The source connects to the target at `peer_host:peer_port`, for both the check and the send. `sind create` sets `peer_port: 22`.
- **The relay flushes every frame.** The sign request is the first gateway frame that must reach the client while the session is still open, because the gateway then waits for the client's reply. `skatelet gateway-client` used to copy the gateway's output into its stdout, a `LineWriter` that holds bytes until a newline or a full 1 KiB buffer. Frames are JSON with escaped newlines, so the sign request (under 1 KiB with a 2048-bit RSA key) stayed in the buffer and the source's read of the reply timed out after 30 s. The relay now flushes after every read, which also delivers `logs -f` lines as they come.
- **"Running" means the apply succeeded.** The home node switches once the pod's apply on the target succeeds, without waiting for its containers to report running.

## Risks / Trade-offs

- [Downtime is the whole transfer time] → Shown in the plan before applying. A later change can add a copy while the pod runs followed by a final sync of changes, which cuts downtime to the sync.
- [The CLI host sleeps or disconnects mid-move] → The transfer itself doesn't need the CLI after the handshake, but steps 4 and 5 do. The source is untouched until step 5, and the next apply either finishes the move or restarts the pod on the source.
- [Root on the source uses the signature against a node other than the declared target, or the signed session for other gateway calls] → Accepted (D5). Limited to one session and to what the gateway allows the deploy identity. The CLI signs once per move, only an SSH login for the deploy user with an offered key.
- [Source-to-target host keys aren't checked] → Same as the CLI's own connections. An interceptor could read the volume data but can't log in with the signature.
- [The home node update fails on every node after the pod started on the target] → The pod runs on the target while every record still names the source as home; the move is reported as failed. The next apply plans from the stale record: it would see the pod on the target, not its home node. Needs a follow-up: retry the record update, or reconcile records from where the pod runs.
- [Gateway idle timeout] → Each read of a gateway session's input times out after 30 s. A sign reply that takes longer (eg waiting on a hardware key touch) fails the login, and a transfer whose export or compression stalls for 30 s between chunks fails the import.
- [Nodes can't reach each other on `peer_host`] → The move fails up front with an error naming both nodes, and the pod stays put.
- [Bad rate estimates cause unnecessary moves or no moves] → The margin and a conservative default rate favour staying put. Estimates improve after the first move.
- [Stale copies use disk] → Listed with their age. Removing them is explicit.

## Open Questions

- The default `moveMargin` and rate estimate (D6) are first guesses; tunable without changing the approach.
