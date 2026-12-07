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
                "{} {} failed, exit code {}, stderr: {}",
                command,
                args.join(" "),
                output.status,
                String::from_utf8_lossy(&output.stderr).to_string()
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
