## ADDED Requirements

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
Load average, uptime and kernel SHALL be requested from the nodes only by `skate ui`'s periodic refresh, in parallel with its usual request. CLI commands, and the UI's actions, SHALL NOT request them.

#### Scenario: Actions aren't slowed
- **WHEN** the user restarts a Deployment from the UI, or runs `skate apply`
- **THEN** no node is asked for its load average, uptime or kernel as part of it

#### Scenario: A node that doesn't answer
- **WHEN** a node's gateway rejects or fails the details request on a refresh
- **THEN** the refresh still succeeds, and that node's page shows those facts as unknown
