# Tasks

## 1. Probe timeout and messages

- [x] 1.1 In `src/transfer_probe.rs`, give `probe` an `Option<Duration>` limit that wraps only the `volume_send` await in `tokio::time::timeout`, returning a distinct timed-out error; verify with a unit test using a fake client whose `volume_send` never completes (paused tokio time) that it returns the timed-out error
- [x] 1.2 Thread the limit through `probe_nodes`; print a start line before each probe and, on timeout, a warning recommending `skate cluster probe-transfer --node <name>`; leave the rate unchanged; verify with a unit test that a timed-out probe returns `false` and leaves `transfer_rate` untouched
- [x] 1.3 Add a 10 s const and pass it from `probe_and_save`; pass `None` from `skate cluster probe-transfer` in `src/cluster.rs`; verify `cargo test` and `cargo clippy` pass

## 2. Skip flag

- [x] 2.1 Add `--skip-transfer-probe` to `CreateNodeArgs` in `src/create/node.rs` and skip `probe_and_save` when set; verify `skate create node --help` shows it
- [x] 2.2 Add `--skip-transfer-probe` to upgrade `NodeArgs` in `src/upgrade.rs` and skip the probe (including the `needs_probe` check) when set; verify `skate upgrade node --help` shows it
- [x] 2.3 Update the probe paragraph in `README.md` to describe the start message, the 10 s bound with its `probe-transfer` hint, and `--skip-transfer-probe`; verify the text matches the CLI help

## 3. Integration check

- [x] 3.1 Run `cargo build` and `cargo test`, and if a Lima/e2e environment is available run the e2e probe test to confirm create/upgrade still save a rate on a fast link
