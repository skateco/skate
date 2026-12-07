# Tasks

## 1. Node: cron runs use the pinned play path

- [ ] 1.1 Split `pinned_userns_arg` out of `apply_play_with_subuid` (D3) and verify the existing `util.rs` play tests still pass unchanged
- [ ] 1.2 Give `CronjobController` a subuid path, and make `run` create the PVC volumes and play with the pinned mapping (D3). Verify with cronjob tests: a run whose pod carries a claim `skate-web_data` and a `skate.io/uid-base` label creates the labelled volume and plays with `--userns=auto:uidmapping=…`; a base outside the pinned region is refused; a run without claims still plays with `--userns=auto`

## 2. CLI: plan CronJob claims as PVCs

- [ ] 2.1 Include CronJob templates in `mounted_claims`, and bind claims into the template in `plan_cronjob` (D1). Verify with scheduler tests: an implicit PVC is planned for a CronJob's claim; the planned template has `claimName: skate-web_data`, the `pvc.skate.io/data` label and the PVC's UID base; claims with different bases are refused
- [ ] 2.2 Place CronJobs on their PVCs' home node with `pvc_home`, fail like pods when it can't take them, and record the home node after the first create (D2). Verify with scheduler tests: an edited CronJob is recreated on the home node; a cordoned home fails the CronJob and plans no delete; the first create sets the home node on every node
- [ ] 2.3 Count a CronJob that mounts a movable PVC as sharing it in `pvc_placement` (D2). Verify with a scheduler test that a pod whose movable PVC a CronJob mounts stays on its home node instead of moving
- [ ] 2.4 Print the DaemonSet claim warning in `plan_daemonset` (D5). Verify with a test that the warning names the DaemonSet and claim, and that the DaemonSet's claim stays unchanged

## 3. CLI: deleting a PVC

- [ ] 3.1 Refuse to delete a PVC a CronJob mounts, and fetch CronJobs in `InfoScope::removing` for PVCs (D4). Verify with `check_pvc_deletable` and `refresh.rs` tests

## 4. Docs

- [ ] 4.1 Update README.md's PVC section and UPGRADING.md: CronJob claims are PVCs, and DaemonSet claims are bare volumes with a warning. Verify that the docs name `skate-<ns>_<claim>` for CronJobs and that the restore steps cover a CronJob's old volume

## 5. Integration

- [ ] 5.1 Run `cargo test` and `cargo clippy --all-targets` and verify both pass
