# Tasks

## 1. SCSS build

- [x] 1.1 Add the dev dependencies `sass`, `stylelint` and `stylelint-config-standard-scss`, and the scripts `build:ts`, `build:css`, `build` and `lint`. Add `.stylelintrc.json` with the D4 rules. Verify that `npm ci && npm run build && npm run lint` succeeds
- [x] 1.2 Port today's `skate.css` into the D4 structure with no visual change: tokens, theme, base and one partial per existing component. Delete `src/ui/css/`, and embed the generated `ui/static/skate.css`. Verify that `npm run lint` passes, that `cargo test` passes, and that a side-by-side browser check of the Nodes and Workloads pages shows no difference. Checked on 2026-12-06 against `home`, read-only: the computed styles of every element under the old and new CSS matched on the Nodes, Workloads, Deployment detail (logs open) and delete confirm pages. The only difference was the letter case of the monospace font names, which doesn't change the font
- [x] 1.3 Extend `build.rs` so the freshness check and `rerun-if-changed` cover `src/ui/scss/`, with the same npm fallback as the TS (D5). Add `npm run lint` to CI, and a line to the README's build notes. Verify that touching a partial rebuilds the CSS on `cargo build`, and that a build with `PATH` lacking npm and an existing output only warns

## 2. Routes and navigation

- [x] 2.1 Replace `Tab` with `Group`, and give each `Kind` its group, its page path and its fragment path (D1). Verify with unit tests that each kind maps to its group and paths, and that the sidebar order matches the spec
- [x] 2.2 Add the `/{group}/{kind}` page routes and `/fragments/{kind}`, make `/` redirect to `/cluster/nodes`, and send 308 from `/?tab=` to the tab's first kind, keeping `namespace`. Verify with router tests:
  - each kind page lists only its kind
  - an empty kind shows its message
  - the Secrets page has no values
  - every old tab id redirects correctly, keeping the namespace
  - an unknown kind gives 404
  - the namespace filter and the snapshot time work per page
- [x] 2.3 Update `fragment_url` and the SSE refresh to work per kind. Verify with a router test that `/fragments/pods` returns the Pods table, and with the browser check in 4.2 that a new pod appears without a reload

## 3. Shell, dialog and reskin

- [x] 3.1 Rework `page.hbs` into the grid shell: a header bar with the cluster switcher, the namespace filter and the live badge, and a sidebar of `<details>` groups with `aria-current` on the current link and the namespace kept in each link (D2). Verify with router tests that the current link is marked and that links carry `?namespace=`
- [x] 3.2 Add the narrow-screen drawer, with a menu button, the `data-drawer-open` toggle in `ui.ts`, closing on navigation, and stacking when JS is off. Verify with `tsc --strict`, and in a browser at 375px with JS on and off
- [x] 3.3 Move `#action-panel` into `<dialog id="action-dialog">`. `ui.ts` opens the dialog after a swap and closes it on Cancel or Esc, while the no-JS full-page render stays inline (D3). Verify with `tsc --strict`, a router test that the no-JS confirm still renders inline, and the browser check in 4.2
- [x] 3.4 Add `tone` to the view-model cells and render status cells as chips (D6). Write the new layout, sidebar, header, chip, dialog and table styles following D4. Verify with unit tests of the tone mapping and with `npm run lint`

## 4. Docs and checks

- [x] 4.1 Update the README's Web UI section for the sidebar, the per-kind URLs and the redirect. Verify by reading it against the spec
- [x] 4.2 Run `cargo fmt --check`, `cargo clippy --all-targets`, `cargo test` (inside `devenv shell` with `SQLX_OFFLINE=1`) and `npm run lint`, then check in a browser against `home`, read-only, in light and dark and at 375px. Check:
  - sidebar navigation keeps the namespace
  - an old tab URL redirects
  - a live update arrives on the Pods page
  - a confirm dialog opens and closes with Esc without acting (no action is confirmed on `home`)
  Verify that everything passes, and note what the check found. Checked on 2026-12-06 against `home`, read-only. fmt, tests (627), `npm run lint` and `tsc` pass. Clippy reports no warnings in `src/ui/` or `build.rs`; its other warnings are outside this change. In the browser:
  - the token link lands on `/cluster/nodes`
  - sidebar links keep the namespace and mark the current page
  - `/?tab=networking&namespace=homepage` redirected to `/network/services?namespace=homepage`
  - the Pods page got two snapshot updates in 11s
  - Delete on a ConfigMap opened a modal with focus in the name field; Esc and Cancel each closed it with nothing posted
  - at 375px the menu button opens the drawer over a scrim, following a link closes it, and wide tables scroll inside their card
  - light and dark both render as intended
  - fixes from the check: Cancel needed a capture-phase handler to beat htmx's boost, cell links got their own class so buttons in cells aren't restyled, and table cells no longer wrap
  - not checked in the browser: the no-JS layout, where the sidebar stacks above the content. Router tests cover the inline confirm without JS

## Workflow follow-up

- Stack the PR on the current top of the web UI stack with `gh stack add`.
- Archive the change once it has merged.
