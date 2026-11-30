//! The client side of the admin path (design.md D5): stage the skatelet binary and the
//! node spec in the admin's home, then run one password-authenticated sudo elevation
//! that verifies, installs and runs `skatelet admin setup`.
//!
//! The sudo password is written once to the elevation's channel stdin. It never goes
//! into a command line, the environment, a file, a log or printed output, and the
//! buffers holding it are zeroised when dropped.

use crate::gateway_session::{ChannelEvent, ExecTransport, exec_with_stdin};
use anyhow::{anyhow, bail};
use colored::Colorize;
use sha2::{Digest, Sha256};
use std::error::Error;
use zeroize::Zeroizing;

pub const SKATELET_INSTALL_PATH: &str = "/usr/local/bin/skatelet";

/// Creates a private staging directory in the admin's home and prints its path.
const STAGE_MKDIR_COMMAND: &str = "umask 077 && mktemp -d \"$HOME/.skate-stage.XXXXXX\"";

/// Exit status of the elevation script when a staged file fails its checksum.
const CHECKSUM_MISMATCH_EXIT: u32 = 3;

/// A staging directory on the node, and the checksums of what was uploaded into it.
#[derive(Debug, Clone, PartialEq)]
pub struct AdminStage {
    pub dir: String,
    pub binary_sha256: String,
    pub spec_sha256: String,
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

/// A path that is safe to put in a shell command unquoted: absolute, and only
/// `[A-Za-z0-9._/-]`. Anything else is refused rather than escaped.
fn shell_safe_path(p: &str) -> anyhow::Result<()> {
    let ok = p.starts_with('/')
        && !p.split('/').any(|c| c == "..")
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'));
    if !ok {
        bail!("refusing unsafe path {:?}", p);
    }
    Ok(())
}

fn sha256_value(s: &str) -> anyhow::Result<()> {
    if s.len() != 64
        || !s
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        bail!("invalid sha256 {:?}", s);
    }
    Ok(())
}

/// The script root runs. It copies the staged files into a fresh root-owned directory
/// before checking them, so nothing the admin account can write is used after the
/// check. On a checksum mismatch it exits before `install`, so the installed binary
/// is untouched.
pub fn admin_setup_script(stage: &AdminStage, install_path: &str) -> anyhow::Result<String> {
    shell_safe_path(&stage.dir)?;
    shell_safe_path(install_path)?;
    sha256_value(&stage.binary_sha256)?;
    sha256_value(&stage.spec_sha256)?;
    let AdminStage {
        dir,
        binary_sha256,
        spec_sha256,
    } = stage;
    // No single quotes: the script goes inside sh -c '...'.
    Ok(format!(
        r#"exec </dev/null
set -eu
d=$(mktemp -d)
trap "rm -rf \"$d\"" EXIT
cp {dir}/skatelet "$d/skatelet"
cp {dir}/node-spec.json "$d/node-spec.json"
check() {{ [ "$(sha256sum "$1" | cut -d" " -f1)" = "$2" ] || {{ echo "skate: checksum mismatch for $3, aborting before install" >&2; exit {CHECKSUM_MISMATCH_EXIT}; }}; }}
check "$d/skatelet" {binary_sha256} skatelet
check "$d/node-spec.json" {spec_sha256} node-spec.json
install -m 0755 "$d/skatelet" {install_path}
{install_path} admin setup --spec "$d/node-spec.json""#
    ))
}

/// The one elevated command. `-k` ignores cached sudo credentials, so sudo always
/// reads the password from stdin and every admin operation needs it (`-S`); `-p ''`
/// keeps the prompt out of the output.
pub fn admin_setup_command(stage: &AdminStage, install_path: &str) -> anyhow::Result<String> {
    let script = admin_setup_script(stage, install_path)?;
    debug_assert!(!script.contains('\''));
    Ok(format!("sudo -k -S -p '' sh -c '{}'", script))
}

async fn upload(t: &dyn ExecTransport, path: &str, data: &[u8]) -> anyhow::Result<()> {
    shell_safe_path(path)?;
    let out = exec_with_stdin(
        t,
        &format!("umask 077 && cat > {path} && chmod 0600 {path}"),
        data,
    )
    .await?;
    if out.exit_status != Some(0) {
        bail!("failed to upload {}: {}", path, out.stderr.trim());
    }
    Ok(())
}

