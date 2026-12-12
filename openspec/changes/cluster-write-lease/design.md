# Design

## Context

Skate has no server: every command connects over SSH to each node's gateway (`skatelet gateway-client` relaying to the socket-activated `skate-gateway@.service`, `Accept=yes`, so one root process per session), refreshes state, plans, and writes. `apply` refreshes at `src/apply.rs:106`, plans everything (`plan_all`), then runs the plan (`execute_plan`) with up to 4 sessions per node. The planning window can be long (volume moves, rollouts), and nothing stops a second client planning in it.

Each node's objects are stored in its SQLite `resources` table (Secrets in podman), with a generation and the client-computed `skate.io/hash`, and reported by `GetInfo`.

## Goals / Non-Goals

**Goals:** two commands that change one cluster never plan from the same state; no client overwrites a copy that changed after it planned; a crashed client never leaves the cluster locked.

**Non-Goals:** a consensus protocol, or protecting a node one client can reach and the other can't (D6 bounds the damage instead). Read-only commands stay lock-free.

## Decisions

### D1: The lease is a node-local `flock`, held by the session
`Request::Lease { command }` makes the gateway take a non-blocking exclusive `flock` on `<var>/write-lease`. Granted: it writes the holder (`deployer` from the key-bound hello id, `command`, `since`) into the file, sends a `lease` event `{granted: true}`, and then only reads its input; the lease is released when the input ends, a read errors, or nothing arrives for `SESSION_READ_TIMEOUT` (30 s). The client sends a heartbeat byte every 10 s. Busy: it sends `{granted: false, holder}` and fails the request.

Because the lock belongs to the session's process, the kernel releases it whenever that process exits: no expiry times, no clock skew, no "break lock" command. The heartbeat catches a half-open connection within 30 s.

The relay (`skatelet gateway-client`) shuts down the gateway socket's write side when the client's input ends, so the gateway sees the end at once; it holds the socket twice (reading and writing), so dropping the writer alone would leave the lease held until the read timeout. Releasing waits for the session to close, so a command that takes the lease again (`create node`) finds it free.

The client watches each held session: if it ends (the gateway exited, the connection dropped) or a heartbeat can't be sent, the lease is lost. The scheduler checks before each stage and each volume move and reports everything left as failed rather than run it unprotected (`apply`, `drain`, `cluster reschedule`).

Alternatives: a lease row with a TTL in SQLite (needs renewals and an expiry policy); a single "leader" node holding the lock (a single point of failure, and an offline leader blocks everyone).

### D2: Every connected node, in name order, before refresh
A command takes the lease on every node it connected to, sorted by name, and only then refreshes state. Taking it before the refresh is the point: the plan is made from state nobody else can change until the command ends. A fixed order means two clients contend on the first node they share, not in a cycle. If a node is busy, the client gives back what it holds, waits 2 s and tries again from the start.

Any two clients that share a node exclude each other. Clients that reach disjoint sets of nodes can both proceed; they then write to disjoint nodes, and D5 plus `detect-diverged-copies` cover what's left.

### D3: Wait, then fail
A busy lease prints `waiting for the cluster write lease held by <deployer> (<command>) since <time>` once and retries for up to 2 minutes, then fails naming the holder. CI and developers running together queue instead of failing. A flag can come later if a different limit is wanted.

### D4: Which commands
`apply`, `delete`, `rollout restart`, `drain`, `cluster reschedule`, `create node` (cluster manifests, then propagation to the new node, each under its own lease) and the UI's write actions take it with `WriteLease::acquire` just before their refresh, holding the guard to the end. A `--dry-run` takes none (`WriteLease::unless_dry_run`): it changes nothing. `cordon`/`uncordon` (a node flag, no plan), `create job` (a new uniquely named run) and all reads don't.

### D5: Compare-and-set on `Apply`
`Request::Apply` gains `expect: Option<Expected>`, `Expected::Absent {}` or `Expected::Copy { generation, hash }`, serialized only when set. With it, the manifest must hold one object; the gateway takes a per-object `flock` (`<var>/locks/<kind>.<namespace>.<name>`), reads the node's copy as `GetInfo` would (the `resources` table, or podman for a Secret), and refuses the write with "changed on this node since it was planned" if it differs, before calling the handler.

The scheduler sets `expect` in `plan_all` on each Create or Clobber from the state before that object was planned, for the first operation on each object and node in the plan only (a later one, like a pod's delete then create, depends on the earlier one), and only for kinds of the objects being planned: refreshes are scoped, so a kind that wasn't fetched (a Deployment's pod records) would look absent when it isn't. Other writes (PVC home records, volume-move bookkeeping, drain's own moves, the admin path) don't carry it. They run under the lease.

### D6: Version 3
The new request and field need a version bump (the gateway's `deny_unknown_fields` and exact version match). Host-key pinning (`SendTarget.host_key`) doesn't bump, so this change takes 3.

## Risks / Trade-offs

- A hung client (not crashed, its SSH session alive and heartbeating) holds the lease until it's killed. The waiting message names it. `rollout restart` asks for confirmation while holding it, so a prompt left open holds up other commands.
- One lock file per object applied with `expect` stays under `<var>/locks`; they're empty and few.
- The lease adds one SSH channel per node per command and a round trip before the refresh.
- `expect` makes a raced write fail instead of silently winning. The user re-runs the command, now planning from current state.
