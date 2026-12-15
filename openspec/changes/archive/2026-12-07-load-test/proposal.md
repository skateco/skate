# Proposal

## Why

There is no repeatable way to measure how skate performs as the object count of a cluster grows. A benchmark gives a baseline on the home cluster and lets later runs compare against it.

## What Changes

- Add `hack/loadtest`, a bash script with two subcommands:
  - `gen <from> <to>` prints the manifests for deployments `lt-<from+1>`..`lt-<to>`, with no cluster access.
  - `run <context>` grows the `skate-load-test` namespace step by step, times skate commands and writes the results.
- Ignore `loadtest-results/` in git.

## Capabilities

### New Capabilities
- `load-test`: how the load test benchmark runs, what it measures and how it protects the cluster.

### Modified Capabilities
<!-- none -->

## Impact

- New `hack/loadtest`; `.gitignore`. No product code changes.

## Alternatives considered

- An ignored Rust test like `tests/e2e_test.rs`: a step change needs a recompile, and the result has a pass/fail shape.
- A manual one-off run: not repeatable.
