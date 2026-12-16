# Spec Delta

## MODIFIED Requirements

### Requirement: Live logs
The detail pages of pods, Deployments, StatefulSets, DaemonSets and CronJobs SHALL offer the object's
logs, streamed live as `skate logs -f` streams them, starting only when the user asks to
show them and stopping when they hide them. Each line SHALL show the node it came
from. The user SHALL be able to choose how many recent lines to start with, to pause and
resume following, and to download the lines received so far. Closing or leaving the page
SHALL end the stream on the server and on the nodes.

#### Scenario: Logs only on request
- **WHEN** the user opens pod `api-1`'s page
- **THEN** no logs stream until the user chooses to show them, and hiding them ends the stream

#### Scenario: Follow a pod's logs
- **WHEN** the user shows the logs of pod `api-1`
- **THEN** its recent lines appear, each with its node, and new lines appear as the pod writes them

#### Scenario: Pause
- **WHEN** the user pauses while lines are arriving
- **THEN** the view stops changing until the user resumes, and resuming shows the lines that arrived meanwhile

#### Scenario: Leave the page
- **WHEN** the user navigates away from a page that is streaming logs
- **THEN** the server ends that stream and its sessions to the nodes

#### Scenario: Too many streams
- **WHEN** a log stream is requested while the server's limit of concurrent log streams is reached
- **THEN** the request is refused with 429, and the page says so

### Requirement: Everyday actions
The UI SHALL offer these actions, and no others:
- cordon or uncordon on each node, whichever applies to its current state
- drain on each node
- restart on Deployments, StatefulSets and DaemonSets
- run now on CronJobs
- delete on Deployments, StatefulSets, DaemonSets, CronJobs, Services, Ingresses, ConfigMaps and PVCs

Each action SHALL do what the matching CLI command does: `skate cordon`/`uncordon`,
`skate drain`, `skate rollout restart`, `skate create job --from cronjob/<name>`, and
`skate delete <kind>`.

#### Scenario: Restart a Deployment
- **WHEN** the user confirms Restart on Deployment `web` in namespace `shop`
- **THEN** `web` is rescheduled as `skate rollout restart deployment/web -n shop` would reschedule it, and the page reports it restarted

#### Scenario: Delete a mounted PVC
- **WHEN** the user confirms Delete on a PVC that a pod mounts
- **THEN** nothing is deleted and the page shows why, as `skate delete pvc` would

#### Scenario: Drain a node
- **WHEN** the user confirms Drain on node `n1`
- **THEN** `n1` is cordoned and its workloads are rescheduled as `skate drain n1 -y` would, and the page lists any pod left on `n1` as an error

#### Scenario: Drain confirm shows the plan
- **WHEN** the user chooses Drain on node `n1`, where a pod mounts a movable PVC homed on `n1`
- **THEN** the confirm step lists what will be rescheduled, the volume move with its estimated duration, and any pod that would stay, and offers a force option that stops pods which can't move

### Requirement: One page per resource kind
The UI SHALL give each kind its own page, with its own URL, listing the same objects and the same columns as `skate get` for that kind, from the latest snapshot. The kinds are Nodes, Deployments, StatefulSets, DaemonSets, CronJobs, Pods, Services, Ingresses, PVCs, ConfigMaps and Secrets.

#### Scenario: Deployments page
- **WHEN** the user opens the Deployments page for a cluster running Deployment `api` with two ready pods
- **THEN** the page lists `api` with its ready count, and no other kind's table

#### Scenario: Pods page
- **WHEN** the user opens the Pods page for that cluster
- **THEN** both pods are listed with their status, restarts and the node each runs on

#### Scenario: StatefulSets page
- **WHEN** the user opens the StatefulSets page for a cluster running StatefulSet `db` with 2 of 3 pods ready
- **THEN** the page lists `db` with ready count `2/3`, and no other kind's table

#### Scenario: Empty kind
- **WHEN** a kind has no objects in the selected namespace
- **THEN** its page says so instead of showing an empty table

### Requirement: Sidebar navigation
Every page SHALL show a sidebar grouping the pages under Cluster (Overview, Nodes), Workloads (Deployments, StatefulSets, DaemonSets, CronJobs, Pods), Network (Services, Ingresses), Storage (PVCs) and Config (ConfigMaps, Secrets). The link to the current page SHALL be marked as current, and following a link SHALL keep the selected namespace.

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

### Requirement: Detail page sections
Below its card, a detail page SHALL show the parts of its kind read from the applied manifest: containers and volumes for workloads and pods, ports for a Service, rules for an Ingress, and key names without values for a ConfigMap. It SHALL show the pods behind a Deployment, StatefulSet, DaemonSet or CronJob, and the pods mounting a PVC, with the node each runs on. Last, it SHALL show the manifest as applied (as `skate get <kind> <name> -o yaml --neat` prints it), collapsed until opened.

#### Scenario: Service ports
- **WHEN** the user opens the detail page of Service `api` with port 80 targeting 8080
- **THEN** the page lists the port and its target

#### Scenario: ConfigMap keys without values
- **WHEN** the user opens the detail page of ConfigMap `app-config` with key `LOG_LEVEL`
- **THEN** its keys section lists `LOG_LEVEL`, and the value appears only in the manifest once opened

#### Scenario: Manifest stays open
- **WHEN** the user opens the manifest and a refresh arrives
- **THEN** the manifest stays open
