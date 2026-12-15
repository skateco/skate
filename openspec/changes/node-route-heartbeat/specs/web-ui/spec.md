# Spec Delta

## MODIFIED Requirements

### Requirement: Needs attention
The overview SHALL list what needs attention: unhealthy nodes with their message, healthy nodes that have a warning message, the latest refresh error, nodes that didn't connect, and pods that have failed, are degraded, or have stopped without belonging to a CronJob. Each item SHALL link to its page where it has one.

#### Scenario: Problems are listed
- **WHEN** node `n2` is unhealthy and pod `web-1` has status Error
- **THEN** the list names `n2` with its message and `web-1`, each linking to its page

#### Scenario: Healthy node with a warning
- **WHEN** node `n1` is healthy and its message says a route is missing
- **THEN** the list names `n1` with that message

#### Scenario: Finished CronJob pods are not problems
- **WHEN** a CronJob's pod has exited
- **THEN** it is counted under its status, and is not in the list

#### Scenario: Nothing wrong
- **WHEN** every node is healthy and no pod has a problem
- **THEN** the overview says nothing needs attention
