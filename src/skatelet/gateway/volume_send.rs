//! The gateway's `volume-send` operation: the source side of a volume move (openspec
//! change `add-movable-storage-class`, design D2, D5).
//!
//! It exports volumes of PVCs that live on this node, compresses them, and streams them
//! over one SSH connection to the target node's deploy user, where the target's gateway
//! runs `volume-import`. The data goes node to node; the client is involved only in the
//! login: the target's public-key challenge is relayed to the client as one
//! [`SignRequest`] event on this session, and the client's [`SignReply`] frame is read
//! from this session's input. The deploy private key never reaches this node.
use super::volume_import::this_node_name;
use super::{GatewayConfig, GatewayDeps};
use crate::gateway_session::{ChunkSource, ExecTransport, GatewayOutput, GatewaySession};
use crate::skatelet::database::resource::{ResourceType, get_resource};
use crate::skatelet::gateway_io::{FrameSink, Stream};
use crate::skatelet::protocol::{
    self, Request, Response, SIGN_REQUEST_EVENT, SendTarget, SendVolume, SignReply, SignRequest,
    VOLUME_SENT_EVENT, VOLUME_SIZE_EVENT,
};
use crate::storage::{Compression, parse_volume_name, pvc_home_node};
use crate::validation::{dns1123_label, dns1123_subdomain};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use k8s_openapi::api::core::v1::PersistentVolumeClaim;
use russh::keys::{HashAlg, PublicKey};
use russh::{CryptoVec, Signer};
use std::io::Read;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{mpsc, oneshot};

/// Most volumes one request sends: one per PVC a pod mounts.
const MAX_VOLUMES: usize = 16;
/// Most public keys one request offers.
pub(super) const MAX_KEYS: usize = 16;
/// Limit on reaching the target's SSH port and finishing the key exchange.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct VolumeSend {
    pub namespace: String,
    pub volumes: Vec<SendVolume>,
    pub compression: Compression,
    pub target: SendTarget,
    pub keys: Vec<PublicKey>,
    pub check_only: bool,
}

