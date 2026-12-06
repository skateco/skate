# Spec Delta

## ADDED Requirements

### Requirement: One page per resource kind
The UI SHALL give each kind its own page, with its own URL, listing the same objects and the same columns as `skate get` for that kind, from the latest snapshot. The kinds are Nodes, Deployments, DaemonSets, CronJobs, Pods, Services, Ingresses, PVCs, ConfigMaps and Secrets.

#### Scenario: Deployments page
- **WHEN** the user opens the Deployments page for a cluster running Deployment `api` with two ready pods
- **THEN** the page lists `api` with its ready count, and no other kind's table

#### Scenario: Pods page
- **WHEN** the user opens the Pods page for that cluster
- **THEN** both pods are listed with their status, restarts and the node each runs on

#### Scenario: Empty kind
- **WHEN** a kind has no objects in the selected namespace
- **THEN** its page says so instead of showing an empty table

### Requirement: Sidebar navigation
Every page SHALL show a sidebar grouping the kind pages under Cluster (Nodes), Workloads (Deployments, DaemonSets, CronJobs, Pods), Network (Services, Ingresses), Storage (PVCs) and Config (ConfigMaps, Secrets). The link to the current page SHALL be marked as current, and following a link SHALL keep the selected namespace.

#### Scenario: Current page marked
- **WHEN** the user is on the Services page
- **THEN** the sidebar's Services link is marked as the current page, and no other link is

#### Scenario: Namespace kept
- **WHEN** the user follows the sidebar's Pods link with namespace `web` selected
- **THEN** the Pods page opens filtered to `web`

#### Scenario: Without JavaScript
- **WHEN** JavaScript is disabled
- **THEN** the sidebar's links still navigate between pages

### Requirement: Sidebar on narrow screens
On screens too narrow for the sidebar beside the content, the sidebar SHALL be hidden behind a menu button that opens and closes it, and choosing a link SHALL close it.

#### Scenario: Phone width
- **WHEN** the UI is opened at a width of 375px
- **THEN** the content uses the full width, the menu button opens the sidebar, and choosing a link opens that page with the sidebar closed

### Requirement: Old tab URLs redirect
A URL using the former `tab` query parameter SHALL redirect permanently to the first kind page of that tab (Nodes, Deployments, Services, PVCs or ConfigMaps), keeping its namespace.

#### Scenario: Bookmarked tab
- **WHEN** a request is made for `/?tab=networking&namespace=web`
- **THEN** it is redirected to the Services page filtered to `web`

### Requirement: Confirm steps open as a dialog
With JavaScript, an action's confirm step and its outcome SHALL open in a modal dialog that Esc or Cancel closes without acting. Without JavaScript, the confirm step SHALL render on the page as before.

#### Scenario: Cancel with Esc
- **WHEN** the user opens Delete on ConfigMap `app` and presses Esc
- **THEN** the dialog closes and nothing is deleted

#### Scenario: No JavaScript
- **WHEN** JavaScript is disabled and the user chooses Restart on Deployment `web`
- **THEN** the confirm step renders on the page and restarting still works

### Requirement: Filter kind pages by namespace
The UI SHALL offer a namespace filter that applies to every kind page. With no namespace
selected, pages SHALL list every namespace except skate's internal `skate` namespace, as
`skate get` does. The kind and the selected namespace SHALL be part of the page URL, so
reloading or sharing the URL shows the same view.

#### Scenario: Filter a page
- **WHEN** the user selects namespace `web` on the Deployments page
- **THEN** only Deployments in `web` are listed, and the URL names the Deployments page and `web`

#### Scenario: Internal namespace hidden by default
- **WHEN** no namespace is selected
- **THEN** no page lists objects in the `skate` namespace

## MODIFIED Requirements

### Requirement: Secrets are shown without values
The Secrets page and its JSON SHALL show each Secret's name, namespace and key names, and
SHALL NOT include any Secret value.

#### Scenario: Secret keys only
- **WHEN** the cluster holds Secret `db` with key `password`
- **THEN** the Secrets page lists `db` with the key `password`, and neither the page nor `/api/secrets` contains the value

### Requirement: Updates are pushed after each refresh
The UI SHALL push an event to open pages after each refresh of the cluster, and the
visible kind page SHALL update from it without a reload. Every kind page SHALL show the time of the
snapshot it displays, so a page that stopped updating is visibly stale.

#### Scenario: New pod appears
- **WHEN** a refresh finds a new pod while the Pods page is open
- **THEN** the pod appears on the page after that refresh, with no reload, and the page's time moves to that refresh

#### Scenario: Stopping the UI
- **WHEN** the user stops `skate ui` with Ctrl-C while pages are open
- **THEN** the command exits promptly, without waiting for the pages' event streams to close

## REMOVED Requirements

### Requirement: Show every resource kind in tabs
**Reason**: Replaced by one page per kind, reached from a sidebar.
**Migration**: See "One page per resource kind", "Sidebar navigation" and "Old tab URLs redirect"; old `/?tab=` links redirect.

### Requirement: Filter by namespace
**Reason**: Restated for kind pages instead of tabs.
**Migration**: See "Filter kind pages by namespace".
