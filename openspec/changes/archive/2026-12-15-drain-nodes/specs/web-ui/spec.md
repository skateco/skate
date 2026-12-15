# Spec Delta

## MODIFIED Requirements

### Requirement: Everyday actions
The UI SHALL offer these actions, and no others:
- cordon or uncordon on each node, whichever applies to its current state
- drain on each node
- restart on Deployments and DaemonSets
- run now on CronJobs
- delete on Deployments, DaemonSets, CronJobs, Services, Ingresses, ConfigMaps and PVCs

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
