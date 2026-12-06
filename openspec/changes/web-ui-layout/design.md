# Design

## Context

Today's UI is built like this:
- `page.hbs` renders a header with top tabs and a `#tab` container.
- `#tab` refreshes from `/fragments/{tab}` on each `sse:snapshot`, swapped with idiomorph.
- `Tab` (in `views.rs`) groups the kinds, and `sections.hbs` renders one table per kind in the tab.
- Actions render into `#action-panel`. They return just the panel for htmx requests and a full page otherwise.
- `skate.css` is about 220 lines of hand-written CSS, embedded with `include_str!` from `src/ui/css/`.
- `build.rs` already runs `npm run build` (tsc) when `src/ui/ts/` is newer than its output. Where npm can't run, it falls back to the existing output in `src/ui/static/`.

See proposal.md for the motivation.

## Goals / Non-Goals

**Goals:**
- Pages and their URLs are per kind, and the existing SSE and morph refresh works unchanged for each one.
- Styling follows a small set of documented rules that stylelint enforces.
- Every page still works without JavaScript, apart from the live updates and logs.

**Non-Goals:**
- The overview page (`web-ui-overview`).
- Detail-page cards, search and sorting (`web-ui-detail-cards`).
- A component framework, CSS-in-JS, or any runtime styling dependency.
- Copying Headlamp's code, assets or exact visuals. The layout pattern is the reference, not the look.

## Decisions

### D1. Routes: `/{group}/{kind}` pages and `/fragments/{kind}`

- **Page routes:**
  - Each kind gets a page at `/{group}/{kind}`, for example `/workloads/deployments` or `/cluster/nodes`.
  - Its fragment is served at `/fragments/{kind}`. The kind ids match the `/api/{kind}` ids that already exist.
  - The namespace stays in the `?namespace=` query.
- **Typed navigation:** a `Group` enum (Cluster, Workloads, Network, Storage, Config) and a `Listing` enum, one variant per list page, replace `Tab`. Each `Listing` names its group, and the sidebar is generated from `Listing::ALL`, so adding a list page adds its link. `Listing` is separate from `Kind` because `Kind` only covers kinds with detail pages, and Nodes and Secrets have none; `Kind::listing()` maps a detail page to its list.
- **`/` redirects** to `/cluster/nodes` until the overview change claims it.
- **Old tab URLs:**
  - `/?tab=<id>` gets a 308 redirect to that tab's first kind.
  - `networking` maps to `/network/services`.
  - The namespace query carries over to the new URL.
- **Alternative considered:** keeping tabs and adding anchors per kind. It's cheaper, but the pages stay long, and the overview needs a real page anyway.

### D2. Shell layout: CSS grid, server-rendered sidebar

- **Structure:**
  - `page.hbs` becomes a grid with the areas `header` and `sidebar main`.
  - The sidebar is a `<nav>` of `<details open>` groups, with the current link marked `aria-current="page"`. Groups collapse with no JavaScript.
- **Narrow screens:**
  - Below the `md` breakpoint the sidebar becomes an off-canvas drawer.
  - A menu button toggles a `data-drawer-open` attribute on `<body>`, in a few lines of TS.
  - Without JS, the sidebar stacks above the content instead.
- **Morphing:** `hx-boost` navigation morphs the whole body. The sidebar is in the body, so its highlight updates with no extra code.

### D3. Confirms in a `<dialog>`

- **Rendering:** action responses keep rendering the same `action.hbs` markup into `#action-panel`, which now sits inside a `<dialog id="action-dialog">`.
- **TS behaviour:**
  - After a swap into `#action-panel`, the TS calls `showModal()`. That gives focus trapping and Esc for free.
  - Cancel and Esc close the dialog.
  - An outcome stays in the dialog until the user closes it.
- **Without JS:** the server's full-page response renders the panel inline, as it does today. The dialog element isn't used.
- **Alternative considered:** a CSS-only `:target` modal. It doesn't trap focus and breaks the back button.

### D4. SCSS structure and rules

Directory layout:

