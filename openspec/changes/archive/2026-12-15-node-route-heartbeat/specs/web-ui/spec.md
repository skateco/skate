# Spec Delta

## MODIFIED Requirements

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
