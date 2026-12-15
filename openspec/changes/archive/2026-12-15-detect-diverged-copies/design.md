# Design

## Context

Records are hashed by the client (`skate.io/hash` label, `hash_k8s_resource`) and the hash is reported with each object by `skatelet system info`, so the client already has what it needs to compare content across nodes. Since #390, `generation_for` keeps the generation when the content is unchanged and per-node planning (`plan_on_every_node` and friends) writes only to nodes whose hash differs.

## Decisions

### D1: Same generation, different hash is `Diverged`
`catalogue` compares `manifest_hash` when generations are equal. Copies are grouped by hash: the latest copy and the nodes holding it, plus one `Diverged` conflict per other hash with its nodes. A copy with an empty hash (written before records were hashed) is never called diverged, since it can't be compared.

### D2: The newest write is the latest
Among diverged copies, the one with the latest `updated_at` is the catalogue's object. Node clocks can drift, so this is best effort, but it is deterministic for a given state and usually matches the last apply.

### D3: Applying a diverged content again keeps its generation
`generation_for` returns the existing generation when the new hash matches the latest copy or any `Diverged` copy. Bumping instead would leave the nodes that already hold the content (planned `Unchanged`) one generation behind the rest, which is the warning #390 removed.

### D4: Warn, don't fail
The warning is printed on stderr like the existing lower-generation warning. Commands still run: failing would block the very apply that repairs the divergence.

## Risks / Trade-offs

- A volume move marks the PVC record on the target node (`skate.io/move-target`) without bumping its generation, and suspending a CronJob for a move does the same on the source. Another command reading the cluster during a move, or after a failed one, sees those copies as diverged. That is accurate (the copies do differ) but the warning's advice to re-apply doesn't fit; left as is, since it's transient and rare.
- Warnings are printed every time the catalogue is read, which can repeat within one command, as the lower-generation warning already does.
