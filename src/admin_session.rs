//! The client side of the admin path (design.md D5).
//!
//! Every privileged command on a node goes through [`ClusterAdmin::run_sudo`], which runs
//! `sudo -k -S -p '' sh -c '<fixed command>'` on the admin SSH connection and writes the
//! sudo password once, as the first line of the channel's stdin, followed by any payload
//! (a manifest). `-k` ignores cached sudo credentials, so every admin call needs the
//! password; `-p ''` keeps the prompt out of the output.
//!
//! The password is prompted at most once per CLI command and cluster, held in an
//! [`AdminSession`] for the command's lifetime, and zeroised when the session is dropped.
//! If sudo rejects it on a node, the user is told which node and asked again. It never
//! goes into a command line, the environment, a file, a log or printed output.
//!
//! With the global `--sudo-password-stdin` flag the password is instead read once, at
//! startup, as the first line of stdin (see [`read_stdin_password`]), and a rejected
//! password is an error rather than a new prompt, since stdin can't be re-read.
//!
//! Provisioning, upgrades and peer changes stage files in the admin's home, then run one
//! elevation that verifies and installs them and runs `skatelet admin setup`.

use crate::gateway_session::{ChannelEvent, ExecOutput, ExecTransport, exec_with_stdin};
use anyhow::{anyhow, bail};
use colored::Colorize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::io::Read;
use std::sync::OnceLock;
use tokio::sync::Mutex;
use zeroize::Zeroizing;

pub const SKATELET_INSTALL_PATH: &str = "/usr/local/bin/skatelet";

/// Admin commands run under sudo. Fixed strings: values reach them only on stdin.
pub const ADMIN_APPLY_COMMAND: &str = "skatelet apply -";
pub const ADMIN_DELETE_COMMAND: &str = "skatelet delete -";
pub const ADMIN_INFO_WITH_SECRETS_COMMAND: &str = "skatelet system info --include-secret-values";
/// Checks the password before a command that has a payload; see `run_sudo`.
const VERIFY_COMMAND: &str = "true";

/// Creates a private staging directory in the admin's home and prints its path.
const STAGE_MKDIR_COMMAND: &str = "umask 077 && mktemp -d \"$HOME/.skate-stage.XXXXXX\"";

/// Exit status of the elevation script when a staged file fails its checksum.
const CHECKSUM_MISMATCH_EXIT: u32 = 3;

/// The line written after the password when a payload follows. The command checks it
/// before reading the payload, so if sudo ever doesn't read the password (eg a
/// `NOPASSWD` rule), the password is not passed on to the command as input.
const PAYLOAD_MARKER: &str = "SKATE-PAYLOAD-1";
/// Exit status when the line after the password is not `PAYLOAD_MARKER`.
const STDIN_GUARD_EXIT: u32 = 4;
const STDIN_GUARD_MESSAGE: &str = "skate: sudo did not read the password";

/// Password attempts per admin call before giving up.
const MAX_PASSWORD_ATTEMPTS: usize = 3;

/// The longest sudo password line accepted on stdin, in bytes.
const MAX_STDIN_PASSWORD_LEN: usize = 4096;

/// Asks the user for the sudo password.
pub trait PasswordPrompt: Send + Sync {
    fn prompt(&self, message: &str) -> anyhow::Result<Zeroizing<String>>;

    /// Whether a rejected password can be asked for again. When false, a password sudo
    /// rejects fails the admin call.
    fn can_retry(&self) -> bool {
        true
    }
}

/// The password read from stdin by `--sudo-password-stdin`, once per process.
static STDIN_PASSWORD: OnceLock<Zeroizing<String>> = OnceLock::new();

/// Reads the sudo password as the first line of `r`, one byte at a time so nothing past
/// the line is consumed (eg a manifest for `skate apply -f -`). A trailing `\r` is
/// dropped; a missing final newline is accepted.
pub fn read_password_line<R: Read>(mut r: R) -> anyhow::Result<Zeroizing<String>> {
    let mut line = Zeroizing::new(Vec::with_capacity(128));
    let mut byte = Zeroizing::new([0u8; 1]);
    let mut saw_newline = false;
    loop {
        let n = match r.read(&mut byte[..]) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => bail!("failed to read the sudo password from stdin: {}", e),
        };
        if n == 0 {
            break;
        }
        if byte[0] == b'\n' {
            saw_newline = true;
            break;
        }
        if line.len() >= MAX_STDIN_PASSWORD_LEN {
            bail!(
                "the sudo password on stdin is longer than {} bytes",
                MAX_STDIN_PASSWORD_LEN
            );
        }
        line.push(byte[0]);
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    if line.is_empty() && !saw_newline {
        bail!("--sudo-password-stdin: no sudo password on stdin");
    }
    let password = std::str::from_utf8(&line)
        .map_err(|_| anyhow!("the sudo password on stdin is not valid UTF-8"))?;
    Ok(Zeroizing::new(password.to_string()))
}

/// Reads the sudo password from stdin for this process (`--sudo-password-stdin`). Call
/// once, before anything else reads stdin; later admin sessions use it instead of
/// prompting.
pub fn read_stdin_password() -> anyhow::Result<()> {
    if STDIN_PASSWORD.get().is_some() {
        return Ok(());
    }
    // unbuffered: std's Stdin would buffer, and keep a copy of, more than the line
    use std::os::fd::AsFd;
    let fd = std::io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| anyhow!("failed to open stdin: {}", e))?;
    let password = read_password_line(std::fs::File::from(fd))?;
    let _ = STDIN_PASSWORD.set(password);
    Ok(())
}

/// A password supplied up front (`--sudo-password-stdin`): never re-prompted.
pub struct SuppliedPassword(Zeroizing<String>);

impl PasswordPrompt for SuppliedPassword {
    fn prompt(&self, _message: &str) -> anyhow::Result<Zeroizing<String>> {
        Ok(self.0.clone())
    }

    fn can_retry(&self) -> bool {
        false
    }
}

/// Prompts on the local terminal, without echo. Fails without a terminal, so admin
/// operations can't run unattended.
pub struct TerminalPrompt;

impl PasswordPrompt for TerminalPrompt {
    fn prompt(&self, message: &str) -> anyhow::Result<Zeroizing<String>> {
        let password = dialoguer::Password::new()
            .with_prompt(message)
            .allow_empty_password(true)
            .interact()
            .map_err(|e| anyhow!("failed to read the sudo password: {}", e))?;
        Ok(Zeroizing::new(password))
    }
}

