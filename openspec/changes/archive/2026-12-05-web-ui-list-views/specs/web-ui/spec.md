# Spec Delta

## ADDED Requirements

### Requirement: Show every resource kind in tabs
The UI SHALL show, besides the Nodes tab, a Workloads tab (Deployments, DaemonSets,
CronJobs and pods), a Networking tab (Services and Ingresses), a Storage tab (PVCs) and a
Config tab (ConfigMaps and Secrets). Each list SHALL show the same objects and the same
columns as `skate get` for that kind, from the latest snapshot.

#### Scenario: Workloads tab
- **WHEN** the user opens the Workloads tab for a cluster running Deployment `api` with two pods
- **THEN** the tab lists `api` with its ready count, and both pods with their status, restarts and the node each runs on

#### Scenario: Empty kind
- **WHEN** a tab's kind has no objects in the selected namespace
- **THEN** the tab says so instead of showing an empty table

### Requirement: Secrets are shown without values
The Config tab and its JSON SHALL show each Secret's name, namespace and key names, and
SHALL NOT include any Secret value.

#### Scenario: Secret keys only
- **WHEN** the cluster holds Secret `db` with key `password`
- **THEN** the Config tab lists `db` with the key `password`, and neither the page nor `/api/secrets` contains the value

### Requirement: Filter by namespace
The UI SHALL offer a namespace filter that applies to every tab. With no namespace
selected, tabs SHALL list every namespace except skate's internal `skate` namespace, as
`skate get` does. The selected tab and namespace SHALL be part of the page URL, so
reloading or sharing the URL shows the same view.

#### Scenario: Filter a tab
- **WHEN** the user selects namespace `web` on the Workloads tab
- **THEN** only objects in `web` are listed, and the URL carries the tab and `web`

#### Scenario: Internal namespace hidden by default
- **WHEN** no namespace is selected
- **THEN** no tab lists objects in the `skate` namespace

### Requirement: Updates are pushed after each refresh
The UI SHALL push an event to open pages after each refresh of the cluster, and the
visible tab SHALL update from it without a reload. Every tab SHALL show the time of the
snapshot it displays, so a page that stopped updating is visibly stale.

#### Scenario: New pod appears
- **WHEN** a refresh finds a new pod while the Workloads tab is open
- **THEN** the pod appears in the tab after that refresh, with no reload, and the tab's time moves to that refresh

#### Scenario: Stopping the UI
- **WHEN** the user stops `skate ui` with Ctrl-C while pages are open
- **THEN** the command exits promptly, without waiting for the pages' event streams to close

### Requirement: Each kind is available as JSON
The UI SHALL serve each kind's list as JSON at `/api/<kind>` (`nodes`, `pods`,
`deployments`, `daemonsets`, `cronjobs`, `services`, `ingresses`, `pvcs`, `secrets`,
`configmaps`), taking an optional `namespace` query parameter with the same meaning as the
filter, behind the same access rules as the pages.

#### Scenario: Pods as JSON
- **WHEN** a client with the session cookie requests `/api/pods?namespace=web`
- **THEN** it gets the pods in `web`, with the snapshot's time

#### Scenario: No session
- **WHEN** a request to `/api/pods` has no valid session cookie
- **THEN** it gets 401 and no cluster data
