# Design

## Context

See proposal.md. After #371, the namespace branch of `Deleter::manifest_delete` (`src/skatelet/delete.rs`) deletes the namespace's db resources except PVCs one by one (`delete_stored_resource`, stopping at the first error), then untracked podman pods, then secrets, then PVCs. Workload deletes end in `PodController::delete_podman_pods`, which removes pods one by one. All node work goes through the blocking `ShellExec`; db access is async (sqlx). skatelet runs on tokio's multi-thread runtime, in-process under the gateway.

## Goals / Non-Goals

**Goals:** bounded concurrency inside each group and inside a workload's pods; all-attempted error reporting.

**Non-Goals:** batching podman commands across pods (one `podman pod rm` for many); changing the order between groups; concurrency for single-resource deletes outside namespace delete (they already only touch one resource, except via D2).

## Decisions

**D1. Bounded concurrency with blocking-aware tasks.** Each resource delete in a group runs as its own unit of work, at most `NAMESPACE_DELETE_CONCURRENCY = 8` at once (`futures::stream::iter(..).map(..).buffer_unordered(8)`). Because `ShellExec` blocks, each unit runs its blocking parts on tokio's blocking pool (`spawn_blocking` wrappers in the controller calls it makes, or `block_in_place` around the unit) so the units actually overlap; the db calls stay async on the shared pool. Alternative: OS threads with a runtime each. Rejected: harder to share the db pool and deps.

**D2. Pods of one workload.** `delete_podman_pods` removes its ids with the same bound (std scoped threads are enough: the per-pod work is all blocking `ShellExec`), collecting every failure as today.

**D3. Errors.** Each group collects `(resource, error)` for failures and continues; after the last group the command returns one error listing them. Groups still run in order even if an earlier group had failures (e.g. secrets are still removed), since leaving them behind is worse than continuing.

**D4. Output.** Each unit prints its own lines; lines of different resources may interleave. Each line already names its resource.

## Risks / Trade-offs

- [8 concurrent `podman` commands load a small node] → bounded at 8; a namespace delete is a rare bulk operation.
- [Concurrent DNS/IPVS cleanup races on shared files] → those helpers already lock their files (`lock_file`), and the shared ipvsmon sync (if present) is idempotent.
- [Behaviour change: errors no longer stop the delete early] → intended; the exit status still reports failure.

## Migration Plan

Ships with the skatelet; no data change.
