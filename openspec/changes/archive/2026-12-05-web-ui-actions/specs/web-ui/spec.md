# Spec Delta

## ADDED Requirements

### Requirement: Everyday actions
The UI SHALL offer these actions, and no others:
- cordon or uncordon on each node, whichever applies to its current state
- restart on Deployments and DaemonSets
- run now on CronJobs
- delete on Deployments, DaemonSets, CronJobs, Services, Ingresses, ConfigMaps and PVCs

Each action SHALL do what the matching CLI command does: `skate cordon`/`uncordon`,
`skate rollout restart`, `skate create job --from cronjob/<name>`, and `skate delete
<kind>`.

#### Scenario: Restart a Deployment
- **WHEN** the user confirms Restart on Deployment `web` in namespace `shop`
- **THEN** `web` is rescheduled as `skate rollout restart deployment/web -n shop` would reschedule it, and the page reports it restarted

#### Scenario: Delete a mounted PVC
- **WHEN** the user confirms Delete on a PVC that a pod mounts
- **THEN** nothing is deleted and the page shows why, as `skate delete pvc` would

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