/// Uploads the binary, its sha256 and the spec into a new 0700 directory in the admin's
/// home, each file mode 0600.
pub async fn admin_stage(
    t: &dyn ExecTransport,
    binary: &[u8],
    spec_json: &[u8],
) -> anyhow::Result<AdminStage> {
    let out = exec_with_stdin(t, STAGE_MKDIR_COMMAND, b"").await?;
    if out.exit_status != Some(0) {
        bail!("failed to create staging directory: {}", out.stderr.trim());
    }
    let dir = out.stdout.trim().to_string();
    shell_safe_path(&dir)?;
    let stage = AdminStage {
        binary_sha256: sha256_hex(binary),
        spec_sha256: sha256_hex(spec_json),
        dir,
    };
    upload(t, &format!("{}/skatelet", stage.dir), binary).await?;
    upload(
        t,
        &format!("{}/skatelet.sha256", stage.dir),
        format!("{}  skatelet\n", stage.binary_sha256).as_bytes(),
    )
    .await?;
    upload(t, &format!("{}/node-spec.json", stage.dir), spec_json).await?;
    Ok(stage)
}

/// Removes the staging directory. Best effort.
pub async fn admin_unstage(t: &dyn ExecTransport, stage: &AdminStage) {
    if shell_safe_path(&stage.dir).is_ok() {
        let _ = exec_with_stdin(t, &format!("rm -rf -- {}", stage.dir), b"").await;
    }
}

fn sudo_refused(stderr: &str) -> bool {
    [
        "incorrect password",
        "Sorry, try again",
        "no password was provided",
        "a password is required",
        "not in the sudoers",
        "is not allowed to run sudo",
    ]
    .iter()
    .any(|m| stderr.contains(m))
}

/// Runs the elevation, writing the password once to stdin, and streams its output.
pub async fn admin_elevate(
    t: &dyn ExecTransport,
    node_name: &str,
    stage: &AdminStage,
    password: &Zeroizing<String>,
) -> Result<(), Box<dyn Error>> {
    let command = admin_setup_command(stage, SKATELET_INSTALL_PATH)?;
    println!(
        "{} | > {}",
        node_name,
        format!(
            "sudo -k -S -p '' sh -c '<verify sha256 {}> && install {} && skatelet admin setup'",
            &stage.binary_sha256[..12],
            SKATELET_INSTALL_PATH
        )
        .green()
    );

    let mut ch = t.open_exec(&command).await?;
    {
        let mut line = Zeroizing::new(Vec::with_capacity(password.len() + 1));
        line.extend_from_slice(password.as_bytes());
        line.push(b'\n');
        ch.write_stdin(&line).await?;
    }
    ch.close_stdin().await?;

    let mut stderr = Vec::new();
    let mut exit = None;
    let mut at_line_start = true;
    while let Some(event) = ch.next_event().await {
        match event {
            ChannelEvent::Stdout(d) => {
                let s = String::from_utf8_lossy(&d);
                for part in s.split_inclusive('\n') {
                    if at_line_start {
                        print!("{} | ", node_name);
                    }
                    print!("{}", part);
                    at_line_start = part.ends_with('\n');
                }
            }
            ChannelEvent::Stderr(d) => {
                eprint!("{}", String::from_utf8_lossy(&d));
                stderr.extend(d);
            }
            ChannelEvent::Exit(code) => exit = Some(code),
        }
    }
    let stderr = String::from_utf8_lossy(&stderr).trim().to_string();
    match exit {
        Some(0) => Ok(()),
        Some(1) if sudo_refused(&stderr) => Err(anyhow!(
            "{}: sudo authentication failed (wrong password, or the admin user may not use sudo); nothing on the node was changed",
            node_name
        )
        .into()),
        Some(CHECKSUM_MISMATCH_EXIT) => Err(anyhow!(
            "{}: the staged skatelet failed checksum verification; nothing was installed: {}",
            node_name,
            stderr
        )
        .into()),
        status => Err(anyhow!(
            "{}: admin setup failed (exit {}): {}",
            node_name,
            status.map_or("unknown".to_string(), |s| s.to_string()),
            stderr
        )
        .into()),
    }
}