impl VolumeSend {
    /// Validates a request: names, volumes that belong to their PVCs, a known
    /// compression, a plain host name and user, parseable keys.
    pub(crate) fn prepare(
        namespace: String,
        volumes: Vec<SendVolume>,
        compression: &str,
        target: SendTarget,
        keys: Vec<String>,
        check_only: bool,
    ) -> Result<VolumeSend, String> {
        dns1123_label("namespace", &namespace).map_err(|e| e.to_string())?;
        if volumes.is_empty() || volumes.len() > MAX_VOLUMES {
            return Err(format!(
                "a volume send needs 1 to {} volumes, got {}",
                MAX_VOLUMES,
                volumes.len()
            ));
        }
        for v in &volumes {
            dns1123_subdomain("claim", &v.claim).map_err(|e| e.to_string())?;
            match parse_volume_name(&v.volume) {
                Some((ns, c, _)) if ns == namespace && c == v.claim => {}
                _ => {
                    return Err(format!(
                        "volume {:?} is not a volume of PersistentVolumeClaim {}/{}",
                        v.volume, namespace, v.claim
                    ));
                }
            }
        }
        let compression = match compression {
            "zstd" => Compression::Zstd,
            "none" => Compression::None,
            other => return Err(format!("unsupported compression {:?}", other)),
        };
        dns1123_subdomain("target node", &target.node).map_err(|e| e.to_string())?;
        if !valid_host(&target.host) {
            return Err(format!("invalid target host {:?}", target.host));
        }
        if target.port == 0 {
            return Err("invalid target port 0".to_string());
        }
        if !valid_user(&target.user) {
            return Err(format!("invalid target user {:?}", target.user));
        }
        if let Some(line) = &target.host_key {
            crate::host_key::parse(line)?;
        }
        if !check_only && (keys.is_empty() || keys.len() > MAX_KEYS) {
            return Err(format!(
                "a volume send needs 1 to {} public keys, got {}",
                MAX_KEYS,
                keys.len()
            ));
        }
        let keys = keys
            .iter()
            .map(|k| {
                PublicKey::from_openssh(k.trim()).map_err(|e| format!("invalid public key: {}", e))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(VolumeSend {
            namespace,
            volumes,
            compression,
            target,
            keys,
            check_only,
        })
    }

    pub(crate) fn targets(&self) -> Vec<String> {
        let mut targets = vec![];
        for v in &self.volumes {
            targets.push(format!(
                "persistentvolumeclaim/{}/{}",
                self.namespace, v.claim
            ));
            targets.push(format!("volume/{}", v.volume));
        }
        targets.push(format!("node/{}", self.target.node));
        targets
    }

    pub(crate) async fn run<D: GatewayDeps>(
        self,
        deps: &D,
        config: &GatewayConfig,
        input: &mut dyn Read,
        sink: &FrameSink,
    ) -> Result<(), String> {
        let node = this_node_name(config)?;
        if node == self.target.node {
            return Err(format!("node {} can't send volumes to itself", node));
        }
        for v in &self.volumes {
            self.check_home(deps, &node, &v.claim).await?;
        }
        let place = format!(
            "node {} at {}:{}",
            self.target.node, self.target.host, self.target.port
        );
        if self.check_only {
            config
                .connector
                .probe(&self.target)
                .await
                .map_err(|e| format!("node {} can't reach {}: {}", node, place, e))?;
            let volumes: Vec<&str> = self.volumes.iter().map(|v| v.volume.as_str()).collect();
            match volumes_size(&config.podman, &volumes) {
                Ok(size) => {
                    let _ = sink.send(&Response::Event {
                        data: serde_json::json!({ VOLUME_SIZE_EVENT: size }),
                    });
                }
                Err(e) => {
                    let _ = sink.output(
                        Stream::Stderr,
                        format!("couldn't measure the volumes' size: {}\n", e),
                    );
                }
            }
            return Ok(());
        }
        for v in &self.volumes {
            podman_volume_exists(&config.podman, &v.volume)?;
        }

        let transport = login(config, &self.target, &self.keys, input, sink)
            .await
            .map_err(|e| format!("node {} can't log in to {}: {}", node, place, e))?;

        let mut sent = 0u64;
        for v in &self.volumes {
            let mut source = ExportSource::spawn(config, &v.volume, &self.compression)?;
            let target = self.target.node.clone();
            let mut on_output = |out: GatewayOutput| {
                let (stream, data) = match out {
                    GatewayOutput::Stdout(s) => (Stream::Stdout, s),
                    GatewayOutput::Stderr(s) => (Stream::Stderr, s),
                    GatewayOutput::Event(_) => return,
                };
                let _ = sink.output(stream, format!("{}: {}", target, data));
            };
            GatewaySession::new(transport.as_ref(), &self.target.user)
                .run_with_body(
                    Request::VolumeImport {
                        namespace: self.namespace.clone(),
                        claim: v.claim.clone(),
                        volume: v.volume.clone(),
                        compression: self.compression.to_string(),
                    },
                    &mut source,
                    &mut on_output,
                )
                .await
                .map_err(|e| {
                    format!(
                        "sending volume {} to node {} failed: {}",
                        v.volume, self.target.node, e
                    )
                })?;
            sent += source.bytes;
        }
        let _ = sink.send(&Response::Event {
            data: serde_json::json!({ VOLUME_SENT_EVENT: sent }),
        });
        let _ = sink.output(
            Stream::Stdout,
            format!(
                "sent {} volume(s), {} bytes, to node {}\n",
                self.volumes.len(),
                sent,
                self.target.node
            ),
        );
        Ok(())
    }

    /// Fails unless PVC `claim`'s record on this node names this node as its home.
    async fn check_home<D: GatewayDeps>(
        &self,
        deps: &D,
        node: &str,
        claim: &str,
    ) -> Result<(), String> {
        let pvc_name = format!("PersistentVolumeClaim {}/{}", self.namespace, claim);
        let record = get_resource(
            &deps.get_db(),
            &ResourceType::PersistentVolumeClaim,
            claim,
            &self.namespace,
        )
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{} has no record on node {}", pvc_name, node))?;
        let pvc: PersistentVolumeClaim = serde_json::from_value(record.manifest)
            .map_err(|e| format!("{} record is invalid: {}", pvc_name, e))?;
        match pvc_home_node(&pvc) {
            Some(home) if home == node => Ok(()),
            Some(home) => Err(format!(
                "{} lives on node {}, not on node {}",
                pvc_name, home, node
            )),
            None => Err(format!("{} has no home node", pvc_name)),
        }
    }
}

/// Connects to `target` and logs in, relaying the one signature the login needs to the
/// client over this session.
pub(super) async fn login(
    config: &GatewayConfig,
    target: &SendTarget,
    keys: &[PublicKey],
    input: &mut dyn Read,
    sink: &FrameSink,
) -> Result<Box<dyn ExecTransport>, String> {
    let (tx, mut rx) = mpsc::channel::<SignJob>(1);
    let signer = RelaySigner {
        tx,
        target: target.node.clone(),
    };
    let connect = config.connector.connect(target, keys, signer);
    tokio::pin!(connect);
    let mut signed = false;
    loop {
        tokio::select! {
            result = &mut connect => return result,
            Some(job) = rx.recv() => {
                let reply = if signed {
                    Err("the target asked for a second signature; one login gets one".to_string())
                } else {
                    signed = true;
                    relay_sign(job.request, input, sink)
                };
                let _ = job.reply.send(reply);
            }
        }
    }
}

/// Sends `request` to the client and reads its reply: the SSH signature blob.
fn relay_sign(
    request: SignRequest,
    input: &mut dyn Read,
    sink: &FrameSink,
) -> Result<Vec<u8>, String> {
    sink.send(&Response::Event {
        data: serde_json::json!({ SIGN_REQUEST_EVENT: request }),
    })
    .map_err(|e| format!("sending the sign request to the client failed: {}", e))?;
    let reply: SignReply = protocol::read_frame(&mut &mut *input).map_err(|e| match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
            "the client didn't answer the sign request in time".to_string()
        }
        _ => format!("reading the client's signature failed: {}", e),
    })?;
    match (reply.signature, reply.error) {
        (Some(sig), None) => BASE64
            .decode(sig)
            .map_err(|e| format!("the client's signature is invalid: {}", e)),
        (_, Some(e)) => Err(format!("the client refused to sign: {}", e)),
        (None, None) => Err("the client sent no signature".to_string()),
    }
}