```
src/ui/scss/
  skate.scss          entry point; only @use lines, in cascade order
  abstracts/          no CSS output
    _tokens.scss      $space, $radius, $font-size, $z maps; $breakpoints
    _mixins.scss      from($bp), focus-ring, visually-hidden
    _index.scss       @forward of the above
  base/               _theme.scss (custom properties), _reset.scss, _type.scss
  layout/             _shell.scss, _header.scss, _sidebar.scss
  components/         _button, _chip, _table, _dialog, _status, _logs, _forms
```

Rules:
- **Modules.** Use `@use` and `@forward` only. `@import` is deprecated in dart-sass.
- **Colours.** Colours are CSS custom properties defined in `base/_theme.scss`, with a dark set under `prefers-color-scheme: dark`. Dark mode stays a runtime switch, and a later manual theme toggle only needs to set an attribute.
- **SCSS variables.** They hold compile-time scales only: spacing, radius, type, z-index and breakpoints, read with `map.get` through small functions such as `space(2)`.
- **No literals in components.** Component partials contain no raw colours or pixel lengths; they use custom properties or scale functions.
- **Naming.**
  - BEM classes: `.sidebar__link--current`, `.chip--failed`.
  - One block per partial, named after it.
  - Nesting goes at most two levels deep, and is used only for `&__element`, `&--modifier` and states.
- **Templates and state.** Templates use classes only. State goes in attributes (`aria-current`, `[open]`, `.htmx-request`), not in extra classes.
- **Enforcement.** Stylelint 17 with `stylelint-config-standard-scss` 17, plus:
  - `max-nesting-depth: 2`
  - `selector-class-pattern` for BEM
  - `color-no-hex` and `color-named` outside `base/_theme.scss`
  - `unit-disallowed-list: px` outside `abstracts/` and the theme, so lengths come from tokens
  - Version 17 because stylelint 18 needs Node 22.22, newer than the devenv's 22.21.

Alternatives considered:
- **Plain CSS with nesting.** Workable, but there are no maps or mixins for the breakpoint and spacing scales.
- **Tailwind.** It moves styling into the templates and needs its own build tooling; the user asked for SCSS.

### D5. Build: compile SCSS with the TypeScript

- **npm scripts:**
  - `npm run build` runs `build:ts` (tsc) and then `build:css`, which is `sass src/ui/scss/skate.scss src/ui/static/skate.css --style=compressed --no-source-map`.
  - `npm run lint` runs stylelint.
- **`build.rs`:**
  - The freshness check covers both `src/ui/ts/` and `src/ui/scss/`.
  - It emits `rerun-if-changed` for `src/ui/scss/`.
  - The npm fallback is unchanged, and applies to `skate.css` too.
- **Embedding and CI:**
  - `ui.rs` embeds `ui/static/skate.css`, and `src/ui/css/` is deleted.
  - CI runs `npm ci && npm run lint`.
- **Why the npm `sass` package:** it's pure JS (dart-sass), so it needs nothing beyond the Node that devenv already provides. The `grass` crate was considered for compiling in `build.rs`, but it lags dart-sass on module features, and the TS step needs npm anyway.

### D6. Status chips

- **Rendering:** view-model cells gain an optional `tone` with the values `good`, `bad`, `warn` and `neutral`. Status columns render as `<span class="chip chip--{tone}">`.
- **Where the tone comes from:** it's decided in Rust from the same status strings as today (`Running`, `Ready`, `Failed`, `Unhealthy` and so on), so the templates stay logic-free.

## Risks / Trade-offs

- **[Generated CSS is no longer in git.]** Builds where npm can't run, such as cross containers, need the generated file present, as `ui.js` already does. → The existing fallback and error message cover this. The README build notes gain one line.
- **[Old bookmarks.]** → The 308 redirect from `/?tab=`.
- **[`hx-boost` morphing a dialog that is open.]** → The dialog sits outside `#tab`, and snapshot morphs only touch `#tab`.
- **[A page per kind means more requests for users who scanned whole tabs.]** → Every page is a single small table. This is accepted.

## Migration Plan

This is a single PR in the stack. Rolling back means reverting it. Nothing persistent changes.
