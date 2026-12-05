# Proposal

## Why

`skate ui` shows the cluster it was started with (`--context`, or the config's current
context). Someone with several clusters in `~/.skate/config.yaml` has to stop it and start
it again to look at another one. This is the last piece of the plan's read-only phase: a
cluster switcher in the header.

## What Changes

- The header's cluster name becomes a menu of every cluster in the config. Choosing one
  switches the running `skate ui` to it, for every open page.
- On a switch the server:
  - drops the old cluster's snapshot
  - starts refreshing the new one at once
  - pushes an update, so open pages show "Waiting for the first refresh of `<cluster>`"
    and then the new data
  - leaves running log streams on the old cluster until their pages close
- The switch is a `POST`, held to the existing same-origin and token rules. It changes
  only the UI process: `~/.skate/config.yaml` and the CLI's current context are not
  written.
- The page title and JSON responses name the cluster they show, so a page or a script
  can tell which cluster its data came from.
- Fix: `--context` now takes effect. `Config::active_cluster` preferred the config's
  current context over the name it was given, so every command ignored `--context`
  whenever a current context was set. The refresh also loaded the current context's cached
  state rather than the connected cluster's. The switcher depends on both.
- Not in this change: per-tab clusters, editing the config, and any action.

## Capabilities

### New Capabilities

(none)

### Modified Capabilities

- `web-ui` (introduced by `add-web-ui-shell`, not yet archived): adds the cluster switcher.

## Impact

- Client:
  - `ui.rs`: the active cluster becomes switchable; the poller and log streams read it,
    and there is a switch route
  - `ui/templates/page.hbs`, `ui/css/skate.css`
- No new dependencies. No change to the CLI, the config file, the skatelet or the nodes.
- Stacked on PR #344 (`web-ui-detail-logs`).