/// A host name or address: letters, digits, `.`, `-`, `:` (IPv6), not starting with `-`.
pub(super) fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with('-')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
}

pub(super) fn valid_user(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= 253
        && !user.starts_with('-')
        && user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn podman_volume_exists(podman: &str, volume: &str) -> Result<(), String> {
    let status = crate::exec::command(podman)
        .args(["volume", "exists", volume])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("failed to run {}: {}", podman, e))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("volume {} doesn't exist on this node", volume))
    }
}

/// The total size on disk, in bytes, of `volumes`: `du` of each volume's mountpoint
/// from `podman volume inspect`.
fn volumes_size(podman: &str, volumes: &[&str]) -> Result<u64, String> {
    let run = |program: &str, args: &[&str]| -> Result<String, String> {
        let out = crate::exec::command(program)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("failed to run {}: {}", program, e))?;
        if !out.status.success() {
            return Err(format!(
                "{} {} exited with {}: {}",
                program,
                args.first().copied().unwrap_or_default(),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let inspect_args: Vec<&str> = ["volume", "inspect", "--format", "{{.Mountpoint}}"]
        .into_iter()
        .chain(volumes.iter().copied())
        .collect();
    let inspected = run(podman, &inspect_args)?;
    let mountpoints: Vec<&str> = inspected
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if mountpoints.len() != volumes.len() {
        return Err(format!(
            "podman reported {} mountpoint(s) for {} volume(s)",
            mountpoints.len(),
            volumes.len()
        ));
    }
    let du_args: Vec<&str> = ["-sk", "--"]
        .into_iter()
        .chain(mountpoints.iter().copied())
        .collect();
    parse_du_kib(&run("du", &du_args)?).map(|kib| kib.saturating_mul(1024))
}

/// Sums the sizes in `du -sk` output: one `<KiB>\t<path>` line per path.
pub(super) fn parse_du_kib(out: &str) -> Result<u64, String> {
    out.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            l.split_whitespace()
                .next()
                .and_then(|n| n.parse::<u64>().ok())
                .ok_or_else(|| format!("unexpected du output: {:?}", l))
        })
        .sum()
}

/// One sign request waiting for the client's answer.
pub(crate) struct SignJob {
    pub request: SignRequest,
    pub reply: oneshot::Sender<Result<Vec<u8>, String>>,
}

/// A russh [`Signer`] that hands the data to sign to the gateway session, which relays
/// it to the client. Appends the returned signature blob as russh's agent signer does.
pub(crate) struct RelaySigner {
    pub tx: mpsc::Sender<SignJob>,
    /// The node being logged in to, named in the request so the client can refuse
    /// requests for anything but the move it runs.
    pub target: String,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RelaySignError {
    #[error(transparent)]
    Send(#[from] russh::SendError),
    #[error("{0}")]
    Refused(String),
}

impl Signer for RelaySigner {
    type Error = RelaySignError;

    #[allow(clippy::manual_async_fn)]
    fn auth_publickey_sign(
        &mut self,
        key: &PublicKey,
        hash_alg: Option<HashAlg>,
        mut to_sign: CryptoVec,
    ) -> impl Future<Output = Result<CryptoVec, Self::Error>> + Send {
        let request = key.to_openssh().map(|key| SignRequest {
            target: self.target.clone(),
            key,
            hash_alg: hash_alg.map(|h| h.as_str().to_string()),
            data: BASE64.encode(&to_sign[..]),
        });
        let tx = self.tx.clone();
        async move {
            let request = request.map_err(|e| RelaySignError::Refused(e.to_string()))?;
            let (reply, answer) = oneshot::channel();
            tx.send(SignJob { request, reply })
                .await
                .map_err(|_| RelaySignError::Refused("the sign relay has closed".into()))?;
            let sig = answer
                .await
                .map_err(|_| RelaySignError::Refused("the sign relay has closed".into()))?
                .map_err(RelaySignError::Refused)?;
            to_sign.extend(&(sig.len() as u32).to_be_bytes());
            to_sign.extend(&sig);
            Ok(to_sign)
        }
    }
}

/// How a volume send reaches the target: real SSH, or a mock in tests.
#[async_trait]
pub(crate) trait TargetConnector: Send + Sync {
    /// Checks the target's SSH port answers and completes a key exchange.
    async fn probe(&self, target: &SendTarget) -> Result<(), String>;
    /// Connects and logs in as `target.user` with one of `keys`, signing with `signer`.
    async fn connect(
        &self,
        target: &SendTarget,
        keys: &[PublicKey],
        signer: RelaySigner,
    ) -> Result<Box<dyn ExecTransport>, String>;
}

/// Connects with russh.
///
/// The target must present its pinned host key when the CLI sent one (openspec change
/// `pin-node-host-keys`); a target with none pinned is accepted, as the CLI accepts it.
pub(crate) struct RusshConnector;

/// Checks the target's host key against the pinned one, noting the key it saw.
struct PinnedHostKey {
    pinned: Option<PublicKey>,
    refused: Arc<std::sync::Mutex<Option<String>>>,
}

impl russh::client::Handler for PinnedHostKey {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKey) -> Result<bool, Self::Error> {
        match &self.pinned {
            None => Ok(true),
            Some(pinned) if crate::host_key::matches(pinned, key) => Ok(true),
            Some(_) => {
                *self.refused.lock().unwrap() = Some(crate::host_key::fingerprint(key));
                Ok(false)
            }
        }
    }
}

impl RusshConnector {
    async fn handshake(
        target: &SendTarget,
    ) -> Result<russh::client::Handle<PinnedHostKey>, String> {
        let config = Arc::new(russh::client::Config {
            inactivity_timeout: Some(Duration::from_secs(120)),
            keepalive_interval: Some(Duration::from_secs(15)),
            ..Default::default()
        });
        let pinned = target
            .host_key
            .as_deref()
            .map(crate::host_key::parse)
            .transpose()?;
        let refused = Arc::new(std::sync::Mutex::new(None));
        let handler = PinnedHostKey {
            pinned,
            refused: refused.clone(),
        };
        let result = tokio::time::timeout(
            CONNECT_TIMEOUT,
            russh::client::connect(config, (target.host.as_str(), target.port), handler),
        )
        .await
        .map_err(|_| format!("no answer within {}s", CONNECT_TIMEOUT.as_secs()))?;
        if let Some(presented) = refused.lock().unwrap().take() {
            return Err(crate::host_key::changed_message(
                &target.node,
                target.host_key.as_deref().unwrap_or_default(),
                &presented,
            ));
        }
        result.map_err(|e| e.to_string())
    }
}

#[async_trait]
impl TargetConnector for RusshConnector {
    async fn probe(&self, target: &SendTarget) -> Result<(), String> {
        let handle = Self::handshake(target).await?;
        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await;
        Ok(())
    }

    async fn connect(
        &self,
        target: &SendTarget,
        keys: &[PublicKey],
        mut signer: RelaySigner,
    ) -> Result<Box<dyn ExecTransport>, String> {
        let mut handle = Self::handshake(target).await?;
        for key in keys {
            let hash_alg = if matches!(key.algorithm(), russh::keys::Algorithm::Rsa { .. }) {
                handle
                    .best_supported_rsa_hash()
                    .await
                    .ok()
                    .flatten()
                    .flatten()
            } else {
                None
            };
            // russh probes the key first and asks for a signature only if the target
            // accepts it
            match handle
                .authenticate_publickey_with(&target.user, key.clone(), hash_alg, &mut signer)
                .await
            {
                Ok(r) if r.success() => return Ok(Box::new(RusshTransport { handle })),
                Ok(_) => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        Err(format!(
            "user {} accepts none of the {} deploy key(s) offered",
            target.user,
            keys.len()
        ))
    }
}

struct RusshTransport {
    handle: russh::client::Handle<PinnedHostKey>,
}

#[async_trait]
impl ExecTransport for RusshTransport {
    async fn open_exec(
        &self,
        command: &str,
    ) -> anyhow::Result<Box<dyn crate::gateway_session::ExecChannel>> {
        let ch = self.handle.channel_open_session().await?;
        ch.exec(true, command).await?;
        Ok(Box::new(crate::node_client::SshExecChannel::new(ch)))
    }
}

/// `podman volume export`, piped through the compressor, read chunk by chunk. The
/// stream counts as complete only once every process exited successfully, so a failed
/// export never sends the end chunk and the target discards what it got.
struct ExportSource {
    children: Vec<(String, tokio::process::Child)>,
    stderr: Vec<tokio::task::JoinHandle<String>>,
    out: Box<dyn AsyncRead + Unpin + Send>,
    /// Bytes read so far, as sent.
    bytes: u64,
}

const READ_SIZE: usize = 256 * 1024;

impl ExportSource {
    fn spawn(
        config: &GatewayConfig,
        volume: &str,
        compression: &Compression,
    ) -> Result<ExportSource, String> {
        let spawn_err = |p: &str, e: std::io::Error| format!("failed to run {}: {}", p, e);
        let mut children = vec![];
        let mut stderr = vec![];
        let mut keep_stderr = |child: &mut tokio::process::Child| {
            if let Some(mut err) = child.stderr.take() {
                stderr.push(tokio::spawn(async move {
                    let mut s = String::new();
                    let _ = err.read_to_string(&mut s).await;
                    s
                }));
            }
        };
        let mut export = tokio::process::Command::from(crate::exec::command(&config.podman));
        export
            .args(["volume", "export", volume])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut export = export.spawn().map_err(|e| spawn_err(&config.podman, e))?;
        keep_stderr(&mut export);
        let exported = export
            .stdout
            .take()
            .ok_or_else(|| format!("{} has no output", config.podman))?;
        children.push((format!("{} volume export", config.podman), export));
        let out: Box<dyn AsyncRead + Unpin + Send> = match compression {
            Compression::Zstd => {
                let exported: Stdio = exported
                    .try_into()
                    .map_err(|e| format!("piping the export failed: {}", e))?;
                let mut zstd = tokio::process::Command::from(crate::exec::command(&config.zstd));
                zstd.args(["--compress", "--stdout", "--quiet"])
                    .stdin(exported)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                let mut zstd = zstd.spawn().map_err(|e| spawn_err(&config.zstd, e))?;
                keep_stderr(&mut zstd);
                let compressed = zstd
                    .stdout
                    .take()
                    .ok_or_else(|| format!("{} has no output", config.zstd))?;
                children.push((config.zstd.clone(), zstd));
                Box::new(compressed)
            }
            Compression::None => Box::new(exported),
        };
        Ok(ExportSource {
            children,
            stderr,
            out,
            bytes: 0,
        })
    }

    async fn finish(&mut self) -> anyhow::Result<()> {
        let mut failures = vec![];
        for (program, child) in self.children.iter_mut() {
            match child.wait().await {
                Ok(status) if status.success() => {}
                Ok(status) => failures.push(format!("{} exited with {}", program, status)),
                Err(e) => failures.push(format!("failed to wait for {}: {}", program, e)),
            }
        }
        let mut stderr = vec![];
        for h in self.stderr.drain(..) {
            if let Ok(s) = h.await
                && !s.trim().is_empty()
            {
                stderr.push(s.trim().to_string());
            }
        }
        if !failures.is_empty() {
            let mut e = failures.join("; ");
            if !stderr.is_empty() {
                e = format!("{}: {}", e, stderr.join("; "));
            }
            anyhow::bail!(e);
        }
        Ok(())
    }
}

#[async_trait]
impl ChunkSource for ExportSource {
    async fn next_chunk(&mut self, buf: &mut Vec<u8>) -> anyhow::Result<bool> {
        buf.resize(READ_SIZE.min(protocol::MAX_CHUNK), 0);
        let n = self.out.read(buf).await?;
        buf.truncate(n);
        if n == 0 {
            self.finish().await?;
            return Ok(false);
        }
        self.bytes += n as u64;
        Ok(true)
    }
}

#[cfg(test)]
mod host_key_tests {
    use super::*;
    use russh::keys::PrivateKey;

    /// Accepts any public key login, counting every login attempt.
    #[derive(Clone, Default)]
    struct Server {
        logins: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Server {
        fn attempted(&self) {
            self.logins
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    impl russh::server::Handler for Server {
        type Error = russh::Error;

        async fn auth_none(&mut self, _: &str) -> Result<russh::server::Auth, Self::Error> {
            self.attempted();
            Ok(russh::server::Auth::reject())
        }

        async fn auth_publickey_offered(
            &mut self,
            _: &str,
            _: &russh::keys::PublicKey,
        ) -> Result<russh::server::Auth, Self::Error> {
            self.attempted();
            Ok(russh::server::Auth::Accept)
        }

        async fn auth_publickey(
            &mut self,
            _: &str,
            _: &russh::keys::PublicKey,
        ) -> Result<russh::server::Auth, Self::Error> {
            self.attempted();
            Ok(russh::server::Auth::Accept)
        }
    }

    /// An SSH server on localhost presenting the host key made from `seed`. Returns its
    /// port.
    async fn ssh_server(seed: u8) -> u16 {
        ssh_server_counting(seed).await.0
    }

    /// [`ssh_server`], also returning the count of login attempts it has seen.
    async fn ssh_server_counting(seed: u8) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        let handler = Server::default();
        let logins = handler.logins.clone();
        let key: PrivateKey =
            russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[seed; 32]).into();
        let config = Arc::new(russh::server::Config {
            keys: vec![key],
            ..Default::default()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let config = config.clone();
                let handler = handler.clone();
                tokio::spawn(async move {
                    if let Ok(session) = russh::server::run_stream(config, stream, handler).await {
                        let _ = session.await;
                    }
                });
            }
        });
        (port, logins)
    }

    fn target(port: u16, pinned: Option<u8>) -> SendTarget {
        SendTarget {
            node: "slim".into(),
            host: "127.0.0.1".into(),
            port,
            user: "skate-deploy".into(),
            host_key: pinned.map(|s| crate::host_key::encode(&crate::host_key::test_key(s))),
        }
    }

    #[tokio::test]
    async fn fetch_reads_the_key_the_server_presents() {
        let port = ssh_server(7).await;
        let key = crate::host_key::fetch("127.0.0.1", port).await.unwrap();
        assert!(crate::host_key::matches(
            &crate::host_key::test_key(7),
            &key
        ));
    }

    #[tokio::test]
    async fn a_target_presenting_its_pinned_key_is_accepted() {
        let port = ssh_server(7).await;
        RusshConnector.probe(&target(port, Some(7))).await.unwrap();
    }

    #[tokio::test]
    async fn a_target_with_no_pinned_key_is_accepted() {
        let port = ssh_server(7).await;
        RusshConnector.probe(&target(port, None)).await.unwrap();
    }

    #[tokio::test]
    async fn a_target_presenting_another_key_is_refused() {
        let port = ssh_server(7).await;
        let err = RusshConnector
            .probe(&target(port, Some(8)))
            .await
            .unwrap_err();
        assert!(err.contains("has changed"), "{err}");
        assert!(
            err.contains(&crate::host_key::fingerprint(&crate::host_key::test_key(7))),
            "{err}"
        );
    }

    /// The CLI's own connections: a matching pinned key logs in; a pinned key that differs
    /// is refused before any login attempt, naming both keys.
    #[tokio::test]
    async fn the_cli_refuses_a_node_presenting_another_key() {
        use crate::node_client::NodeClient;
        use std::sync::atomic::Ordering;
        let (port, logins) = ssh_server_counting(7).await;
        // A login key the server accepts, so only the host key check can refuse.
        let client: PrivateKey =
            russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[42; 32]).into();
        let key_file = std::env::temp_dir().join(format!(
            "skate-test-login-key-{}-{}",
            std::process::id(),
            port
        ));
        std::fs::write(
            &key_file,
            client
                .to_openssh(russh::keys::ssh_key::LineEnding::LF)
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
        let node = |pinned: u8| crate::config::Node {
            name: "slim".into(),
            host: "127.0.0.1".into(),
            port: Some(port),
            user: Some("skate-deploy".into()),
            key: Some(key_file.to_string_lossy().into_owned()),
            host_key: Some(crate::host_key::encode(&crate::host_key::test_key(pinned))),
            ..Default::default()
        };

        let connected = crate::node_client::RealSsh::connect(&node(7)).await;
        assert!(connected.is_ok(), "{:?}", connected.err().map(|e| e.error));
        assert!(
            logins.load(Ordering::SeqCst) > 0,
            "the pinned key should log in"
        );

        logins.store(0, Ordering::SeqCst);
        let err = crate::node_client::RealSsh::connect(&node(8))
            .await
            .err()
            .unwrap();
        let _ = std::fs::remove_file(&key_file);
        assert!(err.error.contains("has changed"), "{}", err.error);
        assert!(
            err.error
                .contains(&crate::host_key::fingerprint(&crate::host_key::test_key(7))),
            "{}",
            err.error
        );
        assert_eq!(
            logins.load(Ordering::SeqCst),
            0,
            "no login may be attempted against a node presenting another key"
        );
    }
}
