# Tasks

## 1. Concurrent namespace delete (D1, D3, D4)

- [x] 1.1 Namespace delete runs each group's resource deletes up to 8 at once, groups in order, collecting failures and failing at the end with all of them. Verify: delete tests with a slow `RecordingExec` showing overlap within a group and no overlap across groups; "one failing resource, others still deleted, error names it".

## 2. Concurrent pod removal (D2)

- [x] 2.1 `delete_podman_pods` removes up to 8 pods at once and still reports every failure. Verify: pod controller test with a slow exec showing overlap, and the existing failure test.

## 3. End-to-end

- [ ] 3.1 Upgrade home; re-run `hack/loadtest run home`; compare the cleanup `delete-namespace` time with 207 s.
