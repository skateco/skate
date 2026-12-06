# Proposal

## Why

`skate ui` puts every kind behind five top tabs. Each tab stacks several tables, so finding one kind means scrolling. Confirms also open inline above the content. A Headlamp-style layout fixes both: a sidebar, one page per kind, and modal confirms. It also gives the coming overview and detail-card changes somewhere to live.

The stylesheet is one flat CSS file. Reworking the look is a chance to put the styling on a structure that stays maintainable as the UI grows.

## What Changes

- **Sidebar.** A left sidebar replaces the top tabs. Its groups are Cluster (Nodes), Workloads, Network, Storage and Config. Each group expands to one link per kind, and the current page is highlighted. On narrow screens the sidebar becomes a drawer opened from a menu button.
- **One page per kind.** Each kind gets its own page, such as `/workloads/deployments` or `/config/secrets`, with the same table as today. **BREAKING:** `/?tab=<tab>` URLs now redirect to their tab's first kind. The namespace stays in the query string.
- **Header bar.** The header holds the cluster switcher, the namespace filter and the live badge.
- **Confirm dialogs.** Confirms open in a modal dialog when JavaScript is available. Without JavaScript the confirm still renders as part of the page.
- **Reskin.**
  - A dense, Material-inspired look built from our own styles, with no Headlamp code or assets.
  - Status chips for states such as Ready, Running and Failed.
  - Light and dark themes stay.
- **SCSS.**
  - The stylesheet is rewritten in SCSS under `src/ui/scss/`, with tokens, mixins and one partial per component.
  - It is compiled at build time like the TypeScript, and the hand-written `src/ui/css/skate.css` is removed.
  - Stylelint checks the SCSS.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `web-ui`:
  - The requirement for tabs is replaced by sidebar navigation and per-kind pages.
  - The namespace filter's URL rule now refers to the kind page instead of the tab.
  - New requirements cover the redirect from tab URLs and the narrow-screen drawer.

## Impact

- **Rust, `src/ui.rs` and `src/ui/views.rs`:**
  - Page routes and the layout's view model.
  - Fragment routes for each kind.
  - The redirect from `/?tab=`.
- **Templates:** `page.hbs` gains the shell, the sidebar and the dialog container. `sections.hbs` and `section.hbs` render a single kind.
- **TypeScript:** open and close the dialog, and toggle the drawer.
- **Build:**
  - `package.json` adds the dev dependencies `sass`, `stylelint` and `stylelint-config-standard-scss`.
  - `build.rs` compiles the SCSS into `src/ui/static/skate.css` and watches `src/ui/scss/`.
  - CI runs stylelint.
- **No change** to the JSON API, the actions, logs, the cluster switch or security.
