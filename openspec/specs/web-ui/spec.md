# web-ui Specification

## Purpose

Lets a developer see their skate cluster in a browser, served locally by the `skate` binary
with the credentials they already use for the CLI.

## Requirements

### Requirement: Start the UI from the CLI
`skate ui` SHALL serve a web UI on `127.0.0.1` and print a URL that includes an access
token. With `--open` it SHALL also open that URL in the default browser. It SHALL use the
cluster selected by `--skateconfig` and `--context`, as other commands do.

#### Scenario: Start with defaults
- **WHEN** a user runs `skate ui`
- **THEN** it prints `http://127.0.0.1:<port>/?token=<token>` and serves the UI there until interrupted

#### Scenario: Choose a port
- **WHEN** a user runs `skate ui --port 7375`
- **THEN** the UI is served on port 7375

### Requirement: Only the token holder can use the UI
The UI SHALL reject requests without a valid token or session cookie, requests addressed to
another host name, and state-changing requests from another origin.

#### Scenario: Token exchanged for a cookie
- **WHEN** the browser opens the printed URL
- **THEN** the response sets an HttpOnly, SameSite=Strict session cookie and redirects to `/`

#### Scenario: No token
- **WHEN** a request arrives without the token or cookie
- **THEN** it gets 401 and no cluster data

#### Scenario: Foreign host name
- **WHEN** a request carries `Host: evil.example:<port>`, even with a valid cookie
- **THEN** it gets 403

### Requirement: Show the cluster's nodes
The UI SHALL show each node's name, status, cordon state, pod count, CPU usage, memory and
disk, from a snapshot refreshed every `--refresh-interval` seconds, and the time of that
snapshot. The same data SHALL be available as JSON at `/api/nodes`.

#### Scenario: Nodes table
- **WHEN** the user opens the UI for a cluster with nodes `n1` and `n2`
- **THEN** the page lists both nodes with their status and resource use, and updates without a reload

#### Scenario: Refresh fails
- **WHEN** a refresh fails after an earlier one succeeded
- **THEN** the page keeps showing the earlier snapshot with its time, and shows the error

#### Scenario: One node fails
- **WHEN** node `n2` connects but fails to report its system info, and `n1` reports normally
- **THEN** the refresh succeeds, `n1` shows its current figures, and `n2` shows as Unhealthy with the error and no resource figures

#### Scenario: Node not reached
- **WHEN** a configured node isn't reached on a refresh
- **THEN** it is listed without resource figures, rather than with figures from an earlier refresh

### Requirement: The CLI node list is unchanged
`skate get node` SHALL print the same table and the same YAML or JSON as before this change.

#### Scenario: Table output
- **WHEN** a user runs `skate get node`
- **THEN** the NAME, PODS, STATUS and MESSAGE columns print as before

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

### Requirement: Detail page for each object
Every Deployment, DaemonSet, CronJob, pod, Service, Ingress, PVC and ConfigMap in a list
SHALL link to a detail page. The page SHALL open with a card naming the object's kind and
name, holding its actions, its list row's fields with its status as a chip, and its labels.
It SHALL update after each refresh like the lists. Secrets SHALL NOT have a detail page.

#### Scenario: Deployment detail
- **WHEN** the user follows the link for Deployment `api` in `web`
- **THEN** the page shows a card for `api` with its fields, labels and Restart and Delete actions, then its containers with their images, and its pods with their nodes, each pod linking to its own page

#### Scenario: Object removed
- **WHEN** a refresh no longer finds the object a detail page shows
- **THEN** the page says it no longer exists instead of showing stale data

#### Scenario: No secret detail
- **WHEN** a client requests a detail page for a Secret
- **THEN** it gets 404 and no Secret data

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

### Requirement: Connection indicator
Every page SHALL show when it isn't receiving the server's update events, and clear that
once it reconnects.

#### Scenario: Server stopped
- **WHEN** `skate ui` stops while a page is open
- **THEN** the page shows that it isn't live

### Requirement: Refresh every 5 seconds by default
Without `--refresh-interval`, the UI SHALL refresh the cluster every 5 seconds.

