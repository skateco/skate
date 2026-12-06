# Design

## Context

See proposal.md for why. Today `ui.rs` keeps a `Snapshot` of node summaries, the refresh
time and errors behind an `RwLock`. The page shell renders a nodes fragment that htmx
re-fetches every 5 seconds. Every request goes through the `guard` middleware (token,
cookie, Host and Origin checks, CSP `default-src 'self'`). `api` has a list function and
summary for every kind.

## Goals / Non-Goals

**Goals:**
- Every `skate get` kind in a tab, filtered by namespace, kept current by a push after
  each refresh.
- No hand-written client code: htmx attributes and the SSE extension only.

**Non-Goals:**
- Detail views, logs, a "not live" indicator and TypeScript (the next change).
- The cluster switcher (the change after).
- Changing how or how often the cluster is refreshed.

## Decisions

### D1. The snapshot keeps the refreshed state

`Snapshot.nodes` becomes `state: Option<Arc<ClusterState>>`, with `taken_at`, `error` and
`connect_errors` as before. A tab's rows come from calling its `api` list function on the
state when the fragment is requested. A refresh is only every few seconds and a list is
cheap, so precomputing every kind isn't worth it. The `Arc` lets a request clone it out of
the lock and render without holding the lock.

### D2. One page route, one fragment route per tab, all in the URL

- `GET /?tab=<tab>&namespace=<ns>` renders the full page with that tab's fragment inline.
  The tab defaults to `nodes`, and the namespace to none.
- `GET /fragments/<tab>?namespace=<ns>` renders only the tab body.
- Tab links and the namespace form are plain links and a GET form to `/`, with
  `hx-boost="true"` on the page. htmx then fetches and swaps them without a reload, pushes
  the URL to history, and they still work without JavaScript.
- The namespace form submits on change (`hx-trigger="change"`). Its options are every
  namespace in the snapshot, from objects and pods, sorted, including `skate` so it can be
  chosen explicitly.

Alternative: tabs that only swap fragments, keeping the namespace in client state. That
was rejected because it needs client code, and reload or sharing would lose the view.

### D3. Server-sent events from a watch channel

`AppState` gets a `tokio::sync::watch` channel carrying a refresh counter. `poll_once`
bumps it after it records each result, including failed refreshes, so the error shows. The
`GET /events` handler (behind `guard`) subscribes and sends `event: snapshot` each time it
changes, with axum's `Sse` and a keep-alive comment every 15 seconds. The body element has
`hx-ext="sse" sse-connect="/events"`. The tab container has
`hx-get="/fragments/<tab>?namespace=<ns>" hx-trigger="sse:snapshot"`, so only the visible
tab re-fetches, and many tabs still cost one SSH refresh.

The 5-second fragment polling goes away.

### D4. Event streams end on shutdown

axum's graceful shutdown waits for open connections, and an SSE response never finishes
by itself, so an open page would keep Ctrl-C from exiting. A second `watch` channel
signals shutdown: the Ctrl-C future sets it before the server starts draining, and each
event stream ends when it fires.

### D5. Templates and JSON per kind

Each tab is a handlebars partial (`nodes`, `workloads`, `networking`, `storage`,
`config`). The partials get view rows formatted in Rust, as `NodeRow` does today, reusing
the `get` list items' formatting for ages and ready counts so the columns match
`skate get`. Each kind also gets a JSON route `/api/<kind>?namespace=` that returns
`{cluster, taken_at, error, connect_errors, items}`, with the kind's `api` summaries as
`items`. The summaries leave out manifests, and secret summaries carry key names only.

### D6. The SSE extension comes from npm like htmx

`htmx-ext-sse` (0BSD) is pinned in `package.json`. `build.rs` copies
`dist/sse.min.js` and its licence into `src/ui/static/`, and it is served at
`/static/sse.min.js`. It runs under the existing CSP: same-origin script and
`EventSource`, and no eval.

## Risks / Trade-offs

- [A page that loses its event stream shows stale data without saying it is offline] →
  Every tab shows its snapshot's time. The live indicator comes with the next change's
  client code.
- [Boosted navigation swaps the body; the SSE connection must survive] → `sse-connect` is
  on `<body>`, which a boost keeps, swapping only its contents. A router test checks that
  the page and each fragment carry the right attributes; a manual check in a browser
  confirms the stream stays open across tab changes.
- [A listing could be slow for a big cluster when rendered per request] → Lists are
  in-memory filters over a snapshot of a few nodes; if that changes, render each kind once
  per refresh instead.
