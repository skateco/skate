# Proposal

## Why

Detail pages show an object as a heading followed by its description. Lists can't be searched or sorted. Headlamp-style detail cards would make the key facts scannable, with metadata in a grid and actions at hand. A search box and sortable columns would make longer lists usable.

## What Changes

- **Detail pages.**
  - The heading becomes a card: a grid of metadata (namespace, labels, age, node, status chip), with the actions as icon buttons at its top right.
  - Below the card, sections cover the parts each kind has, such as containers, ports, volumes and keys.
  - Logs become a section of the page.
- **Lists.**
  - Each list gets a search box that filters rows by name as you type, and sortable column headers.
  - Both run in TypeScript on the rendered table, with no server round trip.
  - The search and sort state is kept in the URL hash, so it survives the live updates.
- **Out of scope:** editing objects, and kind-specific data that the snapshot doesn't already hold.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `web-ui`:
  - The requirement for detail pages gains the card layout and the actions in the card.
  - New requirements cover list search and sorting.

## Impact

- **Rust, `src/ui/views.rs`:** detail view models that split metadata from sections.
- **Templates:** `detail.hbs`.
- **TypeScript:** search and sorting that survive idiomorph swaps.
- **SCSS:** card, key-value grid and icon-button partials.
- **Depends on `web-ui-layout`.** Independent of `web-ui-overview`.