#### Scenario: Default interval
- **WHEN** a user runs `skate ui` without `--refresh-interval`
- **THEN** the cluster is refreshed every 5 seconds

### Requirement: Switch cluster from the header
The UI SHALL offer every cluster in the skate config in its header, with the shown cluster
selected. Choosing another SHALL switch the running UI to it for every open page:
- the old cluster's data SHALL no longer be shown
- the new cluster SHALL be refreshed at once
- open pages SHALL update without a reload

Switching SHALL NOT change the skate config file or the CLI's current context.

#### Scenario: Switch
- **WHEN** the user chooses cluster `lab` while viewing `home`
- **THEN** every open page shows that it is waiting for `lab`'s first refresh, then shows `lab`'s data, and `~/.skate/config.yaml` is unchanged

#### Scenario: Refresh in flight
- **WHEN** a refresh of `home` finishes after the user switched to `lab`
- **THEN** its result is discarded and never shown as `lab`'s

#### Scenario: Unknown cluster
- **WHEN** a switch names a cluster that isn't in the config
- **THEN** it is refused with 404 and the shown cluster doesn't change

#### Scenario: Cross-site switch
- **WHEN** a switch request comes from another origin
- **THEN** it is refused with 403 and the shown cluster doesn't change

#### Scenario: Logs keep their cluster
- **WHEN** the user switches clusters while another page streams logs
- **THEN** that stream continues from the cluster it started on until its page closes

### Requirement: Data names its cluster
Every page's title and every JSON response SHALL name the cluster its data came from.

#### Scenario: JSON after a switch
- **WHEN** a client requests `/api/pods` after a switch to `lab` and before `lab`'s first refresh
- **THEN** the response names `lab` and holds no items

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

### Requirement: Confirm before acting
Every action SHALL show a confirm step naming the action, the object and the cluster
before anything changes. Delete SHALL also require the object's name to be typed, and the
server SHALL refuse a delete whose typed name doesn't match.

#### Scenario: Confirm a cordon
- **WHEN** the user chooses Cordon on node `slim`
- **THEN** the UI asks to confirm cordoning `slim` on the shown cluster, and the node changes only after the user confirms

#### Scenario: Wrong name for delete
- **WHEN** a delete of ConfigMap `app` is posted with the typed name `ap`
- **THEN** it is refused, nothing is deleted, and the confirm step asks again

### Requirement: Act on the cluster that was shown
An action SHALL name the cluster its page showed, and the server SHALL refuse it if the UI
has since switched to another cluster.

#### Scenario: Switched in another tab
- **WHEN** the user confirms a delete on a page showing `lab`, after another tab switched the UI to `home`
- **THEN** it is refused with 409, nothing changes on either cluster, and the page says the cluster changed

### Requirement: One action at a time, and no cancelling
The UI SHALL run at most one action at a time and refuse another while one runs. Closing
or leaving the page SHALL NOT cancel an action that has started.

#### Scenario: Second action while one runs
- **WHEN** a restart is still running and the user confirms Run now on a CronJob
- **THEN** the run is refused with 409 and the page says another action is running

#### Scenario: Leave during a restart
- **WHEN** the user closes the tab while a restart runs
- **THEN** the restart runs to the end

### Requirement: Report and refresh after an action
After an action the page SHALL show its outcome: done, or the error from each node that
failed. The UI SHALL then refresh the cluster at once rather than waiting for the next
interval.

#### Scenario: Node unreachable during delete
- **WHEN** a delete succeeds on two nodes and one node can't be reached
- **THEN** the page reports the delete as failed, naming the node, and says the object may remain there

#### Scenario: Cordon shows at once
- **WHEN** a cordon of `slim` succeeds
- **THEN** pages show `slim` as cordoned after the next refresh, which starts at once

### Requirement: Actions are guarded like every other change
Actions SHALL be `POST` requests, accepted only with the session cookie and a same-origin
`Origin`, as the cluster switch is.