/// The admin credentials of one CLI command: the sudo password per cluster, prompted on
/// first use and dropped (zeroised) with the session.
pub struct AdminSession {
    prompt: Box<dyn PasswordPrompt>,
    passwords: Mutex<HashMap<String, Zeroizing<String>>>,
    /// `(cluster, node)` pairs where sudo has accepted the cached password.
    verified: Mutex<HashSet<(String, String)>>,
}

impl Default for AdminSession {
    fn default() -> Self {
        Self::for_cli()
    }
}

impl AdminSession {
    /// The session for a CLI command: the password from stdin if `--sudo-password-stdin`
    /// read one, otherwise prompted on the terminal.
    pub fn for_cli() -> Self {
        Self::with_password(STDIN_PASSWORD.get().cloned())
    }

    /// Uses `password` if given, without re-prompting; otherwise prompts on the
    /// terminal.
    pub fn with_password(password: Option<Zeroizing<String>>) -> Self {
        match password {
            Some(p) => Self::with_prompt(Box::new(SuppliedPassword(p))),
            None => Self::interactive(),
        }
    }

    /// Prompts on the terminal when a password is first needed.
    pub fn interactive() -> Self {
        Self::with_prompt(Box::new(TerminalPrompt))
    }

    /// Whether a password sudo rejects is asked for again.
    #[cfg(test)]
    pub fn reprompts(&self) -> bool {
        self.prompt.can_retry()
    }

    pub fn with_prompt(prompt: Box<dyn PasswordPrompt>) -> Self {
        AdminSession {
            prompt,
            passwords: Mutex::new(HashMap::new()),
            verified: Mutex::new(HashSet::new()),
        }
    }

    /// The session's admin credentials for one cluster.
    pub fn cluster<'a>(&'a self, cluster: &'a str) -> ClusterAdmin<'a> {
        ClusterAdmin {
            session: self,
            cluster,
        }
    }
}

/// An [`AdminSession`] bound to one cluster: what admin operations take.
#[derive(Clone, Copy)]
pub struct ClusterAdmin<'a> {
    session: &'a AdminSession,
    cluster: &'a str,
}

impl fmt::Debug for ClusterAdmin<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ClusterAdmin({})", self.cluster)
    }
}

fn sudo_wrong_password(stderr: &str) -> bool {
    [
        "incorrect password",
        "Sorry, try again",
        "no password was provided",
    ]
    .iter()
    .any(|m| stderr.contains(m))
}

fn sudo_not_permitted(stderr: &str) -> bool {
    [
        "not in the sudoers",
        "is not allowed to run sudo",
        "may not run sudo",
        "a password is required",
    ]
    .iter()
    .any(|m| stderr.contains(m))
}

/// The command line for running `command` as root: `sudo -k -S -p '' sh -c '...'`.
///
/// Without a payload, the command's stdin is `/dev/null`. With one, the command first
/// checks for `PAYLOAD_MARKER` and then reads the payload from stdin. `command` is
/// fixed text (or built only from validated values) and may not contain `'`.
pub fn sudo_command(command: &str, payload: bool) -> anyhow::Result<String> {
    Ok(format!(
        "sudo -k -S -p '' sh -c '{}'",
        sudo_script(command, payload)?
    ))
}

/// The script `sudo_command` runs with `sh -c`: the stdin guard, then `command`.
fn sudo_script(command: &str, payload: bool) -> anyhow::Result<String> {
    if command.contains('\'') {
        bail!("refusing a sudo command that contains a single quote");
    }
    let guard = stdin_guard();
    if payload {
        Ok(format!("{guard}\n{command}"))
    } else {
        Ok(format!("{guard}\nexec </dev/null\n{command}"))
    }
}

/// Every command checks for the marker line, payload or not: under NOPASSWD sudo
/// doesn't read the password, so the command would see it here and refuses.
fn stdin_guard() -> String {
    format!(
        r#"IFS= read -r l && [ "$l" = {PAYLOAD_MARKER} ] || {{ echo "{STDIN_GUARD_MESSAGE} (is NOPASSWD set for the admin user?); refusing" >&2; exit {STDIN_GUARD_EXIT}; }}"#
    )
}

/// Quotes `s` as one word for a POSIX shell.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:@%+,".contains(&b))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Like `sudo_command` with a payload, for a command whose stdin is streamed after
/// [`sudo_stream_preamble`]. The script is quoted, so `command` may hold any text.
pub fn sudo_stream_command(command: &str) -> String {
    format!(
        "sudo -k -S -p '' sh -c {}",
        shell_quote(&format!("{}\n{command}", stdin_guard()))
    )
}

/// What a [`sudo_stream_command`] reads first: the password line, then the marker.
pub fn sudo_stream_preamble(password: &str) -> Zeroizing<Vec<u8>> {
    let mut data = Zeroizing::new(Vec::with_capacity(
        password.len() + PAYLOAD_MARKER.len() + 2,
    ));
    data.extend_from_slice(password.as_bytes());
    data.push(b'\n');
    data.extend_from_slice(PAYLOAD_MARKER.as_bytes());
    data.push(b'\n');
    data
}

/// Runs one sudo command: the password line, then the marker and payload, then EOF.
async fn sudo_once(
    t: &dyn ExecTransport,
    node_name: &str,
    command_line: &str,
    password: &Zeroizing<String>,
    payload: Option<&[u8]>,
    stream: bool,
) -> anyhow::Result<ExecOutput> {
    let mut ch = t.open_exec(command_line).await?;
    {
        let mut line = Zeroizing::new(Vec::with_capacity(password.len() + 1));
        line.extend_from_slice(password.as_bytes());
        line.push(b'\n');
        ch.write_stdin(&line).await?;
    }
    {
        let payload = payload.unwrap_or_default();
        let mut data = Vec::with_capacity(PAYLOAD_MARKER.len() + 1 + payload.len());
        data.extend_from_slice(PAYLOAD_MARKER.as_bytes());
        data.push(b'\n');
        data.extend_from_slice(payload);
        ch.write_stdin(&data).await?;
    }
    ch.close_stdin().await?;

    let mut stdout = vec![];
    let mut stderr = vec![];
    let mut exit_status = None;
    let mut at_line_start = true;
    while let Some(event) = ch.next_event().await {
        match event {
            ChannelEvent::Stdout(d) => {
                if stream {
                    let s = String::from_utf8_lossy(&d);
                    for part in s.split_inclusive('\n') {
                        if at_line_start {
                            print!("{} | ", node_name);
                        }
                        print!("{}", part);
                        at_line_start = part.ends_with('\n');
                    }
                }
                stdout.extend(d);
            }
            ChannelEvent::Stderr(d) => stderr.extend(d),
            ChannelEvent::Exit(code) => exit_status = Some(code),
            ChannelEvent::Signal(_) => {}
        }
    }
    Ok(ExecOutput {
        exit_status,
        stdout: String::from_utf8_lossy(&stdout).to_string(),
        stderr: String::from_utf8_lossy(&stderr).to_string(),
    })
}

