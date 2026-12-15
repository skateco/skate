# Tasks

## 1. Benchmark

- [x] 1.1 Manifest generator `hack/loadtest gen <from> <to>`; add `/loadtest-results` to `.gitignore`. Verify: `gen 0 3` prints 12 documents; `gen 10 25` starts at `lt-11`; shellcheck is clean.
- [x] 1.2 Runner `hack/loadtest run <context>` with preflight, cleanup trap, timed commands, safety limits and result files. Verify: `STEPS="2" hack/loadtest run home` writes the files and the namespace is gone afterwards.
- [x] 1.3 Baseline run against home with the full steps; the real namespaces' pods are unchanged.