#### Scenario: Cross-site action
- **WHEN** a request to delete a Deployment comes from another origin
- **THEN** it is refused with 403 and nothing changes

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
The overview SHALL list what needs attention: unhealthy nodes with their message, healthy nodes that have a warning message, the latest refresh error, nodes that didn't connect, objects whose copies disagree between nodes, deleted objects still on a node, nodes of the shown cluster without a pinned SSH host key, and pods that have failed, are degraded, or have stopped without belonging to a CronJob. Each item SHALL link to its page where it has one.

#### Scenario: Problems are listed
- **WHEN** node `n2` is unhealthy and pod `web-1` has status Error
- **THEN** the list names `n2` with its message and `web-1`, each linking to its page

#### Scenario: Healthy node with a warning
- **WHEN** node `n1` is healthy and its message says a route is missing
- **THEN** the list names `n1` with that message

#### Scenario: Finished CronJob pods are not problems
- **WHEN** a CronJob's pod has exited
- **THEN** it is counted under its status, and is not in the list

#### Scenario: Diverged copies
- **WHEN** Deployment `web/api` is at generation 4 on two nodes with different content
- **THEN** the list names `web/api`, says which nodes differ and to apply it again, and links to its page

#### Scenario: Deleted copy still on a node
- **WHEN** Deployment `web/api` was deleted while `n3` was offline and `n3` still holds it
- **THEN** the list names `web/api`, says it was deleted, by whom and when, that it is still on `n3`, and to delete it again or apply it

#### Scenario: Unpinned host keys
- **WHEN** nodes `n1` and `n2` have no `host_key` in the config
- **THEN** the list names both and says to run `skate cluster pin-host-keys`

#### Scenario: Nothing wrong
- **WHEN** every node is healthy without a warning and pinned, every object's copies agree, no deleted object is left on a node and no pod has a problem
- **THEN** the overview says nothing needs attention

### Requirement: Overview follows the namespace filter
On the overview, pod and workload counts and the pods and objects in the needs-attention list SHALL follow the namespace filter, while node figures and usage SHALL cover the whole cluster. The namespace SHALL be kept in the overview's URL.

#### Scenario: Namespace filter
- **WHEN** the user selects namespace `web` on the overview
- **THEN** pod and workload counts and the listed pods and objects cover only `web`, node figures and usage are unchanged, and the URL keeps `web`

### Requirement: Overview as JSON
The UI SHALL serve the overview's figures as JSON at `/api/overview`, taking the same optional `namespace` query parameter as the page, behind the same access rules as the pages.

#### Scenario: Overview JSON
- **WHEN** a client with the session cookie requests `/api/overview?namespace=web`
- **THEN** it gets the usage, node, pod and workload figures and the needs-attention items for `web`, with the snapshot's time

#### Scenario: No session
- **WHEN** a request to `/api/overview` has no valid session cookie
- **THEN** it gets 401 and no cluster data

### Requirement: Search a list
With JavaScript, each list page SHALL offer a search box that shows only the rows whose name contains the typed text, ignoring case, as the user types. The search SHALL be kept in the URL, SHALL still apply after a live update, and SHALL say when no row matches. Without JavaScript, lists SHALL be shown in full with no search box.

#### Scenario: Search pods
- **WHEN** the user types `API` in the Pods page's search box
- **THEN** only pods whose name contains `api` are listed

#### Scenario: Survives an update
- **WHEN** a refresh arrives while the search holds `api`
- **THEN** the list still shows only matching pods, including any new one

#### Scenario: No match
- **WHEN** no row's name contains the search text
- **THEN** the list says nothing matches instead of showing an empty table

### Requirement: Sort a list
With JavaScript, each column header of a list SHALL sort its rows when chosen, ascending first and descending when chosen again, comparing numbers and ages by value. The sort SHALL be kept in the URL and SHALL still apply after a live update, and the sorted column SHALL be marked for assistive technology.

#### Scenario: Sort by age
- **WHEN** the user chooses the AGE header on the Pods page with pods aged `2h`, `5m` and `1d`
- **THEN** the rows are ordered `5m`, `2h`, `1d`, and choosing it again reverses them

#### Scenario: Sort kept after an update
- **WHEN** a refresh arrives while the list is sorted by RESTARTS
- **THEN** the list is still sorted by RESTARTS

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

