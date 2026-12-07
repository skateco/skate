# Tasks

## 1. Node: cron runs use the pinned play path

- [ ] 1.1 Split `pinned_userns_arg` out of `apply_play_with_subuid` (D3) and verify the existing `util.rs` play tests still pass unchanged
- [ ] 1.2 Give `CronjobController` a subuid path, and make `run` create the PVC volumes and play with the pinned mapping (D3). Verify with cronjob tests: a run whose pod carries a claim `skate-web_data` and a `skate.io/uid-base` label creates the labelled volume and plays with `--userns=auto:uidmapping=…`; a base outside the pinned region is refused; a run without claims still plays with `--userns=auto`

## 2. CLI: plan CronJob claims as PVCs

- [ ] 2.1 Include CronJob templates in `mounted_claims`, and bind claims into the template in `plan_cronjob` (D1). Verify with scheduler tests: an implicit PVC is planned for a CronJob's claim; the planned template has `claimName: skate-web_data`, the `pvc.skate.io/data` label and the PVC's UID base; claims with different bases are refused
- [ ] 2.2 Place CronJobs with `pvc_placement` for `Free`, `Home` and errors, use `pvc_home` in `schedule`'s create path, and record the home node after the first create (D2). Verify with scheduler tests: an edited CronJob is recreated on the home node; a `skate-local` CronJob with a cordoned home fails and plans no delete; the first create sets the home node on every node
- [ ] 2.3 Count CronJobs that mount the claims as sharing in `pvc_placement`, but not a CronJob's own run pod (D6). Verify with scheduler tests: a pod whose movable PVC a CronJob mounts stays home instead of moving, and a CronJob whose run pod is active still moves
- [ ] 2.4 Print the DaemonSet claim warning in `plan_daemonset` (D5). Verify with a test that the warning names the DaemonSet and claim, and that the DaemonSet's claim stays unchanged

## 3. Suspend and moving a CronJob

- [ ] 3.1 Honour `spec.suspend` in `CronjobController::apply`, and show it in `skate get cronjob` (D7). Verify with cronjob tests on the recording executor: a suspended apply stops and disables the timer, stops the service, force-removes the `crn-` pod, and doesn't run the job; an unsuspended apply runs and starts the timer as before; `get` shows `True` and `False`
- [ ] 3.2 Replace `VolumeMove.stop` with `Stop::Pod` and `Stop::CronJob`, and plan a CronJob `Move` with `Stop::CronJob` for a CronJob on the source (D6). Verify with scheduler tests: a CronJob with a movable PVC and a cordoned home plans a move; `--dry-run` shows it and changes nothing
- [ ] 3.3 Run CronJob moves in `run_move` in order (suspend, send, remove, create), resume on failure, and record the home node in `switch_home` (D6). Verify with `volume_move.rs` tests on mock clients: the call order on source and target; a failed send re-applies the unsuspended CronJob on the source with the home node unchanged; a failed create after the removal re-creates it on the source

## 4. CLI: deleting a PVC

- [ ] 4.1 Refuse to delete a PVC a CronJob mounts, and fetch CronJobs in `InfoScope::removing` for PVCs (D4). Verify with `check_pvc_deletable` and `refresh.rs` tests

## 5. Docs

- [ ] 5.1 Update README.md's PVC and movable sections and UPGRADING.md: CronJob claims are PVCs and move like pods, and DaemonSet claims are bare volumes with a warning. Verify that the docs name `skate-<ns>_<claim>` for CronJobs, that the restore steps cover a CronJob's old volume, and that the move docs mention that an active run is stopped, and that `spec.suspend` is documented with how it differs from Kubernetes

## 6. Integration

- [ ] 6.1 Run `cargo test` and `cargo clippy --all-targets` and verify both pass
