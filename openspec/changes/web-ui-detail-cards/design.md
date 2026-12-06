# Design

## Context

- `views::detail` builds a detail page from the snapshot: the object's list row as `fields`, the pods behind a workload or PVC, and the applied manifest as YAML. `detail.hbs` shows them as a key-value table and cards.
- `page.hbs` renders a detail page's heading and action buttons above `#view`, outside the part that morphs on each refresh.
- `applied_manifest` already turns each kind's stored or live manifest into a `serde_yaml::Value` before rendering it.
- Lists are server-rendered `.table`s inside `#view`, re-fetched and morphed in on each `sse:snapshot`. `skate get` prints ages such as `5m`, `2h` or `3d`.

## Goals / Non-Goals

**Goals:**
- A detail page reads top-down: what it is and what you can do, its fields, its parts, then the raw manifest.
- Search and sort that need no server change, keep working across live updates, and leave pages fully usable without JavaScript.

**Non-Goals:**
- Editing, or new data from the nodes.
- Server-side search, sort or paging.
- Icons: actions keep text labels.

## Decisions

### D1. The header card lives in the detail fragment

- `detail.hbs` renders a `.object` card: the kind label and the name as the page's `<h1>`, the action buttons at its top right, a `.kv` grid of the list row's fields (the STATUS and READY fields as chips, using the existing tones), and the labels as chips.
- The actions move from `page.hbs` into the fragment. They're plain links with `hx-get` into `#action-panel`, which morphing keeps working, as the Nodes table's Cordon buttons already show. `Layout` loses `heading` and `actions`; the no-JS panel stays in the page.
- Labels are `metadata.labels` from the manifest, without skate's own `skate.io/` labels, sorted by key.
- **Alternative considered:** keeping the heading outside `#view` and the fields inside. The card would be split across the morph boundary.

### D2. Sections are read from the manifest

A `sections(kind, &Value)` function in `views.rs` returns `Section`s, reusing `section.hbs`:
- **Containers** (Deployment, DaemonSet, CronJob, Pod): name, image, ports (`80/TCP`), from the pod spec at `spec`, `spec.template.spec` or `spec.jobTemplate.spec.template.spec`.
- **Volumes** (same kinds): name, and its source as type and name, such as `configMap app-config` or `persistentVolumeClaim db-data`.
- **Ports** (Service): name, port, target port, protocol. **Selector** is a field in the card.
- **Rules** (Ingress): host, path, and backend as `service:port`.
- **Keys** (ConfigMap): key names from `data` and `binaryData`, never values.
- A kind with nothing in a section leaves it out. A manifest that's missing leaves only the card, the pods and the manifest's error.

### D3. The manifest is collapsed

- The manifest card becomes `<details class="card">` with a `<summary>` title, closed by default. It works without JavaScript.
- Morphing would close it on each refresh, so the TS keeps the `open` state of `details[data-keep-open]` across swaps.

### D4. Search and sort in TypeScript

- Tables that can be searched and sorted carry `data-list`: `Section` gains a `list` flag, set only by list pages. The Nodes table gets it too; the tables on detail pages don't.
- **Search:** the server renders a hidden `.list-tools` block with the search box above each list; the TS unhides it. It matches the text of the `NAME` column (the first column where there's none, as on Nodes), ignoring case, and hides other rows. With no matches it hides the table and shows "Nothing matches."
- **Sort:** the TS wraps each header's text in a `<button>`, and sets `aria-sort` on the sorted header. It compares with `Intl.Collator` with `numeric: true`, and ages like `5m`, `2h3m` or `3d` are converted to seconds first. Ties keep the server's order.
- **State:** `#q=<text>&sort=<column>&dir=asc|desc`, read on load and written with `history.replaceState`, so it doesn't add history entries. It's reapplied after each `htmx:afterSettle` on `#view`, so a live update keeps the search and sort.
- **Why the hash:** the server never sees it, so links, the namespace filter and fragments stay unchanged.

### D5. Styles

- New partials, one block each: `components/_object.scss` (the header card), `_kv.scss` (the field grid, as many columns as fit), and `_list-tools.scss` (the search box and the no-match line). Sort buttons get a `table__sort` element in `_table.scss`, and the manifest's card a `manifest-card` block in `_manifest.scss`.
- The styles the new card replaces go: the `.actions` bar, the `.fields` table and `.page-title`.
- They follow the layout change's D4 rules.

## Risks / Trade-offs

- **[Morphing the actions.]** → Router tests check the action links, and the browser check opens a confirm from the card.
- **[Manifests of unexpected shape.]** → Reading is lenient: missing or odd fields leave a section out rather than failing the page.
- **[Hash state leaks between pages.]** → The sidebar's links have no hash, so each page starts clean.

## Migration Plan

A single PR stacked on the archive of `web-ui-overview`. Rolling back means reverting it.