### Requirement: Node detail page
Each node in the Nodes table SHALL link to a detail page for that node, which SHALL open with a card naming the node and holding its status and message, Cordon or Uncordon (whichever applies), and its facts. Below the card it SHALL list the pods running on the node, each linking to its page. The page SHALL update after each refresh like the other detail pages.

#### Scenario: Healthy node
- **WHEN** the user follows node `n1`'s link on the Nodes page
- **THEN** the page shows a card for `n1` with its status, its facts including load average and uptime, and a Cordon action, then the pods on `n1`

#### Scenario: Cordoned node
- **WHEN** the user opens the detail page of a cordoned node
- **THEN** its card shows that it's cordoned and offers Uncordon instead of Cordon

#### Scenario: Node without system info
- **WHEN** a node is listed but didn't report its system info on the latest refresh
- **THEN** its page shows its status and message, and its figures as unknown rather than figures from an earlier refresh

#### Scenario: Node removed
- **WHEN** a refresh no longer lists the node a detail page shows
- **THEN** the page says the node no longer exists

### Requirement: Node facts
A node's card SHALL show:
- OS, architecture, kernel and hostname
- internal IP
- CPU model, CPU count and clock, and CPU usage
- memory and swap, used and total
- root disk used and total, and its type
- load average over 1, 5 and 15 minutes, and uptime
- skatelet, podman and OVS versions

#### Scenario: Facts shown
- **WHEN** node `n1` reports 4 CPUs, a load average of 0.42, 0.38 and 0.30, and 3 days of uptime
- **THEN** its card shows 4 CPUs, `0.42 0.38 0.30` and `3d`

### Requirement: Older skatelets on the node detail page
A node whose skatelet doesn't report load average, uptime or kernel version SHALL show those facts as unknown, with a hint that upgrading its skatelet adds them, and SHALL otherwise show the same page as other nodes.

#### Scenario: Skatelet before this change
- **WHEN** node `n2` runs a skatelet that doesn't report load average
- **THEN** `n2`'s page shows load average, uptime and kernel as unknown with the upgrade hint, and its other facts as usual

### Requirement: Node details only on the UI's refresh
Load average, uptime, kernel and pod usage SHALL be requested from the nodes only by `skate ui`'s periodic refresh, in parallel with its usual request, and by `skate top`. Other CLI commands, and the UI's actions, SHALL NOT request them.

#### Scenario: Actions aren't slowed
- **WHEN** the user restarts a Deployment from the UI, or runs `skate apply`
- **THEN** no node is asked for its load average, uptime, kernel or pod usage as part of it

#### Scenario: A node that doesn't answer
- **WHEN** a node's gateway rejects or fails the details request on a refresh
- **THEN** the refresh still succeeds, and that node's page shows those facts as unknown

### Requirement: Pod usage
The UI SHALL show each pod's CPU in cores and memory from the latest refresh: as columns on the Pods page that sort by value, in a pod's detail card with memory against its limit when it has one, and in the pods tables of workload and node pages, with a workload's total. `/api/pods` SHALL include each pod's usage. A pod whose node didn't report usage SHALL show it as unknown.

#### Scenario: Pods page
- **WHEN** the user opens the Pods page and pod `api-1` uses 0.25 cores and 64 MiB
- **THEN** its row shows `0.25` and `64 MiB`, and sorting by CPU orders pods by cores

#### Scenario: Workload total
- **WHEN** Deployment `api` has two pods using 0.25 and 0.5 cores
- **THEN** its page shows each pod's usage and a total of `0.75` cores

#### Scenario: Usage unknown
- **WHEN** a pod's node runs a skatelet that doesn't report usage
- **THEN** the pod's CPU and memory show as unknown

### Requirement: Actions stop when the write lease is lost
An action SHALL check the cluster write lease before each change it makes, and restart and drain SHALL stop scheduling once the lease is lost, reporting that the rest wasn't run.

#### Scenario: Lease lost before a delete
- **WHEN** the lease's session on a node ends after the confirm step and before the delete is sent
- **THEN** nothing is deleted and the action reports the lost lease
