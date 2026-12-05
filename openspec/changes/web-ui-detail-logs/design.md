# Design

## Context

See proposal.md for why. After `web-ui-list-views`:
- `skate ui` renders tabs from a snapshot of the cluster state, and pushes `snapshot`
  events over `/events`.
- Pages use htmx with `hx-boost`, under a CSP of `default-src 'self'`, so no inline
  script or eval.
- `api::logs` streams `LogChunk`s from every node through a channel.
- `api::pod_source` builds a pod's neat manifest. The manifest export that
  `get -o yaml --neat` uses (`export_manifest`, `to_manifest`) lives in `get::lister`.
- `SshManager` is `Sync` but not `Send`, so a future that holds a connection can't move
  to another task.

## Goals / Non-Goals

**Goals:**
- Detail pages that update with the snapshot, and live logs that stop on the nodes when
  the page goes away.
- The first TypeScript, kept to what needs client code: the log view and the connection
  indicator.

**Non-Goals:**
- Actions, copying YAML, the cluster switcher.
- A client-side framework or bundler.

## Decisions

### D1. Detail routes mirror the lists

- `GET /view/{kind}/{namespace}/{name}` renders a full page, with the header of the tab
  the kind belongs to.
- `GET /fragments/view/{kind}/{namespace}/{name}` renders its refreshing part.
- Kinds: `deployment`, `daemonset`, `cronjob`, `pod`, `service`, `ingress`, `pvc`,
  `configmap`. Anything else, `secret` included, is 404.
- The refreshing part re-fetches on `sse:snapshot`, as tabs do. It holds the object's list
  row (the same `skate get` columns, as a two-column table), the pods behind it, and the
  manifest in a `<pre>`.
- The logs view sits outside the refreshing part, so a snapshot never replaces a running
  stream.
- In the lists, each row's name cell links to its detail page. Secrets have no link.

### D2. `api` finds one object and its pods

- `export_manifest` and `to_manifest` move from `get::lister` to `api::manifest`. `get`
  imports them from there.
- `api::workload_pods(state, kind, namespace, name)` returns the `PodSummary`s whose skate
  label matches:
  - Deployment for `deployment`
  - Daemonset for `daemonset`
  - Cronjob for `cronjob`

  The DaemonSet match is by the DaemonSet label, unlike `get daemonset`'s listing, which
  is left as is.
- A detail shows a pod's manifest from `pod_source::neat_pod`. When that has no original,
  it says so, as `get pod --neat` does.
- PVCs use `api::describe_pvc`. The other kinds take their one object from the catalogue
  by type, namespace and name.

### D3. Log streams run in their own task, behind a limit

`GET /logs/{kind}/{namespace}/{name}?tail=N` returns an SSE stream:
- an `event: log` per chunk, whose data is the `LogChunk` as JSON
- a final `event: end`, listing each node's error, if `api::logs` returns
- `tail` is 1 to 10000, or 0 for everything, and defaults to 100

Each stream runs `cluster_connect` and `api::logs` with `follow` in a spawned task, which
sends on a channel the SSE stream reads. The stream owns a guard that aborts the task when
it's dropped. Dropping the task drops its gateway sessions and SSH channels, which ends
the `podman logs -f` on the nodes. A browser check confirms this (risks below).

A `tokio::sync::Semaphore` in `AppState` caps concurrent streams at 8. Its permit lives in
the same guard. A request when none is free gets 429.

The handler needs the UI's SSH deps, so `AppState` gets an `Arc<dyn LogSource>`. In
`skate ui` that is built from the deps, the config and the context. Tests use one that
replays scripted chunks. For the task to be spawned, `SshManager` becomes `Send`
(implementations are unit structs and mocks, all `Send`), and `SkateDeps` derives `Clone`.

### D4. TypeScript compiled by `tsc`, kept out of the rebuild loop

- `src/ui/ts/ui.ts` (plus `tsconfig.json`) compiles with `typescript` from npm to
  `src/ui/static/ui.js`, which is gitignored like the other static files. It is served at
  `/static/ui.js` and loaded with `defer`.
- `tsc` from `typescript` 5.9 has no native binary, so it runs wherever Node does.
  That's why it's used rather than esbuild, or `typescript` 7, which is the native Go
  compiler with a package per platform. A single file needs no bundler.
- `build.rs` runs `npm run build` only when a `.ts` file or `tsconfig.json` is newer than
  `ui.js`, or `ui.js` is missing. Unchanged builds then don't rewrite it and loop cargo's
  change detection. A TypeScript edit costs one extra rebuild: `tsc` writes `ui.js` during
  the build, so the next build sees it change once.
- `build.rs` declares `rerun-if-changed` for `src/` and the manifests. Cargo's default
  ignores gitignored files, so deleting `src/ui/static/` would otherwise not rebuild it. Without npm it uses the `ui.js` that's there, and fails if there's
  none.
- The sind cross build script runs `npm run build` on the host. `hack/lima-build` ships
  `src/ui/static/` to its VM along with `node_modules`.

### D5. What the script does

- **Connection indicator:** on `htmx:sseError` from the page's event source, it adds
  `offline` to `<body>`, and on `htmx:sseOpen` it removes it. CSS shows a "Not live"
  badge in the header while `offline` is set.
- **Log view:** it sets up any `[data-logs]` element as htmx loads it (`htmx:load`), but
  streams only after the user presses "Show logs", and stops on "Hide logs" or when the
  element leaves the page. So opening a detail page costs no SSH sessions for logs.
  - It opens an `EventSource` on the element's URL and splits chunks into lines per node
    and stream.
  - Lines are appended as text nodes, never HTML, prefixed with the node.
  - On `end` or an error it closes the source rather than letting the browser reconnect,
    which would replay the tail, and shows why.
  - Controls are a tail select (100, 1000, all), which restarts the stream, Pause/Resume,
    which buffers lines while paused, and Download, which saves the received text through
    a `Blob` URL.
- The script holds no other state, and pages still work without it, except logs and the
  badge.

### D6. Default refresh of 5 seconds

`--refresh-interval` defaults to 5. Each refresh is one system-info request per node over
SSH connections opened per refresh. A 5-second interval is fine for a few nodes, and the
flag remains for bigger clusters.

### D7. Refreshes morph the page rather than replace it

A refresh used to replace the refreshing container's HTML. At a 5-second interval that
often destroyed the link being clicked, and a click was lost:
- if the press and release straddled a swap, the browser sent the click to neither link
- if a swap landed while the navigation was in flight, htmx showed the new page without
  pushing its URL

The container now swaps with htmx's morph extension (`idiomorph`, 0BSD, from npm like htmx),
`hx-swap="morph:innerHTML"`, which updates only what changed, so unchanged links and rows
keep their elements. Boosted navigation still replaces the page.

## Risks / Trade-offs

- [Aborting the task might not stop `podman logs -f` on the node] → Dropping the SSH
  channel closes it, and the gateway ends the request when its input closes. Check it
  manually: open a pod's logs, leave the page, and check on the node with read-only
  `ps` that no `podman logs` is left.
- [Each stream opens SSH sessions to every node] → The semaphore caps them at 8. Streams
  end when pages go away.
- [`SshManager: Send` touches a shared trait] → It's a bound every implementation already
  meets. The compiler checks it.
- [A 5-second refresh triples SSH load against 15] → It's one request per node per
  refresh, and the flag remains.
