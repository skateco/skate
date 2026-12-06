# Proposal

## Why

The Nodes page shows one row per node: status, pod count, CPU, memory and disk. Skate already collects more than that and never shows it: swap, the CPU model and clock, the OS, the internal IP, the disk type, and the podman and OVS versions. It also doesn't collect the figures that best show a busy or recently rebooted node: load average and uptime. Nodes, alone among the kinds the UI lists, have no detail page to hold any of this.

## What Changes

- **Node detail page.** Each node in the Nodes table links to its own page, at `/cluster/nodes/<name>`, built like the other detail pages (`web-ui-detail-cards`):
  - a card with the node's name, status and message, Cordon or Uncordon, and a grid of its facts
  - the pods running on it, with links to their pages
  - It updates live, and says so when a refresh no longer finds the node.
- **Facts already collected, now shown:** OS (from `/etc/os-release`), architecture, kernel, internal IP, hostname, CPU model, CPU count and clock, memory and swap, root disk with its type, and the skatelet, podman and OVS versions.
- **New from the skatelet:** load average over 1, 5 and 15 minutes, uptime, and kernel version. They're sent with the system info skate already fetches on each refresh, so no new requests are made.
- **Older skatelets.** A node whose skatelet predates this change shows the new facts as unknown, with a hint to upgrade it, and everything else as before.
- **Fix:** an SSD root disk is reported as `ssd`, not `sdd`.
- **Out of scope:**
  - Per-pod CPU and memory, which is a follow-up change.
  - History or charts of any figure.
  - Changes to `skate get node`.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `web-ui`: adds the node detail page, and node names in the Nodes table link to it.

## Impact

- **skatelet (`src/skatelet/system.rs`):** `SystemInfo` gains optional `load_average`, `uptime_secs` and `kernel_version`, read with `sysinfo`. Older CLIs ignore them.
- **CLI (`src/node_client.rs`):** `HostInfo` gains the OS name parsed from the `os_release` the gateway already sends.
- **`src/api/nodes.rs`:** a `NodeDetail` view of one node; `/api/nodes` keeps its current fields.
- **`src/ui.rs`, `src/ui/views.rs`, templates:** the page and fragment routes, the card, and a link from each node's name.
- **No change** to the gateway protocol, the deploy path's requests, or `skate get node`.
