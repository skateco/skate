# Load test benchmark — design

## Intent
A repeatable benchmark of how skate performs as a cluster's object count grows, run first
against the home cluster to get a baseline, and re-run later to compare.

## Goals
- Same steps every run; results saved so runs can be compared.
- Times the commands people use, plus node CPU/memory, at each step.

## Non-goals / anti-goals
- Not a stress test to failure: it must not disturb the cluster's real workloads.
- Never touches anything outside its namespace.

## Approaches
- **A. `hack/loadtest` bash script (picked):** easy to tweak, runs against any context,
  writes CSV + summary.
- B. Ignored Rust test like `tests/e2e_test.rs`: recompiles to change steps, pass/fail shaped.
- C. Manual one-off: not repeatable.

## Design
- `hack/loadtest <context>`, with `SKATE=<binary>` (default `skate`); sudo password asked
  once (or from `SUDO_PASSWORD_FILE`) for `--sudo-password-stdin` commands.
- Namespace `skate-load-test` only; refuses if it has objects; deleted on exit (trap).
- Steps to totals 10, 25, 50, 100, 200 deployments; each deployment = 1 busybox replica
  (5m CPU / 8Mi request) + Service + Secret + ConfigMap.
- Per step: time `apply` of the new objects; time `get pods`, `get deployments`,
  `get secrets`; time `rollout restart` of one deployment; record `top nodes`.
- Once at the end: time `delete namespace`.
- Stops early if any node's memory exceeds 75% or a command exceeds 120 s.
- Output `loadtest-results/<date>-<commit>/results.csv` and `summary.md` (gitignored).
- Excluded: Ingresses (LetsEncrypt rate limits), CronJobs (run on their own).

## Left to the builder
Manifest generation details, CSV columns, timing method.
