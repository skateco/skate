## MODIFIED Requirements

### Requirement: A failure doesn't stop the plan
When an operation of the plan fails, `skate apply` SHALL report it against its object and node and carry on with independent operations. If Namespace preparation fails on any node, Skate SHALL skip and report dependent writes in that namespace on all nodes. Placements planned after the failed operation SHALL NOT be re-planned. The apply's exit status SHALL show that something failed.

#### Scenario: One pod fails admission
- **WHEN** one of 50 Deployments' pods is rejected by a node's admission check
- **THEN** the other 49 are created, the rejected one is reported with its node and reason, and the apply exits non-zero

#### Scenario: Partial grant activation
- **WHEN** applying Namespace `monitoring` fails on one node and the plan includes workloads in `monitoring` and `web`
- **THEN** no dependent workload in `monitoring` starts, the independent `web` work proceeds and the command exits nonzero naming the failure
