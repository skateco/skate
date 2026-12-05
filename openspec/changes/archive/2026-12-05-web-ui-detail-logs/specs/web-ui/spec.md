# Spec Delta

## ADDED Requirements

### Requirement: Detail page for each object
Every Deployment, DaemonSet, CronJob, pod, Service, Ingress, PVC and ConfigMap in a list
SHALL link to a detail page. The page SHALL show:
- the object's list row
- its manifest as applied (as `skate get <kind> <name> -o yaml --neat` prints it)
- for a Deployment, DaemonSet or CronJob, the pods behind it and the node each runs on
- for a PVC, the pods that mount it and the node each runs on

It SHALL update after each refresh like the lists. Secrets SHALL NOT have a detail page.

#### Scenario: Deployment detail
- **WHEN** the user follows the link for Deployment `api` in `web`
- **THEN** the page shows `api`'s row, its applied manifest, and its pods with their nodes, each pod linking to its own page

#### Scenario: Object removed
- **WHEN** a refresh no longer finds the object a detail page shows
- **THEN** the page says it no longer exists instead of showing stale data

#### Scenario: No secret detail
- **WHEN** a client requests a detail page for a Secret
- **THEN** it gets 404 and no Secret data

### Requirement: Live logs
The detail pages of pods, Deployments, DaemonSets and CronJobs SHALL offer the object's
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
