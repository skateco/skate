## ADDED Requirements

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

## MODIFIED Requirements

### Requirement: Node details only on the UI's refresh
Load average, uptime, kernel and pod usage SHALL be requested from the nodes only by `skate ui`'s periodic refresh, in parallel with its usual request, and by `skate top`. Other CLI commands, and the UI's actions, SHALL NOT request them.

#### Scenario: Actions aren't slowed
- **WHEN** the user restarts a Deployment from the UI, or runs `skate apply`
- **THEN** no node is asked for its load average, uptime, kernel or pod usage as part of it

#### Scenario: A node that doesn't answer
- **WHEN** a node's gateway rejects or fails the details request on a refresh
- **THEN** the refresh still succeeds, and that node's page shows those facts as unknown
