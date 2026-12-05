# Design

## Context

See proposal.md for why. Today:
- `Ui::ui` resolves the cluster once and stores its name in `AppState` for display.
- The poller refreshes `--context` (or the config's current context) on a ticker, and
  records each result in the shared `Snapshot`.
- Log streams connect through `SshLogSource`, which holds that same context.
- `api::refreshed_state` and `api::refreshed_state_per_node` connect to the chosen
  cluster, but load and reconcile the cached state of `config.current_context`. That's
  wrong whenever the two differ.

## Goals / Non-Goals

**Goals:**
- One active cluster per `skate ui` process, switchable from any page, with no data from
  one cluster ever shown as another's.

**Non-Goals:**
- Writing the config, per-tab clusters, refreshing more than one cluster.

## Decisions

### D1. A refresh uses the cluster it connects to

Both refresh functions take the cluster's name from `config.active_cluster(context)`, the
one they connect to, for the cached state and the reconcile. Underneath that,
`Config::active_cluster` preferred the config's current context over the name it was
given, so `--context` was ignored by every command whenever a current context was set. An
explicit name now wins, then the current context, then the first cluster.

### D2. The snapshot names its cluster, and the poller follows a watch channel

- `Snapshot` gains `cluster: String`.
- The active cluster lives in a `watch::Sender<String>` in `AppState`.
- `poll_forever` waits on either its ticker or a change of that channel. On a change it
  polls at once.
- `poll_once(cluster)` records its result only if the snapshot still names that cluster,
  so a refresh of the old cluster that finishes after a switch is dropped.
- A switch:
  1. resets the snapshot to `{cluster: new}`, with no state, time or error
  2. notifies event streams, so pages show "Waiting for the first refresh of `new`"
  3. sends on the channel

Alternative: restart the poller task. That was rejected because the poller runs beside the
server in one `select!` and holds non-`'static` deps, so a channel is simpler.

### D3. `POST /cluster` switches, under the existing guard

- `POST /cluster` takes a form with `name` (axum's `form` feature, which uses
  `serde_urlencoded`, already in the tree).
- A name that isn't in the config is 404.
- Being a `POST`, it needs a same-origin `Origin`, and the session cookie, which the guard
  already enforces.
- An htmx request gets `HX-Redirect: /?tab=<tab>`, keeping the tab but dropping the
  namespace, which belongs to the old cluster. A plain form post gets a 303 to the same
  place.
- The header's cluster `<select>` sits in a form with `hx-post="/cluster"
  hx-trigger="change"`, and a hidden `tab` field.

### D4. Log streams keep the cluster they started on

`LogSource::stream` takes the cluster name. The `/logs` handler passes the active cluster
when the stream starts, so a switch doesn't move a running stream.

### D5. Displayed cluster comes from the snapshot

- The page title, the header's selected option and every JSON `cluster` field use the
  snapshot's cluster, which always matches the data shown.
- The options are every cluster name in the config, as loaded at start.

## Risks / Trade-offs

- [A switch to an unreachable cluster leaves pages waiting] → The refresh error shows as
  today ("no node connected …"), and switching back works.
- [The config is read once at start, so clusters added later aren't offered] → Restarting
  `skate ui` picks them up. Watching the file isn't worth it here.
