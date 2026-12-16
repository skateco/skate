# Spec Delta

## MODIFIED Requirements

### Requirement: Needs attention
The overview SHALL list what needs attention: unhealthy nodes with their message, the latest refresh error, nodes that didn't connect, objects whose copies disagree between nodes, deleted objects still on a node, nodes of the shown cluster without a pinned SSH host key, and pods that have failed, are degraded, or have stopped without belonging to a CronJob. Each item SHALL link to its page where it has one.

#### Scenario: Problems are listed
- **WHEN** node `n2` is unhealthy and pod `web-1` has status Error
- **THEN** the list names `n2` with its message and `web-1`, each linking to its page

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
- **WHEN** every node is healthy and pinned, every object's copies agree, no deleted object is left on a node and no pod has a problem
- **THEN** the overview says nothing needs attention

### Requirement: Overview follows the namespace filter
On the overview, pod and workload counts and the pods and objects in the needs-attention list SHALL follow the namespace filter, while node figures and usage SHALL cover the whole cluster. The namespace SHALL be kept in the overview's URL.

#### Scenario: Namespace filter
- **WHEN** the user selects namespace `web` on the overview
- **THEN** pod and workload counts and the listed pods and objects cover only `web`, node figures and usage are unchanged, and the URL keeps `web`

## ADDED Requirements

### Requirement: Actions stop when the write lease is lost
An action SHALL check the cluster write lease before each change it makes, and restart and drain SHALL stop scheduling once the lease is lost, reporting that the rest wasn't run.

#### Scenario: Lease lost before a delete
- **WHEN** the lease's session on a node ends after the confirm step and before the delete is sent
- **THEN** nothing is deleted and the action reports the lost lease
