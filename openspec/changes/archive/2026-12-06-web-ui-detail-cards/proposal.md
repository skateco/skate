# Proposal

## Why

Detail pages show an object as a heading followed by its list row as a table. Lists can't be searched or sorted. Headlamp-style detail cards would make the key facts scannable, with metadata in a grid and actions at hand. A search box and sortable columns would make longer lists usable.

## What Changes

- **Detail pages.**
  - The heading becomes a card: the kind and name, the actions at its top right, and a grid of the object's fields with its status as a chip and its labels.
  - Below the card, sections show the parts each kind has, read from its applied manifest: containers and volumes for workloads and pods, ports and selector for Services, rules for Ingresses, and keys for ConfigMaps.
  - The manifest moves to the end, collapsed by default.
- **Lists.**
  - Each list page gets a search box that filters rows by name as you type, and sortable column headers.
  - Both run in TypeScript on the rendered table, with no server round trip. Without JavaScript the list is shown as today.
  - The search and sort state is kept in the URL hash, so it survives live updates and reloads.
- **Out of scope:** editing objects, and data that the snapshot doesn't already hold.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `web-ui`:
  - The requirement for detail pages gains the card, the kind's sections and the collapsed manifest.
  - New requirements cover list search and sorting.

## Impact

- **Rust, `src/ui/views.rs`:** a detail view model with a header, fields, labels and sections read from the manifest; actions move into the detail fragment.
- **Templates:** `detail.hbs`, `page.hbs` (the detail heading and actions move into the card), `section.hbs` and `nodes.hbs` (the search box).
- **TypeScript:** search and sorting that survive idiomorph swaps.
- **SCSS:** new `object`, `kv` and `list-tools` partials.
- **Depends on `web-ui-layout`**, which has merged.