/// Stages, elevates once, and removes the staging directory.
pub async fn admin_provision(
    t: &dyn ExecTransport,
    node_name: &str,
    binary: &[u8],
    spec_json: &[u8],
    password: &Zeroizing<String>,
) -> Result<(), Box<dyn Error>> {
    let stage = admin_stage(t, binary, spec_json)
        .await
        .map_err(|e| anyhow!("{}: {:#}", node_name, e))?;
    let result = admin_elevate(t, node_name, &stage, password)
        .await
        .map_err(|e| e.to_string());
    admin_unstage(t, &stage).await;
    result.map_err(|e| anyhow!(e).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway_session::ExecChannel;
    use crate::test_helpers::ssh_mocks::MockTransport;
    use crate::test_helpers::tempdir::TempDir;
    use async_trait::async_trait;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    const PASSWORD: &str = "s3cret pass'word";
    const STAGE_DIR: &str = "/home/admin/.skate-stage.AbC123";

    fn stage() -> AdminStage {
        AdminStage {
            dir: STAGE_DIR.into(),
            binary_sha256: sha256_hex(b"bin"),
            spec_sha256: sha256_hex(b"spec"),
        }
    }

    fn ok(stdout: &str) -> Vec<ChannelEvent> {
        vec![
            ChannelEvent::Stdout(stdout.as_bytes().to_vec()),
            ChannelEvent::Exit(0),
        ]
    }

    /// Wraps `MockTransport` and counts `write_stdin` calls per channel.
    #[derive(Clone, Default)]
    struct Counting {
        inner: MockTransport,
        writes: Arc<Mutex<Vec<usize>>>,
    }

    struct CountingChannel {
        inner: Box<dyn ExecChannel>,
        index: usize,
        writes: Arc<Mutex<Vec<usize>>>,
    }

    #[async_trait]
    impl ExecChannel for CountingChannel {
        async fn write_stdin(&mut self, data: &[u8]) -> anyhow::Result<()> {
            self.writes.lock().unwrap()[self.index] += 1;
            self.inner.write_stdin(data).await
        }
        async fn close_stdin(&mut self) -> anyhow::Result<()> {
            self.inner.close_stdin().await
        }
        async fn next_event(&mut self) -> Option<ChannelEvent> {
            self.inner.next_event().await
        }
    }

    #[async_trait]
    impl ExecTransport for Counting {
        async fn open_exec(&self, command: &str) -> anyhow::Result<Box<dyn ExecChannel>> {
            let inner = self.inner.open_exec(command).await?;
            let mut w = self.writes.lock().unwrap();
            w.push(0);
            Ok(Box::new(CountingChannel {
                inner,
                index: w.len() - 1,
                writes: self.writes.clone(),
            }))
        }
    }

    fn scripted(elevation: Vec<ChannelEvent>) -> Counting {
        let t = Counting::default();
        t.inner.push_events(ok(&format!("{STAGE_DIR}\n")));
        for _ in 0..3 {
            t.inner.push_events(ok(""));
        }
        t.inner.push_events(elevation);
        t.inner.push_events(ok(""));
        t
    }

    #[test]
    fn admin_setup_command_verifies_before_install() {
        let cmd = admin_setup_command(&stage(), SKATELET_INSTALL_PATH).unwrap();
        assert!(cmd.starts_with("sudo -k -S -p '' sh -c '"));
        assert!(cmd.ends_with('\''));
        // exactly one quoted argument
        assert_eq!(cmd.matches('\'').count(), 4);
        let bin_check = cmd
            .find(&format!("check \"$d/skatelet\" {}", sha256_hex(b"bin")))
            .unwrap();
        let spec_check = cmd
            .find(&format!(
                "check \"$d/node-spec.json\" {}",
                sha256_hex(b"spec")
            ))
            .unwrap();
        let install = cmd
            .find("install -m 0755 \"$d/skatelet\" /usr/local/bin/skatelet")
            .unwrap();
        let setup = cmd
            .find("/usr/local/bin/skatelet admin setup --spec \"$d/node-spec.json\"")
            .unwrap();
        let copy = cmd
            .find(&format!("cp {STAGE_DIR}/skatelet \"$d/skatelet\""))
            .unwrap();
        assert!(
            copy < bin_check && bin_check < spec_check && spec_check < install && install < setup
        );
        assert!(cmd.contains("set -eu"));
        assert!(cmd.contains("exec </dev/null"));
    }

    #[test]
    fn admin_setup_command_refuses_unsafe_values() {
        for s in [
            AdminStage {
                dir: "/home/a b".into(),
                ..stage()
            },
            AdminStage {
                dir: "/home/a';rm -rf /;'".into(),
                ..stage()
            },
            AdminStage {
                dir: "relative".into(),
                ..stage()
            },
            AdminStage {
                dir: "/home/../etc".into(),
                ..stage()
            },
            AdminStage {
                binary_sha256: "abc".into(),
                ..stage()
            },
            AdminStage {
                spec_sha256: "Z".repeat(64),
                ..stage()
            },
        ] {
            assert!(
                admin_setup_command(&s, SKATELET_INSTALL_PATH).is_err(),
                "{s:?}"
            );
        }
    }

    /// Runs the real script with `sh` against a temp dir: a staged binary whose
    /// checksum doesn't match is not installed, and the existing binary is untouched.
    #[test]
    fn admin_setup_script_aborts_on_checksum_mismatch() {
        if std::process::Command::new("sha256sum")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("sha256sum not available, skipping");
            return;
        }
        let tmp = TempDir::new();
        let stage_dir = tmp.path().join("stage");
        std::fs::create_dir(&stage_dir).unwrap();
        let installed = tmp.path().join("installed-skatelet");
        let ran = tmp.path().join("ran");
        std::fs::write(&installed, "old binary").unwrap();

        let fake = format!("#!/bin/sh\necho \"$@\" > {}\n", ran.display());
        std::fs::write(stage_dir.join("skatelet"), &fake).unwrap();
        std::fs::write(stage_dir.join("node-spec.json"), "{}").unwrap();

        let run = |stage: &AdminStage| {
            let script = admin_setup_script(stage, installed.to_str().unwrap()).unwrap();
            std::process::Command::new("sh")
                .arg("-c")
                .arg(script)
                .output()
                .unwrap()
        };
        let good = AdminStage {
            dir: stage_dir.to_str().unwrap().to_string(),
            binary_sha256: sha256_hex(fake.as_bytes()),
            spec_sha256: sha256_hex(b"{}"),
        };

        // tampered binary: the expected checksum is for different content
        let tampered = AdminStage {
            binary_sha256: sha256_hex(b"what the client uploaded"),
            ..good.clone()
        };
        let out = run(&tampered);
        assert_eq!(out.status.code(), Some(CHECKSUM_MISMATCH_EXIT as i32));
        assert!(String::from_utf8_lossy(&out.stderr).contains("checksum mismatch for skatelet"));
        assert_eq!(std::fs::read_to_string(&installed).unwrap(), "old binary");
        assert!(!ran.exists());

        // tampered spec
        let out = run(&AdminStage {
            spec_sha256: sha256_hex(b"other"),
            ..good.clone()
        });
        assert_eq!(out.status.code(), Some(CHECKSUM_MISMATCH_EXIT as i32));
        assert_eq!(std::fs::read_to_string(&installed).unwrap(), "old binary");
        assert!(!ran.exists());

        // matching checksums: installed 0755 and run with the copied spec
        let out = run(&good);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(std::fs::read_to_string(&installed).unwrap(), fake);
        assert_eq!(
            std::fs::metadata(&installed).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let args = std::fs::read_to_string(&ran).unwrap();
        assert!(args.starts_with("admin setup --spec /"), "{args}");
        assert!(args.trim_end().ends_with("/node-spec.json"));
        assert!(
            !args.contains(stage_dir.to_str().unwrap()),
            "ran against the staged copy"
        );
    }

    #[tokio::test]
    async fn admin_provision_stages_private_files_and_sends_password_once_on_stdin() {
        let t = scripted(vec![
            ChannelEvent::Stdout(b"setup: 3 changed\n".to_vec()),
            ChannelEvent::Exit(0),
        ]);
        let password = Zeroizing::new(PASSWORD.to_string());

        admin_provision(&t, "n1", b"bin", b"spec", &password)
            .await
            .unwrap();

        let calls = t.inner.calls();
        let commands: Vec<_> = calls.iter().map(|c| c.command.as_str()).collect();
        assert_eq!(commands[0], STAGE_MKDIR_COMMAND);
        for (i, f) in ["skatelet", "skatelet.sha256", "node-spec.json"]
            .iter()
            .enumerate()
        {
            let p = format!("{STAGE_DIR}/{f}");
            assert_eq!(
                commands[i + 1],
                format!("umask 077 && cat > {p} && chmod 0600 {p}")
            );
        }
        assert_eq!(calls[1].stdin, b"bin");
        assert_eq!(
            calls[2].stdin,
            format!("{}  skatelet\n", sha256_hex(b"bin")).as_bytes()
        );
        assert_eq!(calls[3].stdin, b"spec");
        assert_eq!(
            commands[4],
            admin_setup_command(&stage(), SKATELET_INSTALL_PATH).unwrap()
        );
        assert_eq!(commands[5], format!("rm -rf -- {STAGE_DIR}"));
        assert_eq!(commands.len(), 6);

        // the password: only on the elevation's stdin, written once, then stdin closed
        assert_eq!(calls[4].stdin, format!("{PASSWORD}\n").as_bytes());
        assert!(calls[4].stdin_closed);
        assert_eq!(t.writes.lock().unwrap()[4], 1);
        for (i, c) in calls.iter().enumerate() {
            assert!(!c.command.contains(PASSWORD), "password in command {i}");
            if i != 4 {
                let stdin = String::from_utf8_lossy(&c.stdin);
                assert!(!stdin.contains(PASSWORD), "password on stdin of call {i}");
            }
        }
    }

    #[tokio::test]
    async fn admin_provision_wrong_password_is_reported_and_runs_nothing_else() {
        let t = scripted(vec![
            ChannelEvent::Stderr(
                b"Sorry, try again.\nsudo: no password was provided\nsudo: 1 incorrect password attempt\n".to_vec(),
            ),
            ChannelEvent::Exit(1),
        ]);
        let err = admin_provision(
            &t,
            "n1",
            b"bin",
            b"spec",
            &Zeroizing::new("Xq7-bad-pw".into()),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("n1: sudo authentication failed"), "{err}");
        assert!(err.contains("nothing on the node was changed"), "{err}");
        assert!(!err.contains("Xq7-bad-pw"), "{err}");
        // everything privileged is inside the one sudo command; after it fails the
        // client only removes its own staging directory
        let calls = t.inner.calls();
        assert_eq!(calls.len(), 6);
        assert!(calls[4].command.starts_with("sudo -k -S -p '' sh -c '"));
        assert_eq!(calls[5].command, format!("rm -rf -- {STAGE_DIR}"));
        assert!(calls.iter().filter(|c| c.command.contains("sudo")).count() == 1);
    }

    #[tokio::test]
    async fn admin_provision_checksum_mismatch_is_reported() {
        let t = scripted(vec![
            ChannelEvent::Stderr(
                b"skate: checksum mismatch for skatelet, aborting before install\n".to_vec(),
            ),
            ChannelEvent::Exit(3),
        ]);
        let err = admin_provision(&t, "n1", b"bin", b"spec", &Zeroizing::new(PASSWORD.into()))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("failed checksum verification; nothing was installed"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn admin_provision_setup_failure_is_reported() {
        let t = scripted(vec![
            ChannelEvent::Stderr(b"Error: invalid node spec\n".to_vec()),
            ChannelEvent::Exit(1),
        ]);
        let err = admin_provision(&t, "n1", b"bin", b"spec", &Zeroizing::new(PASSWORD.into()))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "n1: admin setup failed (exit 1): Error: invalid node spec"
        );
    }

    #[tokio::test]
    async fn admin_stage_refuses_unsafe_staging_dir() {
        let t = MockTransport::with_events(ok("/home/a b/x\n"));
        let err = admin_stage(&t, b"bin", b"spec").await.unwrap_err();
        assert!(err.to_string().contains("unsafe path"));
        assert_eq!(t.calls().len(), 1);
    }
}
