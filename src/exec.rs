use anyhow::anyhow;
use std::error::Error;
use std::io::Write;
use std::process;
use std::process::{Child, Stdio};

pub trait ShellExec: Send + Sync {
    fn exec(
        &self,
        command: &str,
        args: &[&str],
        stdin: Option<String>,
    ) -> Result<String, Box<dyn Error>>;
    fn exec_stdout(
        &self,
        command: &str,
        args: &[&str],
        stdin: Option<String>,
    ) -> Result<(), Box<dyn Error>>;

    /// Whether systemd is the init system (sd_booted(3)). Fakes default to false so
    /// tests don't depend on the machine they run on.
    fn under_systemd(&self) -> bool {
        false
    }
}

/// systemd sets this in every service it starts. Podman reads it as "I am the main
/// process of a systemd unit" and then leaves conmon in the caller's cgroup instead of
/// moving it to its own `libpod-conmon-*.scope`. Under the socket-activated
/// `skate-gateway@.service` that cgroup is the per-connection unit, so when the gateway
/// exits systemd kills conmon and the containers it supervises stop seconds after
/// `podman kube play` started them (state `StoppedByUser`, exit code 0).
const SYSTEMD_INVOCATION_ID: &str = "INVOCATION_ID";

/// Builds a `Command` for `program` that never passes the caller's systemd unit identity
/// on, so long-lived processes it starts (conmon, containers) outlive the caller's unit.
pub fn command(program: &str) -> process::Command {
    let mut cmd = process::Command::new(program);
    cmd.env_remove(SYSTEMD_INVOCATION_ID);
    cmd
}

#[derive(Clone)]
pub struct RealExec {}

impl ShellExec for RealExec {
    fn under_systemd(&self) -> bool {
        std::path::Path::new("/run/systemd/system").exists()
    }

    fn exec(
        &self,
        command: &str,
        args: &[&str],
        stdin: Option<String>,
    ) -> Result<String, Box<dyn Error>> {
        let mut binding = crate::exec::command(command);
        let mut cmd = &mut binding;

        cmd = cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());

        if stdin.is_some() {
            cmd = cmd.stdin(Stdio::piped());
        }

        let mut child = cmd.spawn()?;

        Self::write_to_stdin(stdin, &mut child)?;

        let output = child
            .wait_with_output()
            .map_err(|e| anyhow!(e).context("failed to run command"))?;

        if !output.status.success() {
            return Err(anyhow!(
                "`{} {}` {}",
                command,
                args.join(" "),
                failure_text(&output.status, &output.stderr)
            )
            .into());
        }

        Ok(String::from_utf8_lossy(&output.stdout).trim_end().into())
    }

    fn exec_stdout(
        &self,
        command: &str,
        args: &[&str],
        stdin: Option<String>,
    ) -> Result<(), Box<dyn Error>> {
        let mut binding = crate::exec::command(command);
        let mut cmd = binding
            .args(args)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());

        if stdin.is_some() {
            cmd = cmd.stdin(Stdio::piped());
        }

        let mut child = cmd.spawn()?;

        Self::write_to_stdin(stdin, &mut child)?;

        let output = child
            .wait_with_output()
            .map_err(|e| anyhow!(e).context("failed to run command"))?;

        if !output.status.success() {
            return Err(anyhow!("exit code {}", output.status)
                .context(format!("{} {} failed", command, args.join(" ")))
                .into());
        }

        Ok(())
    }
}

impl RealExec {
    fn write_to_stdin(stdin: Option<String>, child: &mut Child) -> Result<(), Box<dyn Error>> {
        if let Some(input) = stdin {
            let mut child_stdin = child
                .stdin
                .take()
                .ok_or_else(|| anyhow!("Failed to open stdin"))?;

            // may carry a secret (eg a sudo password): zeroised once written
            let input = zeroize::Zeroizing::new(input.into_bytes());

            child_stdin
                .write_all(&input)
                .expect("Failed to write to stdin");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_capture_output() {
        let execer = RealExec {};
        let result = execer.exec("echo", &["Hello, World!"], None);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "Hello, World!");
    }

    #[tokio::test]
    async fn test_capture_stdin() {
        let execer = RealExec {};
        let result = execer.exec("cat", &[], Some("Hello, World!".to_string()));
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "Hello, World!");
    }

    #[test]
    fn command_drops_systemd_invocation_id() {
        // Regression: with INVOCATION_ID inherited from skate-gateway@.service, podman kept
        // conmon in the gateway unit's cgroup and the containers died with the connection.
        let cmd = command("podman");
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(
            envs.contains(&(std::ffi::OsStr::new("INVOCATION_ID"), None)),
            "{:?}",
            envs
        );
    }

    #[test]
    fn test_exec_stdout() {
        let execer = RealExec {};
        let result = execer.exec_stdout("echo", &["Hello, World!"], None);
        assert!(result.is_ok());
    }
}

/// How a command failed, for an error after the command line: its exit code and stderr
/// on one line, without the "Error: " podman and others start it with.
fn failure_text(status: &std::process::ExitStatus, stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let stderr = stderr.split_whitespace().collect::<Vec<_>>().join(" ");
    let stderr = stderr.strip_prefix("Error: ").unwrap_or(&stderr);
    let exited = match status.code() {
        Some(code) => format!("exited {code}"),
        None => format!("failed ({status})"),
    };
    match stderr.is_empty() {
        true => exited,
        false => format!("{exited}: {stderr}"),
    }
}

#[cfg(test)]
mod failure_text_tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn failure_text_puts_exit_code_and_stderr_on_one_line() {
        let status = std::process::ExitStatus::from_raw(1 << 8);
        assert_eq!(
            failure_text(
                &status,
                b"Job for x.service failed.\nSee \"systemctl status x.service\".\n"
            ),
            "exited 1: Job for x.service failed. See \"systemctl status x.service\"."
        );
        assert_eq!(
            failure_text(&status, b"Error: no such pod\n"),
            "exited 1: no such pod"
        );
        assert_eq!(failure_text(&status, b""), "exited 1");
    }
}