impl ClusterAdmin<'_> {
    pub fn cluster_name(&self) -> &str {
        self.cluster
    }

    /// The cached password, or a new one from the prompt.
    async fn password(
        &self,
        node_name: &str,
        rejected: bool,
    ) -> Result<Zeroizing<String>, Box<dyn Error>> {
        let mut passwords = self.session.passwords.lock().await;
        if let Some(p) = passwords.get(self.cluster) {
            return Ok(p.clone());
        }
        let message = if rejected {
            format!(
                "sudo rejected the password on {}. sudo password for the admin user on cluster {}",
                node_name, self.cluster
            )
        } else {
            format!(
                "sudo password for the admin user on cluster {}",
                self.cluster
            )
        };
        let password = self.session.prompt.prompt(&message)?;
        if password.contains(['\n', '\r']) {
            return Err(anyhow!("the sudo password can't contain a line break").into());
        }
        passwords.insert(self.cluster.to_string(), password.clone());
        Ok(password)
    }

    /// Drops the cached password if it is still the one sudo rejected.
    async fn forget(&self, rejected: &Zeroizing<String>) {
        let mut passwords = self.session.passwords.lock().await;
        if passwords.get(self.cluster) == Some(rejected) {
            passwords.remove(self.cluster);
        }
    }

    fn verified_key(&self, node_name: &str) -> (String, String) {
        (self.cluster.to_string(), node_name.to_string())
    }

    async fn run_sudo_attempts(
        &self,
        t: &dyn ExecTransport,
        node_name: &str,
        command_line: &str,
        payload: Option<&[u8]>,
        stream: bool,
    ) -> Result<ExecOutput, Box<dyn Error>> {
        let mut rejected = false;
        for _ in 0..MAX_PASSWORD_ATTEMPTS {
            let password = self.password(node_name, rejected).await?;
            let out = sudo_once(t, node_name, command_line, &password, payload, stream)
                .await
                .map_err(|e| anyhow!("{}: {:#}", node_name, e))?;
            if out.exit_status == Some(1) && sudo_wrong_password(&out.stderr) {
                if !self.session.prompt.can_retry() {
                    return Err(anyhow!(
                        "{}: sudo rejected the password given with --sudo-password-stdin; nothing on the node was changed",
                        node_name
                    )
                    .into());
                }
                eprintln!(
                    "{}: sudo rejected the password; nothing on the node was changed",
                    node_name
                );
                self.forget(&password).await;
                rejected = true;
                continue;
            }
            if out.exit_status == Some(1) && sudo_not_permitted(&out.stderr) {
                return Err(anyhow!(
                    "{}: sudo refused (the admin user may not use sudo); nothing on the node was changed",
                    node_name
                )
                .into());
            }
            if out.exit_status == Some(STDIN_GUARD_EXIT) && out.stderr.contains(STDIN_GUARD_MESSAGE)
            {
                return Err(anyhow!(
                    "{}: sudo did not ask for a password (is NOPASSWD set for the admin user?); refused to run the command",
                    node_name
                )
                .into());
            }
            self.session
                .verified
                .lock()
                .await
                .insert(self.verified_key(node_name));
            return Ok(out);
        }
        Err(anyhow!(
            "{}: sudo authentication failed after {} attempts; nothing on the node was changed",
            node_name,
            MAX_PASSWORD_ATTEMPTS
        )
        .into())
    }

    /// Checks the password with sudo on `t`, prompting as `run_sudo` does, and returns
    /// it for a [`sudo_stream_command`].
    pub async fn checked_password(
        &self,
        t: &dyn ExecTransport,
        node_name: &str,
    ) -> Result<Zeroizing<String>, Box<dyn Error>> {
        let out = self
            .run_sudo(t, node_name, VERIFY_COMMAND, None, false)
            .await?;
        if out.exit_status != Some(0) {
            return Err(anyhow!("{}: sudo check failed: {}", node_name, out.stderr.trim()).into());
        }
        self.password(node_name, false).await
    }

    /// Runs the fixed `command` as root on `t`, sending the password once on stdin and
    /// then `payload`, if any. Re-prompts (up to `MAX_PASSWORD_ATTEMPTS` times) if sudo
    /// rejects the password. Returns the command's output and exit status; with `stream`
    /// its stdout is also printed as it arrives, prefixed with the node name.
    ///
    /// sudo reads further stdin lines as new password attempts after a wrong password, so
    /// before the first command with a payload on a node the password is checked with a
    /// command that has none. A wrong password then costs one failed attempt, and the
    /// payload is never read by sudo.
    pub async fn run_sudo(
        &self,
        t: &dyn ExecTransport,
        node_name: &str,
        command: &str,
        payload: Option<&[u8]>,
        stream: bool,
    ) -> Result<ExecOutput, Box<dyn Error>> {
        let command_line = sudo_command(command, payload.is_some())?;
        if payload.is_some()
            && !self
                .session
                .verified
                .lock()
                .await
                .contains(&self.verified_key(node_name))
        {
            let verify = sudo_command(VERIFY_COMMAND, false)?;
            let out = self
                .run_sudo_attempts(t, node_name, &verify, None, false)
                .await?;
            if out.exit_status != Some(0) {
                return Err(
                    anyhow!("{}: sudo check failed: {}", node_name, out.stderr.trim()).into(),
                );
            }
        }
        self.run_sudo_attempts(t, node_name, &command_line, payload, stream)
            .await
    }
}

