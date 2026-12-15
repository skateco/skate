# Design

## Context

The benchmark runs first against the home cluster, which has real workloads. It must not disturb them.

## Goals / Non-Goals

**Goals**
- The same steps on every run, with results saved so runs can be compared.
- Time the commands that people use, and record node CPU and memory at each step.

**Non-Goals**
- A stress test to failure.
- Any change outside the `skate-load-test` namespace.

## Decisions

**D1. Bash script.** `hack/loadtest` is easy to change and runs against any context. `SKATE=<binary>` selects the CLI (default `skate`).

**D2. Namespace isolation.** The script uses only `skate-load-test`. It refuses to start if the namespace has objects. A trap deletes the namespace on exit, also on Ctrl-C.

**D3. Steps.** The default totals are 10, 25, 50, 100 and 200 deployments (override with `STEPS="..."`). Each deployment `lt-<i>` is one busybox replica (request 5m CPU / 8Mi, limit 50m / 32Mi), a Service, a Secret and a ConfigMap, all named `lt-<i>`.

**D4. Measurements per step.** Time `apply` of the new objects, `get pods`, `get deployments`, `get secrets` and `rollout restart deployment lt-1`. Record `top nodes`. At the end, time `delete namespace` as the last row.

**D5. Safety limits.** Stop early when the memory of a node is more than 75% or a timed command takes more than 120 s. A timed command that fails is recorded as failed and stops the run.

**D6. Output.** Write `loadtest-results/<YYYY-MM-DD-HHMM>-<short sha>/results.csv` with the columns `step_total,objects,command,seconds,status`, and `summary.md` with one table per step. `top nodes` rows use `command=top:<node>`, with `seconds` set to MEMORY%.

**D7. Excluded objects.** No Ingresses (LetsEncrypt rate limits) and no CronJobs (they run on their own schedule). The sudo password is not necessary for the commands that the script uses.

## Risks / Trade-offs

- `top nodes` shows memory with `Gi`/`Mi` units. The script reads MEMORY% from its own column.
