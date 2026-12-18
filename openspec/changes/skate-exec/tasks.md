# Tasks

## 1. CLI

- [x] 1.1 Add PTY channels (`NodeClient::exec_pty_channel`, `ExecChannel::resize`) and the streamed sudo helpers in `admin_session` (D3, D4)
- [x] 1.2 Add `skate exec` in `src/pod_exec.rs`: target resolution, container choice, the remote command and the stream handling (D1 to D5). Verify with unit tests for each, including arguments with spaces and quotes
- [x] 1.3 Add `skate exec` to the README

## 2. Checks

- [x] 2.1 Run `cargo fmt`, `cargo clippy --all-targets` and `cargo test` inside `devenv shell` with `SQLX_OFFLINE=1`
- [ ] 2.2 On a test cluster, run `skate exec -it <pod> -- sh`, resize the terminal, and pipe output from `skate exec <pod> -- cat /etc/os-release`