/// A staging directory on the node, and the checksums of what was uploaded into it.
/// Without a binary, setup runs the skatelet already installed on the node.
#[derive(Debug, Clone, PartialEq)]
pub struct AdminStage {
    pub dir: String,
    pub binary_sha256: Option<String>,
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
/// is untouched. Without a staged binary it runs the installed skatelet.
pub fn admin_setup_script(stage: &AdminStage, install_path: &str) -> anyhow::Result<String> {
    shell_safe_path(&stage.dir)?;
    shell_safe_path(install_path)?;
    if let Some(sha) = &stage.binary_sha256 {
        sha256_value(sha)?;
    }
    sha256_value(&stage.spec_sha256)?;
    let AdminStage {
        dir,
        binary_sha256,
        spec_sha256,
    } = stage;
    let (copy_binary, check_binary, install) = match binary_sha256 {
        Some(binary_sha256) => (
            format!("cp {dir}/skatelet \"$d/skatelet\"\n"),
            format!("check \"$d/skatelet\" {binary_sha256} skatelet\n"),
            format!("install -m 0755 \"$d/skatelet\" {install_path}\n"),
        ),
        None => Default::default(),
    };
    let mode = if binary_sha256.is_none() {
        " --reconfigure"
    } else {
        ""
    };
    // No single quotes: the script goes inside sh -c '...'.
    Ok(format!(
        r#"set -eu
d=$(mktemp -d)
trap "rm -rf \"$d\"" EXIT
{copy_binary}cp {dir}/node-spec.json "$d/node-spec.json"
check() {{ [ "$(sha256sum "$1" | cut -d" " -f1)" = "$2" ] || {{ echo "skate: checksum mismatch for $3, aborting before install" >&2; exit {CHECKSUM_MISMATCH_EXIT}; }}; }}
{check_binary}check "$d/node-spec.json" {spec_sha256} node-spec.json
{install}{install_path} admin setup --spec "$d/node-spec.json"{mode}"#
    ))
}

/// The one elevated command for provisioning, upgrades and reconfiguration, as
/// `admin_elevate` runs it.
#[cfg(test)]
fn admin_setup_command(stage: &AdminStage, install_path: &str) -> anyhow::Result<String> {
    sudo_command(&admin_setup_script(stage, install_path)?, false)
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

/// Uploads the binary (if any), its sha256 and the spec into a new 0700 directory in the
/// admin's home, each file mode 0600.
pub async fn admin_stage(
    t: &dyn ExecTransport,
    binary: Option<&[u8]>,
    spec_json: &[u8],
) -> anyhow::Result<AdminStage> {
    let out = exec_with_stdin(t, STAGE_MKDIR_COMMAND, b"").await?;
    if out.exit_status != Some(0) {
        bail!("failed to create staging directory: {}", out.stderr.trim());
    }
    let dir = out.stdout.trim().to_string();
    shell_safe_path(&dir)?;
    let stage = AdminStage {
        binary_sha256: binary.map(sha256_hex),
        spec_sha256: sha256_hex(spec_json),
        dir,
    };
    if let (Some(binary), Some(sha)) = (binary, &stage.binary_sha256) {
        upload(t, &format!("{}/skatelet", stage.dir), binary).await?;
        upload(
            t,
            &format!("{}/skatelet.sha256", stage.dir),
            format!("{}  skatelet\n", sha).as_bytes(),
        )
        .await?;
    }
    upload(t, &format!("{}/node-spec.json", stage.dir), spec_json).await?;
    Ok(stage)
}

/// Removes the staging directory. Best effort.
pub async fn admin_unstage(t: &dyn ExecTransport, stage: &AdminStage) {
    if shell_safe_path(&stage.dir).is_ok() {
        let _ = exec_with_stdin(t, &format!("rm -rf -- {}", stage.dir), b"").await;
    }
}

/// Runs the setup elevation and streams its output.
pub async fn admin_elevate(
    admin: ClusterAdmin<'_>,
    t: &dyn ExecTransport,
    node_name: &str,
    stage: &AdminStage,
) -> Result<(), Box<dyn Error>> {
    let script = admin_setup_script(stage, SKATELET_INSTALL_PATH)?;
    let summary = match &stage.binary_sha256 {
        Some(sha) => format!(
            "sudo -k -S -p '' sh -c '<verify sha256 {}> && install {} && skatelet admin setup'",
            &sha[..12],
            SKATELET_INSTALL_PATH
        ),
        None => format!(
            "sudo -k -S -p '' sh -c '<verify node-spec.json> && {} admin setup'",
            SKATELET_INSTALL_PATH
        ),
    };
    println!("{} | > {}", node_name, summary.green());

    let out = admin.run_sudo(t, node_name, &script, None, true).await?;
    let stderr = out.stderr.trim();
    match out.exit_status {
        Some(0) => {
            if !stderr.is_empty() {
                eprintln!("{}", stderr);
            }
            Ok(())
        }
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

/// Stages, elevates once, and removes the staging directory. With a binary it is
/// verified and installed first (provisioning, upgrades); without one the installed
/// skatelet converges the node to the new spec (peer and policy changes).
pub async fn admin_provision(
    admin: ClusterAdmin<'_>,
    t: &dyn ExecTransport,
    node_name: &str,
    binary: Option<&[u8]>,
    spec_json: &[u8],
) -> Result<(), Box<dyn Error>> {
    let stage = admin_stage(t, binary, spec_json)
        .await
        .map_err(|e| anyhow!("{}: {:#}", node_name, e))?;
    let result = admin_elevate(admin, t, node_name, &stage)
        .await
        .map_err(|e| e.to_string());
    admin_unstage(t, &stage).await;
    result.map_err(|e| anyhow!(e).into())
}

fn admin_result(what: &str, out: ExecOutput) -> Result<(String, String), Box<dyn Error>> {
    match out.exit_status {
        Some(0) => Ok((out.stdout.trim().to_string(), out.stderr.trim().to_string())),
        status => {
            let message = if out.stderr.trim().is_empty() {
                out.stdout.trim()
            } else {
                out.stderr.trim()
            };
            let status = status.map_or("none".to_string(), |s| s.to_string());
            Err(anyhow!("failed to {}: exit code {}, {}", what, status, message).into())
        }
    }
}

/// `skatelet apply -` as root, with the manifest on stdin after the password.
pub async fn admin_apply(
    admin: ClusterAdmin<'_>,
    t: &dyn ExecTransport,
    node_name: &str,
    manifest: &str,
) -> Result<(String, String), Box<dyn Error>> {
    let out = admin
        .run_sudo(
            t,
            node_name,
            ADMIN_APPLY_COMMAND,
            Some(manifest.as_bytes()),
            false,
        )
        .await?;
    admin_result("apply resource", out)
}

/// `skatelet delete -` as root, with the manifest on stdin after the password.
pub async fn admin_remove_by_manifest(
    admin: ClusterAdmin<'_>,
    t: &dyn ExecTransport,
    node_name: &str,
    manifest: &str,
) -> Result<(String, String), Box<dyn Error>> {
    let out = admin
        .run_sudo(
            t,
            node_name,
            ADMIN_DELETE_COMMAND,
            Some(manifest.as_bytes()),
            false,
        )
        .await?;
    admin_result("remove resource", out)
}

/// `skatelet system info --include-secret-values` as root; returns its JSON output.
pub async fn admin_system_info_with_secrets(
    admin: ClusterAdmin<'_>,
    t: &dyn ExecTransport,
    node_name: &str,
) -> Result<String, Box<dyn Error>> {
    let out = admin
        .run_sudo(t, node_name, ADMIN_INFO_WITH_SECRETS_COMMAND, None, false)
        .await?;
    Ok(admin_result("get system info", out)?.0)
}

#[cfg(test)]
pub mod testing {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;

    /// A `PasswordPrompt` that answers from a list and records each prompt message.
    #[derive(Clone, Default)]
    pub struct ScriptedPrompt {
        answers: Arc<std::sync::Mutex<VecDeque<String>>>,
        prompts: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl ScriptedPrompt {
        pub fn new(answers: &[&str]) -> Self {
            let p = ScriptedPrompt::default();
            p.answers
                .lock()
                .unwrap()
                .extend(answers.iter().map(|a| a.to_string()));
            p
        }

        pub fn prompts(&self) -> Vec<String> {
            self.prompts.lock().unwrap().clone()
        }

        pub fn session(&self) -> AdminSession {
            AdminSession::with_prompt(Box::new(self.clone()))
        }
    }

    impl PasswordPrompt for ScriptedPrompt {
        fn prompt(&self, message: &str) -> anyhow::Result<Zeroizing<String>> {
            self.prompts.lock().unwrap().push(message.to_string());
            let answer = self
                .answers
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| anyhow!("no scripted password left"))?;
            Ok(Zeroizing::new(answer))
        }
    }

    pub fn sudo_ok(stdout: &str) -> Vec<ChannelEvent> {
        vec![
            ChannelEvent::Stdout(stdout.as_bytes().to_vec()),
            ChannelEvent::Exit(0),
        ]
    }

    pub fn sudo_rejects_password() -> Vec<ChannelEvent> {
        vec![
            ChannelEvent::Stderr(
                b"Sorry, try again.\nsudo: no password was provided\nsudo: 1 incorrect password attempt\n"
                    .to_vec(),
            ),
            ChannelEvent::Exit(1),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::gateway_session::ExecChannel;
    use crate::test_helpers::ssh_mocks::MockTransport;
    use crate::test_helpers::tempdir::TempDir;
    use async_trait::async_trait;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    const PASSWORD: &str = "s3cret pass'word";
    const STAGE_DIR: &str = "/home/admin/.skate-stage.AbC123";
    const MANIFEST: &str = "apiVersion: v1\nkind: Pod\nmetadata:\n  name: p\n";

    fn stage() -> AdminStage {
        AdminStage {
            dir: STAGE_DIR.into(),
            binary_sha256: Some(sha256_hex(b"bin")),
            spec_sha256: sha256_hex(b"spec"),
        }
    }

    fn ok(stdout: &str) -> Vec<ChannelEvent> {
        sudo_ok(stdout)
    }

    /// Wraps `MockTransport` and records each `write_stdin` call per channel.
    #[derive(Clone, Default)]
    struct Recording {
        inner: MockTransport,
        writes: Arc<Mutex<Vec<Vec<Vec<u8>>>>>,
    }

    struct RecordingChannel {
        inner: Box<dyn ExecChannel>,
        index: usize,
        writes: Arc<Mutex<Vec<Vec<Vec<u8>>>>>,
    }

    #[async_trait]
    impl ExecChannel for RecordingChannel {
        async fn write_stdin(&mut self, data: &[u8]) -> anyhow::Result<()> {
            self.writes.lock().unwrap()[self.index].push(data.to_vec());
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
    impl ExecTransport for Recording {
        async fn open_exec(&self, command: &str) -> anyhow::Result<Box<dyn ExecChannel>> {
            let inner = self.inner.open_exec(command).await?;
            let mut w = self.writes.lock().unwrap();
            w.push(vec![]);
            Ok(Box::new(RecordingChannel {
                inner,
                index: w.len() - 1,
                writes: self.writes.clone(),
            }))
        }
    }

    impl Recording {
        fn with(scripts: Vec<Vec<ChannelEvent>>) -> Self {
            let t = Recording::default();
            for s in scripts {
                t.inner.push_events(s);
            }
            t
        }
        fn writes(&self, call: usize) -> Vec<Vec<u8>> {
            self.writes.lock().unwrap()[call].clone()
        }
    }

    /// mkdir, 3 uploads, then the given elevation answers, then the unstage.
    fn scripted(elevations: Vec<Vec<ChannelEvent>>) -> Recording {
        let t = Recording::default();
        t.inner.push_events(ok(&format!("{STAGE_DIR}\n")));
        for _ in 0..3 {
            t.inner.push_events(ok(""));
        }
        for e in elevations {
            t.inner.push_events(e);
        }
        t.inner.push_events(ok(""));
        t
    }

    /// What a payload-less sudo call writes: the password line, then the marker.
    fn no_payload(password: &str) -> Vec<u8> {
        let mut v = line(password);
        v.extend_from_slice(format!("{PAYLOAD_MARKER}\n").as_bytes());
        v
    }

    fn line(password: &str) -> Vec<u8> {
        format!("{password}\n").into_bytes()
    }

    fn count(haystack: &[u8], needle: &str) -> usize {
        String::from_utf8_lossy(haystack).matches(needle).count()
    }

    /// No command line carries the password, and each stdin carries it exactly once, as
    /// its first line and first write.
    fn assert_password_only_first_on_stdin(t: &Recording, password: &str) {
        for (i, c) in t.inner.calls().iter().enumerate() {
            assert!(!c.command.contains(password), "password in command {i}");
            if c.command.starts_with("sudo ") {
                assert_eq!(count(&c.stdin, password), 1, "call {i}");
                assert!(c.stdin.starts_with(&line(password)), "call {i}");
                assert_eq!(t.writes(i)[0], line(password), "call {i}");
                assert!(c.stdin_closed);
            } else {
                assert_eq!(count(&c.stdin, password), 0, "password on stdin of {i}");
            }
        }
    }

    #[test]
    fn admin_setup_command_verifies_before_install() {
        let cmd = admin_setup_command(&stage(), SKATELET_INSTALL_PATH).unwrap();
        assert!(!cmd.contains("--reconfigure"));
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
    fn reconfigure_command_runs_the_installed_skatelet_without_installing() {
        let stage = AdminStage {
            binary_sha256: None,
            ..stage()
        };
        let cmd = admin_setup_command(&stage, SKATELET_INSTALL_PATH).unwrap();
        assert!(cmd.contains("--reconfigure"));
        assert!(!cmd.contains("install -m"));
        assert!(!cmd.contains("$d/skatelet\""));
        let check = cmd.find("check \"$d/node-spec.json\"").unwrap();
        let setup = cmd
            .find("/usr/local/bin/skatelet admin setup --spec \"$d/node-spec.json\"")
            .unwrap();
        assert!(check < setup);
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
                binary_sha256: Some("abc".into()),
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
        assert!(sudo_command("echo 'x'", false).is_err());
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
            binary_sha256: Some(sha256_hex(fake.as_bytes())),
            spec_sha256: sha256_hex(b"{}"),
        };

        // tampered binary: the expected checksum is for different content
        let tampered = AdminStage {
            binary_sha256: Some(sha256_hex(b"what the client uploaded")),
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

    /// Runs the payload guard with `sh`: after sudo has read the password line, the
    /// command gets exactly the payload; if sudo didn't read it (NOPASSWD), the command
    /// refuses without reading on or echoing the password.
    #[test]
    fn payload_guard_passes_only_the_payload_to_the_command() {
        let script = sudo_script("cat", true).unwrap();
        let run = |stdin: &str| {
            use std::io::Write;
            let mut child = std::process::Command::new("sh")
                .arg("-c")
                .arg(&script)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(stdin.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        };
        // what the command sees once sudo has consumed the first line
        let out = run(&format!("{PAYLOAD_MARKER}\n{MANIFEST}"));
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), MANIFEST);

        // sudo didn't read the password: the command sees it first and refuses
        let out = run(&format!("{PASSWORD}\n{PAYLOAD_MARKER}\n{MANIFEST}"));
        assert_eq!(out.status.code(), Some(STDIN_GUARD_EXIT as i32));
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(STDIN_GUARD_MESSAGE), "{stderr}");
        assert!(!stderr.contains(PASSWORD));

        // without a payload the command's stdin is /dev/null after the marker...
        let script = sudo_script("cat", false).unwrap();
        let run_plain = |stdin: &str| {
            use std::io::Write;
            let mut child = std::process::Command::new("sh")
                .arg("-c")
                .arg(&script)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(stdin.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        };
        let out = run_plain(&format!("{PAYLOAD_MARKER}\nleftover"));
        assert!(out.status.success());
        assert!(out.stdout.is_empty());

        // ...and NOPASSWD is caught there too, e.g. for admin setup or the password check
        let out = run_plain(&format!("{PASSWORD}\n{PAYLOAD_MARKER}\n"));
        assert_eq!(out.status.code(), Some(STDIN_GUARD_EXIT as i32));
        assert!(!String::from_utf8_lossy(&out.stderr).contains(PASSWORD));
    }

    #[tokio::test]
    async fn admin_provision_stages_private_files_and_sends_password_once_on_stdin() {
        let t = scripted(vec![vec![
            ChannelEvent::Stdout(b"setup: 3 changed\n".to_vec()),
            ChannelEvent::Exit(0),
        ]]);
        let prompt = ScriptedPrompt::new(&[PASSWORD]);
        let session = prompt.session();

        admin_provision(session.cluster("c"), &t, "n1", Some(b"bin"), b"spec")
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
        assert_eq!(calls[4].stdin, no_payload(PASSWORD));
        assert_eq!(
            t.writes(4),
            vec![line(PASSWORD), format!("{PAYLOAD_MARKER}\n").into_bytes()]
        );
        assert_password_only_first_on_stdin(&t, PASSWORD);
        assert_eq!(prompt.prompts().len(), 1);
    }

    #[tokio::test]
    async fn admin_provision_without_binary_stages_only_the_spec() {
        let t = Recording::with(vec![
            ok(&format!("{STAGE_DIR}\n")),
            ok(""),
            ok("setup: peers changed\n"),
            ok(""),
        ]);
        let session = ScriptedPrompt::new(&[PASSWORD]).session();
        admin_provision(session.cluster("c"), &t, "n1", None, b"spec")
            .await
            .unwrap();
        let calls = t.inner.calls();
        assert_eq!(calls.len(), 4);
        let p = format!("{STAGE_DIR}/node-spec.json");
        assert_eq!(
            calls[1].command,
            format!("umask 077 && cat > {p} && chmod 0600 {p}")
        );
        let stage = AdminStage {
            binary_sha256: None,
            ..stage()
        };
        assert_eq!(
            calls[2].command,
            admin_setup_command(&stage, SKATELET_INSTALL_PATH).unwrap()
        );
        assert_password_only_first_on_stdin(&t, PASSWORD);
    }

    #[tokio::test]
    async fn admin_provision_wrong_password_is_reported_and_reprompted() {
        let t = scripted(vec![sudo_rejects_password(), ok("setup: ok\n")]);
        let prompt = ScriptedPrompt::new(&["Xq7-bad-pw", PASSWORD]);
        let session = prompt.session();
        admin_provision(session.cluster("c"), &t, "n1", Some(b"bin"), b"spec")
            .await
            .unwrap();
        let prompts = prompt.prompts();
        assert_eq!(prompts.len(), 2);
        assert!(
            prompts[1].contains("sudo rejected the password on n1"),
            "{prompts:?}"
        );
        let calls = t.inner.calls();
        // the same elevation, retried with the new password; nothing else ran under sudo
        assert_eq!(calls.len(), 7);
        assert_eq!(calls[4].command, calls[5].command);
        assert_eq!(calls[4].stdin, no_payload("Xq7-bad-pw"));
        assert_eq!(calls[5].stdin, no_payload(PASSWORD));
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.command.starts_with("sudo"))
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn admin_provision_gives_up_after_repeated_wrong_passwords() {
        let t = scripted(vec![
            sudo_rejects_password(),
            sudo_rejects_password(),
            sudo_rejects_password(),
        ]);
        let session = ScriptedPrompt::new(&["a1", "a2", "a3"]).session();
        let err = admin_provision(session.cluster("c"), &t, "n1", Some(b"bin"), b"spec")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("n1: sudo authentication failed after 3 attempts"),
            "{err}"
        );
        assert!(err.contains("nothing on the node was changed"), "{err}");
        for pw in ["a1", "a2", "a3"] {
            assert!(!err.contains(pw), "{err}");
        }
        let calls = t.inner.calls();
        assert_eq!(calls.len(), 8);
        assert_eq!(calls[7].command, format!("rm -rf -- {STAGE_DIR}"));
    }

    #[tokio::test]
    async fn admin_provision_not_permitted_is_not_retried() {
        let t = scripted(vec![vec![
            ChannelEvent::Stderr(b"admin is not in the sudoers file.\n".to_vec()),
            ChannelEvent::Exit(1),
        ]]);
        let prompt = ScriptedPrompt::new(&[PASSWORD]);
        let session = prompt.session();
        let err = admin_provision(session.cluster("c"), &t, "n1", Some(b"bin"), b"spec")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("n1: sudo refused"), "{err}");
        assert_eq!(prompt.prompts().len(), 1);
        assert_eq!(t.inner.calls().len(), 6);
    }

    #[tokio::test]
    async fn admin_provision_checksum_mismatch_is_reported() {
        let t = scripted(vec![vec![
            ChannelEvent::Stderr(
                b"skate: checksum mismatch for skatelet, aborting before install\n".to_vec(),
            ),
            ChannelEvent::Exit(3),
        ]]);
        let session = ScriptedPrompt::new(&[PASSWORD]).session();
        let err = admin_provision(session.cluster("c"), &t, "n1", Some(b"bin"), b"spec")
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
        let t = scripted(vec![vec![
            ChannelEvent::Stderr(b"Error: invalid node spec\n".to_vec()),
            ChannelEvent::Exit(1),
        ]]);
        let session = ScriptedPrompt::new(&[PASSWORD]).session();
        let err = admin_provision(session.cluster("c"), &t, "n1", Some(b"bin"), b"spec")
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
        let err = admin_stage(&t, Some(b"bin"), b"spec").await.unwrap_err();
        assert!(err.to_string().contains("unsafe path"));
        assert_eq!(t.calls().len(), 1);
    }

    #[tokio::test]
    async fn admin_apply_sends_password_line_then_payload() {
        let t = Recording::with(vec![ok(""), ok("applied\n")]);
        let session = ScriptedPrompt::new(&[PASSWORD]).session();
        let out = admin_apply(session.cluster("c"), &t, "n1", MANIFEST)
            .await
            .unwrap();
        assert_eq!(out.0, "applied");

        let calls = t.inner.calls();
        assert_eq!(calls.len(), 2);
        // the password is checked first, without a payload
        assert_eq!(
            calls[0].command,
            sudo_command(VERIFY_COMMAND, false).unwrap()
        );
        assert_eq!(calls[0].stdin, no_payload(PASSWORD));
        // then the apply: password line first, then the marker and the manifest
        assert_eq!(
            calls[1].command,
            sudo_command(ADMIN_APPLY_COMMAND, true).unwrap()
        );
        assert_eq!(
            t.writes(1),
            vec![
                line(PASSWORD),
                format!("{PAYLOAD_MARKER}\n{MANIFEST}").into_bytes()
            ]
        );
        assert!(calls[1].stdin_closed);
        assert_password_only_first_on_stdin(&t, PASSWORD);
    }

    #[tokio::test]
    async fn admin_remove_sends_password_line_then_payload() {
        let t = Recording::with(vec![ok(""), ok("")]);
        let session = ScriptedPrompt::new(&[PASSWORD]).session();
        admin_remove_by_manifest(session.cluster("c"), &t, "n1", MANIFEST)
            .await
            .unwrap();
        let calls = t.inner.calls();
        assert_eq!(
            calls[1].command,
            sudo_command(ADMIN_DELETE_COMMAND, true).unwrap()
        );
        assert_eq!(
            calls[1].stdin,
            format!("{PASSWORD}\n{PAYLOAD_MARKER}\n{MANIFEST}").as_bytes()
        );
        assert_password_only_first_on_stdin(&t, PASSWORD);
    }

    #[tokio::test]
    async fn admin_apply_nonzero_exit_is_an_error() {
        let t = Recording::with(vec![
            ok(""),
            vec![
                ChannelEvent::Stderr(b"boom\n".to_vec()),
                ChannelEvent::Exit(2),
            ],
        ]);
        let session = ScriptedPrompt::new(&[PASSWORD]).session();
        let err = admin_apply(session.cluster("c"), &t, "n1", MANIFEST)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "failed to apply resource: exit code 2, boom"
        );
    }

    #[tokio::test]
    async fn nopasswd_sudo_is_refused_without_running_the_command() {
        let t = Recording::with(vec![
            ok(""),
            vec![
                ChannelEvent::Stderr(format!("{STDIN_GUARD_MESSAGE} (...); refusing\n").into()),
                ChannelEvent::Exit(STDIN_GUARD_EXIT),
            ],
        ]);
        let session = ScriptedPrompt::new(&[PASSWORD]).session();
        let err = admin_apply(session.cluster("c"), &t, "n1", MANIFEST)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("NOPASSWD"), "{err}");
    }

    #[tokio::test]
    async fn one_prompt_per_command_across_nodes_and_calls() {
        let prompt = ScriptedPrompt::new(&[PASSWORD]);
        let session = prompt.session();
        let admin = session.cluster("c");
        let nodes: Vec<_> = (0..3)
            .map(|_| {
                Recording::with(vec![
                    ok("{}"),        // system info
                    ok(""),          // password check before the first payload
                    ok("applied\n"), // apply
                    ok(""),          // delete
                    ok("applied\n"), // apply
                ])
            })
            .collect();
        for (i, t) in nodes.iter().enumerate() {
            let name = format!("n{i}");
            admin_system_info_with_secrets(admin, t, &name)
                .await
                .unwrap();
            admin_apply(admin, t, &name, MANIFEST).await.unwrap();
            admin_remove_by_manifest(admin, t, &name, MANIFEST)
                .await
                .unwrap();
            admin_apply(admin, t, &name, MANIFEST).await.unwrap();
        }
        assert_eq!(prompt.prompts().len(), 1);
        assert_eq!(
            prompt.prompts()[0],
            "sudo password for the admin user on cluster c"
        );
        for t in &nodes {
            let calls = t.inner.calls();
            // system info already proved the password, so no separate check
            assert_eq!(calls.len(), 4);
            assert_eq!(
                calls[0].command,
                sudo_command(ADMIN_INFO_WITH_SECRETS_COMMAND, false).unwrap()
            );
            assert_password_only_first_on_stdin(t, PASSWORD);
        }

        // a different cluster in the same session has its own password
        let t = Recording::with(vec![ok("{}")]);
        let prompt2 = ScriptedPrompt::new(&[PASSWORD]);
        let session2 = prompt2.session();
        admin_system_info_with_secrets(session2.cluster("c"), &t, "n0")
            .await
            .unwrap();
        let t = Recording::with(vec![ok("{}")]);
        assert!(
            admin_system_info_with_secrets(session2.cluster("other"), &t, "n0")
                .await
                .is_err(),
            "prompted again for a second cluster, and the script had no answer"
        );
        assert_eq!(prompt2.prompts().len(), 2);
        assert!(prompt2.prompts()[1].contains("cluster other"));
    }

    #[tokio::test]
    async fn wrong_password_on_one_node_is_reported_and_reprompted() {
        let prompt = ScriptedPrompt::new(&["bad-pw", PASSWORD]);
        let session = prompt.session();
        let admin = session.cluster("c");
        let n1 = Recording::with(vec![sudo_rejects_password(), ok("{}")]);
        let n2 = Recording::with(vec![ok("{}")]);
        admin_system_info_with_secrets(admin, &n1, "n1")
            .await
            .unwrap();
        admin_system_info_with_secrets(admin, &n2, "n2")
            .await
            .unwrap();

        let prompts = prompt.prompts();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].starts_with("sudo rejected the password on n1."));
        let n1_calls = n1.inner.calls();
        assert_eq!(n1_calls.len(), 2);
        assert_eq!(n1_calls[0].stdin, no_payload("bad-pw"));
        assert_eq!(n1_calls[1].stdin, no_payload(PASSWORD));
        // n2 reuses the corrected password without asking
        assert_eq!(n2.inner.calls()[0].stdin, no_payload(PASSWORD));
    }

    #[test]
    fn stdin_password_is_the_first_line_of_the_reader() {
        let mut r = std::io::Cursor::new(format!("{PASSWORD}\n{MANIFEST}").into_bytes());
        let pw = read_password_line(&mut r).unwrap();
        assert_eq!(pw.as_str(), PASSWORD);
        // the rest is left for the command
        let mut rest = String::new();
        r.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, MANIFEST);

        for (input, want) in [
            ("pw\r\n", "pw"),
            ("pw", "pw"),
            ("\n", ""),
            ("pw\nsecond\n", "pw"),
        ] {
            let pw = read_password_line(input.as_bytes()).unwrap();
            assert_eq!(pw.as_str(), want, "{input:?}");
        }
        let err = read_password_line(&b""[..]).unwrap_err().to_string();
        assert!(err.contains("no sudo password on stdin"), "{err}");
        let long = "x".repeat(MAX_STDIN_PASSWORD_LEN + 1);
        assert!(read_password_line(long.as_bytes()).is_err());
        assert!(read_password_line(&b"\xff\xfe\n"[..]).is_err());
    }

    #[tokio::test]
    async fn supplied_password_is_sent_on_stdin_without_prompting() {
        let pw = read_password_line(format!("{PASSWORD}\n").as_bytes()).unwrap();
        let session = AdminSession::with_password(Some(pw));
        assert!(!session.reprompts());
        let t = Recording::with(vec![ok(""), ok("applied\n")]);
        admin_apply(session.cluster("c"), &t, "n1", MANIFEST)
            .await
            .unwrap();
        assert_password_only_first_on_stdin(&t, PASSWORD);
    }

    #[tokio::test]
    async fn supplied_password_rejected_by_sudo_fails_without_retrying() {
        let session = AdminSession::with_password(Some(Zeroizing::new("bad-pw".to_string())));
        let t = scripted(vec![sudo_rejects_password()]);
        let err = admin_provision(session.cluster("c"), &t, "n1", Some(b"bin"), b"spec")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("n1: sudo rejected the password given with --sudo-password-stdin"),
            "{err}"
        );
        assert!(err.contains("nothing on the node was changed"), "{err}");
        assert!(!err.contains("bad-pw"), "{err}");
        let calls = t.inner.calls();
        // one elevation, then the unstage: no second attempt
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.command.starts_with("sudo"))
                .count(),
            1
        );
        assert_eq!(calls.len(), 6);
        assert_eq!(calls[5].command, format!("rm -rf -- {STAGE_DIR}"));
    }

    #[test]
    fn without_a_supplied_password_the_session_prompts_interactively() {
        let session = AdminSession::with_password(None);
        assert!(session.reprompts());
        assert!(AdminSession::interactive().reprompts());
        // and the scripted (interactive-style) prompt is asked again after a rejection,
        // see `admin_provision_wrong_password_is_reported_and_reprompted`
        assert!(ScriptedPrompt::new(&[]).session().reprompts());
    }

    #[tokio::test]
    async fn wrong_password_is_caught_before_a_payload_is_sent() {
        let prompt = ScriptedPrompt::new(&["bad-pw", PASSWORD]);
        let session = prompt.session();
        let t = Recording::with(vec![sudo_rejects_password(), ok(""), ok("applied\n")]);
        admin_apply(session.cluster("c"), &t, "n1", MANIFEST)
            .await
            .unwrap();
        let calls = t.inner.calls();
        assert_eq!(calls.len(), 3);
        // the wrong password only went with the payload-less check, so sudo never
        // read manifest lines as further password attempts
        assert_eq!(calls[0].stdin, no_payload("bad-pw"));
        assert_eq!(calls[1].stdin, no_payload(PASSWORD));
        for c in &calls {
            if count(&c.stdin, MANIFEST) > 0 {
                assert!(c.stdin.starts_with(&line(PASSWORD)));
            }
        }
    }
}
