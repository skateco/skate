## ADDED Requirements

### Requirement: Cluster overview
The UI SHALL show an overview of the cluster at `/`, from the latest snapshot: CPU, memory and root disk usage summed across the nodes that reported their system info, with how many nodes that is out of the total; the node count with how many are healthy, unhealthy and cordoned; and the pod count by status and the Deployment, DaemonSet and CronJob counts, each linking to its page. It SHALL update after each refresh without a reload, and show the time of its snapshot.

#### Scenario: Healthy cluster
- **WHEN** the user opens `/` for a cluster with two healthy nodes, each using 2 of 8 GiB of memory, and three running pods
- **THEN** the overview shows memory at 4 of 16 GiB from 2 of 2 nodes, 2 of 2 nodes healthy, 3 pods running, and nothing needing attention

#### Scenario: A node doesn't report
- **WHEN** node `n2` is unhealthy and reports no system info
- **THEN** usage covers only `n1`, and says it is from 1 of 2 nodes

#### Scenario: Before the first refresh
- **WHEN** no refresh has succeeded yet
- **THEN** the overview says the cluster hasn't been read yet, instead of showing zeros

#### Scenario: Live update
- **WHEN** a refresh finds a new pod while the overview is open
- **THEN** the pod counts change without a reload, and the overview's time moves to that refresh

### Requirement: Needs attention
The overview SHALL list what needs attention: unhealthy nodes with their message, the latest refresh error, nodes that didn't connect, and pods that have failed, are degraded, or have stopped without belonging to a CronJob. Each item SHALL link to its page where it has one.

#### Scenario: Problems are listed
- **WHEN** node `n2` is unhealthy and pod `web-1` has status Error
- **THEN** the list names `n2` with its message and `web-1`, each linking to its page

#### Scenario: Finished CronJob pods are not problems
- **WHEN** a CronJob's pod has exited
- **THEN** it is counted under its status, and is not in the list

#### Scenario: Nothing wrong
- **WHEN** every node is healthy and no pod has a problem
- **THEN** the overview says nothing needs attention

### Requirement: Overview follows the namespace filter
On the overview, pod and workload counts and the pods in the needs-attention list SHALL follow the namespace filter, while node figures and usage SHALL cover the whole cluster. The namespace SHALL be kept in the overview's URL.

#### Scenario: Namespace filter
- **WHEN** the user selects namespace `web` on the overview
- **THEN** pod and workload counts cover only `web`, node figures and usage are unchanged, and the URL keeps `web`

### Requirement: Overview as JSON
The UI SHALL serve the overview's figures as JSON at `/api/overview`, taking the same optional `namespace` query parameter as the page, behind the same access rules as the pages.

#### Scenario: Overview JSON
- **WHEN** a client with the session cookie requests `/api/overview?namespace=web`
- **THEN** it gets the usage, node, pod and workload figures and the needs-attention items for `web`, with the snapshot's time

#### Scenario: No session
- **WHEN** a request to `/api/overview` has no valid session cookie
- **THEN** it gets 401 and no cluster data

## MODIFIED Requirements

### Requirement: Sidebar navigation
Every page SHALL show a sidebar grouping the pages under Cluster (Overview, Nodes), Workloads (Deployments, DaemonSets, CronJobs, Pods), Network (Services, Ingresses), Storage (PVCs) and Config (ConfigMaps, Secrets). The link to the current page SHALL be marked as current, and following a link SHALL keep the selected namespace.

#### Scenario: Current page marked
- **WHEN** the user is on the Services page
- **THEN** the sidebar's Services link is marked as the current page, and no other link is

#### Scenario: Overview marked
- **WHEN** the user is on the overview at `/`
- **THEN** the sidebar's Overview link is marked as the current page

#### Scenario: Namespace kept
- **WHEN** the user follows the sidebar's Pods link with namespace `web` selected
- **THEN** the Pods page opens filtered to `web`

#### Scenario: Without JavaScript
- **WHEN** JavaScript is disabled
- **THEN** the sidebar's links still navigate between pages
