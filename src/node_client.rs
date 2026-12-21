use crate::admin_session::ClusterAdmin;
use crate::config::{Cluster, Node};
use crate::gateway_session::{
    ChannelEvent, Collected, ExecChannel, ExecTransport, GatewayPool, GatewaySession, LeaseOutcome,
    NODE_CONCURRENCY, PtySize, SignAnswer, WriteStep,
};
use crate::github;
use crate::skate::{Distribution, Platform};
use crate::skatelet::SystemInfo;
use crate::skatelet::VAR_PATH;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::{HOST_FACTS_EVENT, HostFacts, InfoScope, Request};
use crate::skatelet::routes::{ROUTES_STATUS_FILE, RoutesReport};
use crate::skatelet::system::NodeDetails;
use crate::state::state::{NodeState, NodeStatus};
use anyhow::anyhow;
use async_ssh2_tokio::client::Client;
use async_ssh2_tokio::{AuthMethod, ServerCheckMethod};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose;
use colored::Colorize;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use itertools::Itertools;
use russh::{ChannelMsg, CryptoVec};
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::fmt;
use std::fmt::{Debug, Formatter};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::mpsc;

/// Operations on one node.
///
/// Deploy-path operations (`apply_resource`, `remove_resource*`,
/// `get_node_system_info(Redacted)`) go through the skatelet gateway protocol (see
/// `gateway_session`). The admin operations (`admin_provision`, the `*_admin` methods and
/// `get_node_system_info(Include)`) run on the admin connection and elevate through an
/// `admin_session::ClusterAdmin`, which holds the sudo password for the command.
/// `get_node_bootstrap_info` and the raw `execute*` calls run without sudo.
#[async_trait]
pub trait NodeClient: Send + Sync {
    /// The dedicated request also detects peers predating Namespace support.
    async fn namespace_inventory(
        &self,
        _admin: Option<ClusterAdmin<'_>>,
    ) -> anyhow::Result<Vec<crate::object_list_item::ObjectListItem>> {
        anyhow::bail!("{} lacks Namespace support", self.node_name())
    }
    async fn mutate_namespace(
        &self,
        _admin: Option<ClusterAdmin<'_>>,
        _request: &crate::namespaces::Mutation,
    ) -> anyhow::Result<()> {
        anyhow::bail!("{} lacks Namespace support", self.node_name())
    }
    /// `Redacted` asks the gateway; `Include` (Secret propagation) is an admin call.
    async fn get_node_system_info(
        &self,
        secret_values: SecretValues<'_>,
    ) -> Result<HostInfo, Box<dyn Error>>;
    /// Deploy path: figures only `skate ui`'s refresh asks for (openspec change
    /// `web-ui-node-detail`, design D1). A gateway older than the request rejects it.
    async fn get_node_details(&self) -> Result<NodeDetails, Box<dyn Error>>;
    /// Admin path: host info for provisioning and upgrades. Works before skatelet is
    /// installed, in which case `skatelet_version` is `None`. Runs without sudo, so
    /// `system_info` is always `None`.
    async fn get_node_bootstrap_info(&self) -> Result<HostInfo, Box<dyn Error>>;
    /// Admin path: stages the node spec (and the skatelet binary, if given), then runs
    /// one password-authenticated sudo elevation that verifies them, installs the binary
    /// and runs `skatelet admin setup`. Without a binary the installed skatelet converges
    /// the node to the spec. See `admin_session`.
    async fn admin_provision(
        &self,
        admin: ClusterAdmin<'_>,
        binary: Option<&[u8]>,
        spec_json: &[u8],
    ) -> Result<(), Box<dyn Error>>;
    async fn apply_resource(&self, manifest: &str) -> Result<(String, String), Box<dyn Error>>;
    async fn apply_resource_expecting(
        &self,
        manifest: &str,
        expect: crate::skatelet::protocol::Expected,
    ) -> Result<(String, String), Box<dyn Error>>;
    async fn take_write_lease(&self, command: &str) -> Result<LeaseOutcome, Box<dyn Error>>;
    /// Admin path: `skatelet apply -` as root, for the admin-only `skate` namespace.
    async fn apply_resource_admin(
        &self,
        admin: ClusterAdmin<'_>,
        manifest: &str,
    ) -> Result<(String, String), Box<dyn Error>>;
    async fn remove_resource(
        &self,
        resource_type: ResourceType,
        name: &str,
        namespace: &str,
        tombstone: Option<i64>,
    ) -> Result<(String, String), Box<dyn Error>>;
    async fn forget_tombstones(
        &self,
        objects: &[crate::skatelet::protocol::ObjectRef],
    ) -> Result<(), Box<dyn Error>>;
    async fn remove_resource_by_manifest(
        &self,
        manifest: &str,
    ) -> Result<(String, String), Box<dyn Error>>;
    /// Admin path: `skatelet delete -` as root, for the admin-only `skate` namespace.
    async fn remove_resource_by_manifest_admin(
        &self,
        admin: ClusterAdmin<'_>,
        manifest: &str,
    ) -> Result<(String, String), Box<dyn Error>>;
    async fn cordon(&self, cordon: bool) -> Result<(), Box<dyn Error>>;
    async fn create_job(
        &self,
        namespace: &str,
        from: &str,
        name: &str,
        wait: bool,
    ) -> Result<(), Box<dyn Error>>;
    /// Streams the logs `request` names, sending output on `tx` as it arrives.
    async fn logs(
        &self,
        request: &crate::api::LogRequest,
        tx: crate::api::LogSender,
    ) -> Result<(), Box<dyn Error>>;
    /// Starts `cmd` and gives its stdin and its output as events, for `skate node-shell`.
    async fn exec_channel(&self, cmd: &str) -> Result<Box<dyn ExecChannel>, Box<dyn Error>>;
    /// `exec_channel` on a remote terminal of type `term`, for `skate exec -t`.
    async fn exec_pty_channel(
        &self,
        _cmd: &str,
        _term: &str,
        _size: PtySize,
    ) -> Result<Box<dyn ExecChannel>, Box<dyn Error>> {
        Err(anyhow!("node {} can't open a terminal", self.node_name()).into())
    }
    async fn execute_to_sender(
        &self,
        cmd: &str,
        sender: mpsc::Sender<String>,
    ) -> Result<(), Box<dyn Error>>;
    async fn execute(&self, cmd: &str, print_cmd: bool) -> Result<String, Box<dyn Error>>;
    fn node_name(&self) -> String;
    /// How other nodes reach this node's deploy user, for volume moves. `None` if this
    /// client wasn't made from the node's deploy configuration.
    fn deploy_endpoint(&self) -> Option<DeployEndpoint> {
        None
    }
    /// Deploy path: the gateway's `volume-send`, answering the sign request it relays
    /// with `answer` (openspec change `add-movable-storage-class`, design D5).
    async fn volume_send(
        &self,
        _request: Request,
        _answer: &mut dyn SignAnswer,
    ) -> Result<Collected, Box<dyn Error>> {
        Err(anyhow!("node {} can't send volumes", self.node_name()).into())
    }
    async fn connect(n: &Node) -> Result<Self, NodeClientError>
    where
        Self: Sized;
}

/// A node's deploy SSH endpoint as other nodes reach it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeployEndpoint {
    /// `peer_host`, or `host` if it's unset.
    pub host: String,
    /// `peer_port`, or `port` if it's unset, or 22.
    pub port: u16,
    pub user: String,
    /// The deploy private key file, if one is configured; the ssh-agent otherwise.
    pub key: Option<String>,
    pub host_key: Option<String>,
}

impl DeployEndpoint {
    /// From a node with its cluster defaults applied (`Node::with_cluster_defaults`).
    pub fn from_deploy_node(node: &Node) -> Self {
        let host = if node.peer_host.trim().is_empty() {
            node.host.clone()
        } else {
            node.peer_host.clone()
        };
        DeployEndpoint {
            host,
            port: node.effective_peer_port(),
            user: node
                .user
                .clone()
                .unwrap_or_else(|| crate::node_spec::DEPLOY_USER.to_string()),
            key: node.key.clone().filter(|k| !k.trim().is_empty()),
            host_key: node.host_key.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum SecretValues<'a> {
    /// Deploy path: Secret values are redacted, and the node gathers only what `scope`
    /// asks for (openspec change `scoped-refresh`, D4).
    Redacted(&'a InfoScope),
    /// Admin path: Secret values are included, elevating with this session.
    Include(ClusterAdmin<'a>),
}

#[derive(Clone)]
pub struct RealSsh {
    pub node_name: String,
    /// The SSH user, sent as the deployer id on gateway sessions.
    pub user: String,
    pub client: Client,
    /// Separate administrator SSH session used only by admin operations.
    pub admin_client: Option<Client>,
    /// Set when connected with the node's deploy configuration.
    pub endpoint: Option<DeployEndpoint>,
    /// Pool of up to `NODE_CONCURRENCY` gateway sessions shared by this command's applies and
    /// deletes: each request takes an idle one, so requests to the node run at once.
    pub gateway: std::sync::Arc<GatewayPool>,
}

/// An exec channel split into halves so stdin can be written while channel messages are
/// drained. russh forwards every message for a channel (including window adjustments)
/// through a bounded queue; if nothing reads it while a large stdin payload is written,
/// the queue fills, the session loop blocks and the write stalls forever.
pub(crate) struct SshExecChannel {
    read: russh::ChannelReadHalf,
    write: russh::ChannelWriteHalf<russh::client::Msg>,
    /// Kept for `write_some`: it holds a packet whose write was cut short until the
    /// next call sends it.
    writer: std::pin::Pin<Box<dyn tokio::io::AsyncWrite + Send>>,
    pending: std::collections::VecDeque<ChannelEvent>,
    read_closed: bool,
}

impl SshExecChannel {
    pub(crate) fn new(ch: russh::Channel<russh::client::Msg>) -> Self {
        let (read, write) = ch.split();
        SshExecChannel {
            read,
            writer: Box::pin(write.make_writer()),
            write,
            pending: Default::default(),
            read_closed: false,
        }
    }

    fn to_event(msg: ChannelMsg) -> Option<ChannelEvent> {
        match msg {
            ChannelMsg::Data { data } => Some(ChannelEvent::Stdout(data.to_vec())),
            ChannelMsg::ExtendedData { data, ext: 1 } => Some(ChannelEvent::Stderr(data.to_vec())),
            ChannelMsg::ExitStatus { exit_status } => Some(ChannelEvent::Exit(exit_status)),
            ChannelMsg::ExitSignal { signal_name, .. } => {
                signal_number(&signal_name).map(ChannelEvent::Signal)
            }
            _ => None,
        }
    }
}

fn signal_number(sig: &russh::Sig) -> Option<u32> {
    use russh::Sig;
    Some(match sig {
        Sig::HUP => 1,
        Sig::INT => 2,
        Sig::QUIT => 3,
        Sig::ILL => 4,
        Sig::ABRT => 6,
        Sig::FPE => 8,
        Sig::KILL => 9,
        Sig::USR1 => 10,
        Sig::SEGV => 11,
        Sig::PIPE => 13,
        Sig::ALRM => 14,
        Sig::TERM => 15,
        Sig::Custom(name) if name == "USR2" => 12,
        Sig::Custom(_) => return None,
    })
}

const STDIN_CHUNK: usize = 32 * 1024;

#[async_trait]
impl ExecChannel for SshExecChannel {
    async fn write_stdin(&mut self, data: &[u8]) -> anyhow::Result<()> {
        let SshExecChannel {
            read,
            write,
            pending,
            read_closed,
            ..
        } = self;
        for chunk in data.chunks(STDIN_CHUNK) {
            let send = write.data(chunk);
            tokio::pin!(send);
            loop {
                if *read_closed {
                    anyhow::bail!("channel closed");
                }
                tokio::select! {
                    res = &mut send => {
                        res?;
                        break;
                    }
                    msg = read.wait() => match msg {
                        Some(msg) => pending.extend(Self::to_event(msg)),
                        None => *read_closed = true,
                    },
                }
            }
        }
        Ok(())
    }

    async fn write_some(&mut self, data: &[u8]) -> anyhow::Result<WriteStep> {
        use tokio::io::AsyncWriteExt;
        if let Some(event) = self.pending.pop_front() {
            return Ok(WriteStep::Event(event));
        }
        if data.is_empty() {
            return Ok(WriteStep::Wrote(0));
        }
        loop {
            if self.read_closed {
                anyhow::bail!("channel closed");
            }
            tokio::select! {
                n = self.writer.write(data) => return Ok(WriteStep::Wrote(n?)),
                msg = self.read.wait() => match msg {
                    Some(msg) => {
                        if let Some(event) = Self::to_event(msg) {
                            return Ok(WriteStep::Event(event));
                        }
                    }
                    None => self.read_closed = true,
                },
            }
        }
    }

    async fn close_stdin(&mut self) -> anyhow::Result<()> {
        Ok(self.write.eof().await?)
    }

    async fn resize(&mut self, size: PtySize) -> anyhow::Result<()> {
        Ok(self.write.window_change(size.cols, size.rows, 0, 0).await?)
    }

    async fn next_event(&mut self) -> Option<ChannelEvent> {
        if let Some(event) = self.pending.pop_front() {
            return Some(event);
        }
        if self.read_closed {
            return None;
        }
        loop {
            match self.read.wait().await {
                Some(msg) => {
                    if let Some(event) = Self::to_event(msg) {
                        return Some(event);
                    }
                }
                None => {
                    self.read_closed = true;
                    return None;
                }
            }
        }
    }
}

#[async_trait]
impl ExecTransport for RealSsh {
    async fn open_exec(&self, command: &str) -> anyhow::Result<Box<dyn ExecChannel>> {
        let ch = self.client.get_channel().await?;
        ch.exec(true, command).await?;
        Ok(Box::new(SshExecChannel::new(ch)))
    }
}

fn strip_v(v: &str) -> String {
    v.strip_prefix('v').unwrap_or(v).to_string()
}

fn non_empty(v: Option<String>) -> Option<String> {
    v.filter(|v| !v.is_empty())
}

/// Deploy path: applies a manifest through the gateway.
pub(crate) async fn gateway_apply(
    transport: &dyn ExecTransport,
    conn: &GatewayPool,
    manifest: &str,
    expect: Option<crate::skatelet::protocol::Expected>,
) -> Result<(String, String), Box<dyn Error>> {
    let out = conn
        .collect(
            transport,
            Request::Apply {
                manifest: manifest.to_string(),
                prune: false,
                expect,
            },
        )
        .await
        .map_err(|e| anyhow!("failed to apply resource: {}", e))?;
    Ok((out.stdout.trim().to_string(), out.stderr.trim().to_string()))
}

/// Deploy path: deletes one resource by kind, name and namespace through the gateway.
pub(crate) async fn gateway_remove(
    transport: &dyn ExecTransport,
    conn: &GatewayPool,
    node_name: &str,
    resource_type: ResourceType,
    name: &str,
    namespace: &str,
    tombstone: Option<i64>,
) -> Result<(String, String), Box<dyn Error>> {
    let out = conn
        .collect(
            transport,
            Request::Delete {
                manifest: None,
                kind: Some(resource_type.to_string().to_lowercase()),
                name: Some(name.to_string()),
                namespace: Some(namespace.to_string()),
                tombstone,
            },
        )
        .await
        .map_err(|e| anyhow!("{} - failed to remove resource: {}", node_name, e))?;
    Ok((out.stdout, out.stderr))
}

pub(crate) async fn gateway_forget_tombstones(
    transport: &dyn ExecTransport,
    conn: &GatewayPool,
    node_name: &str,
    objects: &[crate::skatelet::protocol::ObjectRef],
) -> Result<(), Box<dyn Error>> {
    conn.collect(
        transport,
        Request::ForgetTombstones {
            objects: objects.to_vec(),
        },
    )
    .await
    .map_err(|e| anyhow!("{} - failed to forget tombstones: {}", node_name, e))?;
    Ok(())
}

/// Deploy path: deletes the resources in a manifest through the gateway.
pub(crate) async fn gateway_remove_by_manifest(
    transport: &dyn ExecTransport,
    conn: &GatewayPool,
    manifest: &str,
) -> Result<(String, String), Box<dyn Error>> {
    let out = conn
        .collect(
            transport,
            Request::Delete {
                manifest: Some(manifest.to_string()),
                kind: None,
                name: None,
                namespace: None,
                tombstone: None,
            },
        )
        .await
        .map_err(|e| anyhow!("failed to remove resource: {}", e))?;
    Ok((out.stdout, out.stderr))
}

/// Deploy path: host info from the gateway's `GetInfo` (Secret values redacted).
pub(crate) async fn gateway_host_info(
    transport: &dyn ExecTransport,
    deployer_id: &str,
    node_name: &str,
    scope: &InfoScope,
) -> Result<HostInfo, Box<dyn Error>> {
    let out = GatewaySession::new(transport, deployer_id)
        .collect(Request::GetInfo {
            scope: scope.clone(),
        })
        .await
        .map_err(|e| anyhow!("failed to get system info: {}", e))?;
    let facts: HostFacts = out
        .events
        .iter()
        .find_map(|e| e.get(HOST_FACTS_EVENT))
        .ok_or_else(|| anyhow!("gateway did not report host facts"))
        .and_then(|v| Ok(serde_json::from_value(v.clone())?))?;
    let mut system_info: SystemInfo = serde_json::from_str(out.stdout.trim())
        .map_err(|e| anyhow!(e).context("failed to parse system info"))?;
    system_info.platform.arch = facts.arch.clone();

    let os_release = OsRelease::from_str(&facts.os_release);
    Ok(HostInfo {
        node_name: node_name.to_string(),
        hostname: facts.hostname,
        machine_id: facts.machine_id,
        platform: Platform {
            arch: facts.arch,
            distribution: Distribution::from_dist_variant(&os_release.name, &os_release.variant_id),
        },
        skatelet_version: non_empty(Some(strip_v(&facts.skatelet_version))),
        system_info: Some(system_info),
        podman_version: non_empty(facts.podman_version),
        ovs_version: non_empty(facts.ovs_version),
        os_name: os_release.display_name(),
    })
}

/// Deploy path: the gateway's `GetNodeDetails`.
pub(crate) async fn gateway_node_details(
    transport: &dyn ExecTransport,
    deployer_id: &str,
) -> Result<NodeDetails, Box<dyn Error>> {
    let out = GatewaySession::new(transport, deployer_id)
        .collect(Request::GetNodeDetails {})
        .await
        .map_err(|e| anyhow!("failed to get node details: {}", e))?;
    Ok(serde_json::from_str(out.stdout.trim())
        .map_err(|e| anyhow!(e).context("failed to parse node details"))?)
}

pub(crate) async fn gateway_cordon(
    t: &dyn ExecTransport,
    id: &str,
    cordon: bool,
) -> Result<(), Box<dyn Error>> {
    GatewaySession::new(t, id)
        .collect(if cordon {
            Request::Cordon {}
        } else {
            Request::Uncordon {}
        })
        .await
        .map_err(|e| anyhow!("{}", e))?;
    Ok(())
}
pub(crate) async fn gateway_create_job(
    t: &dyn ExecTransport,
    id: &str,
    namespace: &str,
    from: &str,
    name: &str,
    wait: bool,
) -> Result<(), Box<dyn Error>> {
    GatewaySession::new(t, id)
        .collect(Request::CreateJob {
            namespace: namespace.into(),
            from: from.into(),
            name: name.into(),
            wait,
        })
        .await
        .map_err(|e| anyhow!("{}", e))?;
    Ok(())
}
/// Runs the gateway's `Logs` request for `request`, sending its output on `tx` as chunks
/// from `node`.
pub(crate) async fn gateway_logs(
    t: &dyn ExecTransport,
    id: &str,
    node: &str,
    request: &crate::api::LogRequest,
    tx: crate::api::LogSender,
) -> Result<(), Box<dyn Error>> {
    use crate::api::{LogChunk, LogStream};
    let mut callback = |out| {
        let (stream, text) = match out {
            crate::gateway_session::GatewayOutput::Stdout(s) => (LogStream::Stdout, s),
            crate::gateway_session::GatewayOutput::Stderr(s) => (LogStream::Stderr, s),
            crate::gateway_session::GatewayOutput::Event(_) => return,
        };
        // a closed receiver means nobody is reading any more; the stream ends with the request
        let _ = tx.send(LogChunk {
            node: node.to_string(),
            stream,
            text,
        });
    };
    GatewaySession::new(t, id)
        .run(
            Request::Logs {
                kind: request.kind.clone(),
                name: request.name.clone(),
                namespace: request.namespace.clone(),
                follow: request.follow,
                tail: (request.tail > 0).then_some(request.tail as u32),
            },
            &mut callback,
        )
        .await
        .map_err(|e| anyhow!("{}", e))?;
    Ok(())
}

/// The skatelet archive URL for `platform` in the release tagged exactly `tag`,
/// prereleases included. There is no fallback: a missing
/// release or platform asset is an error naming the tag and the asset.
pub(crate) async fn skatelet_release_url_for_tag(
    github_client: &github::Client,
    platform: &Platform,
    tag: &str,
) -> anyhow::Result<String> {
    let asset = github::Release::skatelet_archive_name(platform);
    let hint = "pass --skatelet-binary with a skatelet built for the node's platform to install one without a release";
    let release = github_client.get_release_by_tag(tag).await.map_err(|e| {
        anyhow!(
            "no skatelet release matching this skate ({}): {:#}; {}",
            tag,
            e,
            hint
        )
    })?;
    release.find_skatelet_archive(platform).ok_or_else(|| {
        anyhow!(
            "release {} has no skatelet asset {} for platform {}; {}",
            tag,
            asset,
            platform,
            hint
        )
    })
}

impl Debug for RealSsh {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshClient")
            .field("node_name", &self.node_name)
            .finish()
    }
}

/// Parses the admin path's host info script output (`key=value` lines) for `node_name`.
fn parse_admin_host_info(node_name: &str, stdout: &str) -> Result<HostInfo, Box<dyn Error>> {
    let mut host_info = HostInfo {
        node_name: node_name.to_string(),
        hostname: "".to_string(),
        machine_id: "".to_string(),
        platform: Platform {
            arch: "".to_string(),
            distribution: Distribution::Unknown,
        },
        skatelet_version: None,
        system_info: None,
        podman_version: None,
        ovs_version: None,
        os_name: None,
    };
    let mut arch: Option<String> = None;
    for line in stdout.split('\n') {
        if let Some((k, v)) = line.split_once('=') {
            match k {
                "hostname" => host_info.hostname = v.to_string(),
                "machineid" => host_info.machine_id = v.trim().to_string(),
                "arch" => arch = Some(v.to_string()),
                "osrelease" => {
                    let v = general_purpose::STANDARD.decode(v)?;
                    let os_release = OsRelease::from_str(String::from_utf8_lossy(&v).as_ref());
                    host_info.platform.distribution =
                        Distribution::from_dist_variant(&os_release.name, &os_release.variant_id);
                    host_info.os_name = os_release.display_name();
                }
                "skatelet" => {
                    host_info.skatelet_version = match v {
                        "" => None,
                        _ => Some(if v.starts_with("v") {
                            v.strip_prefix("v").map(|v| v.to_string()).unwrap()
                        } else {
                            v.to_string()
                        }),
                    }
                }
                "podman" => {
                    host_info.podman_version = match v {
                        "" => None,
                        _ => Some(v.to_string()),
                    }
                }
                "ovs" => {
                    host_info.ovs_version = match v {
                        "" => None,
                        _ => Some(v.to_string()),
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(arch) = arch {
        host_info.platform.arch = arch;
    }

    Ok(host_info)
}

pub struct NodeClients {
    pub clients: Vec<Box<dyn NodeClient>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct HostInfo {
    pub node_name: String,
    pub hostname: String,
    /// The node's `/etc/machine-id`; see [`HostFacts::machine_id`].
    pub machine_id: String,
    pub platform: Platform,
    pub skatelet_version: Option<String>,
    pub system_info: Option<SystemInfo>,
    pub podman_version: Option<String>,
    pub ovs_version: Option<String>,
    /// The OS as `/etc/os-release` names it, eg `Ubuntu 24.04.1 LTS` (openspec change
    /// `web-ui-node-detail`, design D2).
    #[serde(default)]
    pub os_name: Option<String>,
}

impl From<HostInfo> for NodeState {
    fn from(val: HostInfo) -> Self {
        let (status, message) = val.status_and_message();
        NodeState {
            node_name: val.node_name.to_string(),
            status,
            message,
            host_info: Some(val),
        }
    }
}

/// Why a cordoned node is unhealthy.
pub const CORDONED_MESSAGE: &str = "Node is cordoned";

/// A route status older than this means `skate-routes.timer` does not run. The timer
/// runs each minute (openspec change `node-route-heartbeat`, design D6).
pub const ROUTES_STALE_SECS: i64 = 300;

/// The node message for a route report, or `None` when the routes are in order.
pub fn routes_warning(report: &RoutesReport) -> Option<String> {
    match report {
        RoutesReport::Missing => Some(format!(
            "Routes status missing: run `skate upgrade node` so {VAR_PATH}/{ROUTES_STATUS_FILE} is written"
        )),
        RoutesReport::Unreadable { error } => Some(format!("Routes status unreadable: {error}")),
        RoutesReport::Present { status, age_secs } => {
            let mut parts = vec![];
            let missing: Vec<String> = status
                .missing()
                .map(|r| match &r.via {
                    via if via.is_empty() => format!("{} ({})", r.node_name, r.subnet_cidr),
                    via => format!("{} ({} via {})", r.node_name, r.subnet_cidr, via),
                })
                .collect();
            if !missing.is_empty() {
                parts.push(format!("Routes missing to {}", missing.join(", ")));
            }
            if *age_secs > ROUTES_STALE_SECS {
                parts.push(format!(
                    "Routes last checked {} ago: check skate-routes.timer",
                    format_age(*age_secs)
                ));
            }
            (!parts.is_empty()).then(|| parts.join(". "))
        }
    }
}

fn format_age(secs: i64) -> String {
    match secs {
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86400),
    }
}

impl HostInfo {
    pub fn healthy(&self) -> Result<(), Vec<String>> {
        let mut errs = Vec::new();
        // TODO - actual checks for things that matter
        if self.skatelet_version.is_none() {
            errs.push("Failed to find skatelet version".to_string());
        }
        let cordoned = self
            .system_info
            .as_ref()
            .map(|si| si.cordoned)
            .unwrap_or(false);
        if cordoned {
            errs.push(CORDONED_MESSAGE.to_string());
        }
        if errs.is_empty() {
            return Ok(());
        }
        Err(errs)
    }

    /// The node's status and message. Warnings add to the message but keep the node
    /// Healthy, so it still takes pods.
    pub fn status_and_message(&self) -> (NodeStatus, Option<String>) {
        let (status, mut messages) = match self.healthy() {
            Ok(_) => (NodeStatus::Healthy, vec![]),
            Err(errs) => (NodeStatus::Unhealthy, errs),
        };
        messages.extend(self.warnings());
        let message = (!messages.is_empty()).then(|| messages.join(". "));
        (status, message)
    }

    /// Problems that don't stop the node from taking pods, eg missing routes. Empty for
    /// a skatelet that doesn't report them.
    pub fn warnings(&self) -> Vec<String> {
        self.system_info
            .as_ref()
            .and_then(|si| si.routes.as_ref())
            .and_then(routes_warning)
            .into_iter()
            .collect()
    }
}

impl RealSsh {
    async fn host_key_error(node: &str, host: &str, port: u16, pinned: &str) -> Option<String> {
        let presented = crate::host_key::fetch(host, port).await.ok()?;
        let pinned_key = crate::host_key::parse(pinned).ok()?;
        if crate::host_key::matches(&pinned_key, &presented) {
            return None;
        }
        Some(crate::host_key::changed_message(
            node,
            pinned,
            &crate::host_key::fingerprint(&presented),
        ))
    }

    async fn namespace_admin(
        &self,
        admin: ClusterAdmin<'_>,
        payload: Option<&[u8]>,
    ) -> anyhow::Result<String> {
        let command = if payload.is_some() {
            "skatelet admin mutate-namespace-v1"
        } else {
            "skatelet admin namespace-inventory-v1"
        };
        let out = admin
            .run_sudo(
                &self.admin_transport(),
                &self.node_name,
                command,
                payload,
                false,
            )
            .await
            .map_err(|e| anyhow!("{e}"))?;
        anyhow::ensure!(
            out.exit_status == Some(0),
            "{}: namespace operation failed: {}",
            self.node_name,
            out.stderr.trim()
        );
        Ok(out.stdout)
    }

    fn admin_transport(&self) -> Self {
        let mut transport = self.clone();
        if let Some(client) = &self.admin_client {
            transport.client = client.clone();
        }
        transport
    }

    /// Admin path: host info via a shell script, without sudo, so `system_info` is
    /// `None`. Tolerates skatelet not being installed yet.
    async fn admin_host_info(&self) -> Result<HostInfo, Box<dyn Error>> {
        let command = r#"
hostname > /tmp/hostname-$$ &
arch > /tmp/arch-$$ &
uname -s > /tmp/os-$$ &
skatelet -V|awk '{print $NF}' > /tmp/skatelet-$$ &
podman --version|awk '{print $NF}' > /tmp/podman-$$ &
ovs-vsctl --version|head -1| awk '{print $NF}' > /tmp/ovs-$$ &

wait;

echo hostname="$(cat /tmp/hostname-$$)";
echo machineid="$(cat /etc/machine-id)";
echo arch="$(cat /tmp/arch-$$)";
echo os="$(cat /tmp/os-$$)";
echo osrelease="$(cat /etc/os-release|base64 -w0)";
echo skatelet="$(cat /tmp/skatelet-$$)";
echo podman="$(cat /tmp/podman-$$)";
echo ovs="$(cat /tmp/ovs-$$)";
"#;
        let result = self.client.execute(command).await?;

        if result.exit_status > 0 {
            let mut errlines = result.stderr.lines();
            return Err(anyhow!(errlines.join("\n")).into());
        }
        parse_admin_host_info(&self.node_name, &result.stdout)
    }

    /// Admin path: host info plus `skatelet system info --include-secret-values`, run as
    /// root through `admin`.
    async fn admin_host_info_with_secret_values(
        &self,
        admin: ClusterAdmin<'_>,
    ) -> Result<HostInfo, Box<dyn Error>> {
        let mut host_info = self.admin_host_info().await?;
        let stdout =
            crate::admin_session::admin_system_info_with_secrets(admin, self, &self.node_name)
                .await?;
        let mut system_info: SystemInfo = serde_json::from_str(stdout.trim()).map_err(|e| {
            anyhow!(e).context(format!("{}: failed to parse system info", self.node_name))
        })?;
        system_info.platform.arch = host_info.platform.arch.clone();
        host_info.system_info = Some(system_info);
        Ok(host_info)
    }

    async fn write_crypto_vec(
        self: &RealSsh,
        data: &CryptoVec,
        prev_last_char: char,
        sender: &mpsc::Sender<String>,
    ) -> char {
        let binding = data.to_vec();
        let s = String::from_utf8_lossy(&binding);
        sender.send(s.to_string()).await.expect("failed to send");
        if s.len() > 0 {
            s.chars().last().unwrap()
        } else {
            prev_last_char
        }
    }
}

struct OsRelease {
    name: String,
    variant_id: String,
    pretty_name: String,
}

impl OsRelease {
    fn from_str(s: &str) -> OsRelease {
        let mut name = "".to_string();
        let mut variant_id = "".to_string();
        let mut pretty_name = "".to_string();
        for line in s.lines() {
            if let Some((k, v)) = line.split_once('=') {
                match k {
                    "NAME" => name = v.to_string(),
                    "VARIANT_ID" => variant_id = v.to_string(),
                    "PRETTY_NAME" => pretty_name = v.to_string(),
                    _ => {}
                }
            }
        }
        OsRelease {
            name,
            variant_id,
            pretty_name,
        }
    }

    /// The OS's name for people: `PRETTY_NAME`, else `NAME`, without quotes.
    fn display_name(&self) -> Option<String> {
        let unquote = |v: &str| v.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
        [&self.pretty_name, &self.name]
            .into_iter()
            .map(|v| unquote(v))
            .find(|v| !v.is_empty())
    }
}

#[async_trait]
impl NodeClient for RealSsh {
    fn node_name(&self) -> String {
        self.node_name.clone()
    }

    fn deploy_endpoint(&self) -> Option<DeployEndpoint> {
        self.endpoint.clone()
    }

    async fn volume_send(
        &self,
        request: Request,
        answer: &mut dyn SignAnswer,
    ) -> Result<Collected, Box<dyn Error>> {
        let mut collected = Collected::default();
        GatewaySession::new(self, &self.user)
            .run_answering(request, answer, &mut |out| collected.push(out))
            .await?;
        Ok(collected)
    }

    async fn connect(node: &Node) -> Result<Self, NodeClientError> {
        let key = node.key.as_ref().and_then(|k| {
            let key = k.trim();
            if key.is_empty() {
                None
            } else {
                Some(shellexpand::tilde(key).to_string())
            }
        });

        let auth_method = match key {
            Some(key) => AuthMethod::with_key_file(key, None),
            None => AuthMethod::with_agent(),
        };

        let timeout = Duration::from_secs(5);
        let port = node.port.unwrap_or(22);

        let server_check =
            match node.host_key.as_deref() {
                Some(pinned) => ServerCheckMethod::PublicKey(
                    crate::host_key::base64_part(pinned).map_err(|e| NodeClientError {
                        node_name: node.name.clone(),
                        error: e,
                    })?,
                ),
                None => {
                    crate::host_key::warn_unpinned(&node.name);
                    ServerCheckMethod::NoCheck
                }
            };

        let result = tokio::time::timeout(
            timeout,
            Client::connect(
                (&*node.host, port),
                node.user.clone().unwrap_or(String::from("")).as_str(),
                auth_method,
                server_check,
            ),
        )
        .await;

        let result: Result<_, String> = match result {
            Ok(r2) => r2.map_err(|e| e.to_string()),
            _ => Err("timeout".to_string()),
        };

        let result = match (result, node.host_key.as_deref()) {
            (Err(e), Some(pinned)) => {
                Err(Self::host_key_error(&node.name, &node.host, port, pinned)
                    .await
                    .unwrap_or(e))
            }
            (r, _) => r,
        };

        let ssh_client = result.map_err(|e| NodeClientError {
            node_name: node.name.clone(),
            error: e.to_string(),
        })?;

        Ok(RealSsh {
            node_name: node.name.clone(),
            user: node.user.clone().unwrap_or_default(),
            gateway: std::sync::Arc::new(GatewayPool::new(
                &node.user.clone().unwrap_or_default(),
                NODE_CONCURRENCY,
            )),
            client: ssh_client,
            admin_client: None,
            endpoint: None,
        })
    }

    async fn get_node_details(&self) -> Result<NodeDetails, Box<dyn Error>> {
        gateway_node_details(self, &self.user).await
    }

    async fn get_node_system_info(
        &self,
        secret_values: SecretValues<'_>,
    ) -> Result<HostInfo, Box<dyn Error>> {
        match secret_values {
            SecretValues::Redacted(scope) => {
                gateway_host_info(self, &self.user, &self.node_name, scope).await
            }
            SecretValues::Include(admin) => {
                self.admin_transport()
                    .admin_host_info_with_secret_values(admin)
                    .await
            }
        }
    }

    async fn get_node_bootstrap_info(&self) -> Result<HostInfo, Box<dyn Error>> {
        self.admin_transport().admin_host_info().await
    }

    async fn admin_provision(
        &self,
        admin: ClusterAdmin<'_>,
        binary: Option<&[u8]>,
        spec_json: &[u8],
    ) -> Result<(), Box<dyn Error>> {
        crate::admin_session::admin_provision(
            admin,
            &self.admin_transport(),
            &self.node_name,
            binary,
            spec_json,
        )
        .await
    }

    async fn namespace_inventory(
        &self,
        admin: Option<ClusterAdmin<'_>>,
    ) -> anyhow::Result<Vec<crate::object_list_item::ObjectListItem>> {
        let json = match admin {
            Some(admin) => self.namespace_admin(admin, None).await?,
            None => {
                self.gateway
                    .collect(self, Request::NamespaceInventoryV1 {})
                    .await?
                    .stdout
            }
        };
        Ok(serde_json::from_str(&json)?)
    }

    async fn mutate_namespace(
        &self,
        admin: Option<ClusterAdmin<'_>>,
        request: &crate::namespaces::Mutation,
    ) -> anyhow::Result<()> {
        match admin {
            Some(admin) => {
                self.namespace_admin(admin, Some(&serde_json::to_vec(request)?))
                    .await?;
            }
            None => {
                self.gateway
                    .collect(
                        self,
                        Request::MutateNamespaceV1 {
                            mutation: request.clone(),
                        },
                    )
                    .await?;
            }
        }
        Ok(())
    }

    async fn apply_resource(&self, manifest: &str) -> Result<(String, String), Box<dyn Error>> {
        gateway_apply(self, &self.gateway, manifest, None).await
    }
    async fn apply_resource_expecting(
        &self,
        manifest: &str,
        expect: crate::skatelet::protocol::Expected,
    ) -> Result<(String, String), Box<dyn Error>> {
        gateway_apply(self, &self.gateway, manifest, Some(expect)).await
    }
    async fn take_write_lease(&self, command: &str) -> Result<LeaseOutcome, Box<dyn Error>> {
        Ok(GatewaySession::new(self, &self.user)
            .take_lease(command)
            .await?)
    }
    async fn apply_resource_admin(
        &self,
        admin: ClusterAdmin<'_>,
        manifest: &str,
    ) -> Result<(String, String), Box<dyn Error>> {
        crate::admin_session::admin_apply(admin, &self.admin_transport(), &self.node_name, manifest)
            .await
    }
    async fn remove_resource(
        &self,
        resource_type: ResourceType,
        name: &str,
        namespace: &str,
        tombstone: Option<i64>,
    ) -> Result<(String, String), Box<dyn Error>> {
        gateway_remove(
            self,
            &self.gateway,
            &self.node_name,
            resource_type,
            name,
            namespace,
            tombstone,
        )
        .await
    }
    async fn forget_tombstones(
        &self,
        objects: &[crate::skatelet::protocol::ObjectRef],
    ) -> Result<(), Box<dyn Error>> {
        gateway_forget_tombstones(self, &self.gateway, &self.node_name, objects).await
    }
    async fn remove_resource_by_manifest(
        &self,
        manifest: &str,
    ) -> Result<(String, String), Box<dyn Error>> {
        gateway_remove_by_manifest(self, &self.gateway, manifest).await
    }
    async fn remove_resource_by_manifest_admin(
        &self,
        admin: ClusterAdmin<'_>,
        manifest: &str,
    ) -> Result<(String, String), Box<dyn Error>> {
        crate::admin_session::admin_remove_by_manifest(
            admin,
            &self.admin_transport(),
            &self.node_name,
            manifest,
        )
        .await
    }
    async fn cordon(&self, cordon: bool) -> Result<(), Box<dyn Error>> {
        gateway_cordon(self, &self.user, cordon).await
    }
    async fn create_job(
        &self,
        namespace: &str,
        from: &str,
        name: &str,
        wait: bool,
    ) -> Result<(), Box<dyn Error>> {
        gateway_create_job(self, &self.user, namespace, from, name, wait).await
    }
    async fn logs(
        &self,
        request: &crate::api::LogRequest,
        tx: crate::api::LogSender,
    ) -> Result<(), Box<dyn Error>> {
        gateway_logs(self, &self.user, &self.node_name, request, tx).await
    }

    async fn execute_to_sender(
        &self,
        cmd: &str,
        sender: mpsc::Sender<String>,
    ) -> Result<(), Box<dyn Error>> {
        let mut ch = self.client.get_channel().await?;
        ch.exec(true, cmd).await?;

        let mut result: Option<_> = None;
        let mut last_char = '\n';

        while let Some(msg) = ch.wait().await {
            //dbg!(&msg);
            match msg {
                // If we get data, add it to the buffer
                ChannelMsg::Data { ref data } => {
                    last_char = self.write_crypto_vec(data, last_char, &sender).await;
                }
                ChannelMsg::ExtendedData { ref data, ext } => {
                    if ext == 1 {
                        last_char = self.write_crypto_vec(data, last_char, &sender).await;
                    }
                }
                // If we get an exit code report, store it, but crucially don't
                // assume this message means end of communications. The data might
                // not be finished yet!
                ChannelMsg::ExitStatus { exit_status } => result = Some(exit_status),

                // We SHOULD get this EOF messagge, but 4254 sec 5.3 also permits
                // the channel to close without it being sent. And sometimes this
                // message can even precede the Data message, so don't handle it
                // russh::ChannelMsg::Eof => break,
                _ => {}
            }
        }

        if result.is_none() || result == Some(0) {
            return Ok(());
        }
        Err(anyhow!("exit status {}", result.unwrap()).into())
    }
    async fn exec_channel(
        self: &RealSsh,
        cmd: &str,
    ) -> Result<Box<dyn ExecChannel>, Box<dyn Error>> {
        Ok(ExecTransport::open_exec(self, cmd).await?)
    }
    async fn exec_pty_channel(
        self: &RealSsh,
        cmd: &str,
        term: &str,
        size: PtySize,
    ) -> Result<Box<dyn ExecChannel>, Box<dyn Error>> {
        let ch = self.client.get_channel().await?;
        ch.request_pty(true, term, size.cols, size.rows, 0, 0, &[])
            .await?;
        ch.exec(true, cmd).await?;
        Ok(Box::new(SshExecChannel::new(ch)))
    }
    async fn execute(self: &RealSsh, cmd: &str, print_cmd: bool) -> Result<String, Box<dyn Error>> {
        if print_cmd {
            cmd.lines()
                .for_each(|l| println!("{} | > {}", self.node_name, l.green()));
        }

        let result = self
            .client
            .execute(cmd)
            .await
            .map_err(|e| anyhow!(e).context(format!("{} failed", cmd)))?;
        if result.exit_status > 0 {
            return Err(anyhow!(result.stderr)
                .context(format!("{} failed", cmd))
                .into());
        }
        if !result.stdout.is_empty() {
            // result.stdout.lines().for_each(|l| println!("{} |   {}", self.node_name, l));
        }
        Ok(result.stdout)
    }
}

#[derive(Error, Debug)]
pub struct NodeClientError {
    pub node_name: String,
    pub error: String,
}

impl fmt::Display for NodeClientError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}: {}", self.node_name, self.error)
    }
}

#[derive(Debug)]
pub struct NodeClientErrors {
    pub errors: Vec<NodeClientError>,
}

impl Error for NodeClientErrors {}

impl fmt::Display for NodeClientErrors {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let strs: Vec<String> = self.errors.iter().map(|ce| format!("{}", ce)).collect();
        write!(f, "{}", strs.join("\n"))
    }
}

impl Node {
    /// Resolves deploy SSH credentials from node and cluster configuration.
    ///
    /// Deploy connections default to the `skate-deploy` account provisioned by
    /// `skatelet admin setup` unless overridden by `node.user` or `cluster.default_user`.
    pub(crate) fn with_cluster_defaults(&self, cluster: &Cluster) -> Node {
        Node {
            name: self.name.clone(),
            host: self.host.clone(),
            peer_host: self.peer_host.clone(),
            subnet_cidr: self.subnet_cidr.clone(),
            port: self.port.or(Some(22)),
            peer_port: self.peer_port,
            user: self
                .user
                .clone()
                .or_else(|| cluster.default_user.clone())
                .or_else(|| Some(crate::node_spec::DEPLOY_USER.to_string())),
            key: self.key.clone().or(cluster.default_key.clone()),
            admin_user: self.admin_user.clone(),
            admin_key: self.admin_key.clone(),
            transfer_rate: self.transfer_rate.clone(),
            host_key: self.host_key.clone(),
        }
    }

    pub(crate) fn with_cluster_admin_defaults(&self, cluster: &Cluster) -> (Node, bool) {
        let mut selected = self.clone();
        let has_admin = self.admin_user.is_some()
            || self.admin_key.is_some()
            || cluster.admin_user.is_some()
            || cluster.admin_key.is_some();
        selected.user = self
            .admin_user
            .clone()
            .or(cluster.admin_user.clone())
            .or_else(|| self.user.clone())
            .or(cluster.default_user.clone());
        selected.key = self
            .admin_key
            .clone()
            .or(cluster.admin_key.clone())
            .or_else(|| self.key.clone())
            .or(cluster.default_key.clone());
        (selected, has_admin)
    }
}

impl NodeClients {
    pub fn find(&self, node_name: &str) -> Option<&Box<dyn NodeClient>> {
        self.clients.iter().find(|c| c.node_name() == node_name)
    }

    pub async fn execute(&self, command: &str) -> Vec<(String, Result<String, Box<dyn Error>>)> {
        let fut: FuturesUnordered<_> = self
            .clients
            .iter()
            .map(|c| c.execute(command, true))
            .collect();
        let result: Vec<Result<_, _>> = fut.collect().await;

        result
            .into_iter()
            .enumerate()
            .map(|(i, r)| {
                let node_name = self.clients[i].node_name().clone();
                (node_name, r)
            })
            .collect()
    }

    pub async fn get_nodes_system_info(
        &self,
        secret_values: SecretValues<'_>,
    ) -> Vec<Result<HostInfo, Box<dyn Error>>> {
        let fut: FuturesUnordered<_> = self
            .clients
            .iter()
            .map(|c| c.get_node_system_info(secret_values))
            .collect();

        fut.collect().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skatelet::protocol::{Hello, Response, VERSION};
    use crate::test_helpers::ssh_mocks::MockTransport;

    const MANIFEST: &str = "apiVersion: v1\nkind: Pod\nmetadata:\n  name: p\n";

    #[test]
    fn an_exit_signal_becomes_its_number() {
        let msg = |sig| ChannelMsg::ExitSignal {
            signal_name: sig,
            core_dumped: false,
            error_message: String::new(),
            lang_tag: String::new(),
        };
        assert_eq!(
            SshExecChannel::to_event(msg(russh::Sig::KILL)),
            Some(ChannelEvent::Signal(9))
        );
        assert_eq!(
            SshExecChannel::to_event(msg(russh::Sig::Custom("USR2".into()))),
            Some(ChannelEvent::Signal(12))
        );
        assert_eq!(
            SshExecChannel::to_event(msg(russh::Sig::Custom("XCPU".into()))),
            None
        );
    }

    #[test]
    fn deploy_credential_selection_defaults_to_skate_deploy_unless_overridden() {
        let cluster = Cluster {
            name: "c".into(),
            admin_user: Some("skateadmin".into()),
            admin_key: Some("/admin".into()),
            default_user: None,
            default_key: Some("/deploy".into()),
            deploy_keys: vec![],
            ingress: Default::default(),
            pinned_id_region: None,
            nodes: vec![],
        };
        let selected = Node::default().with_cluster_defaults(&cluster);
        assert_eq!(selected.user.as_deref(), Some("skate-deploy"));
        assert_eq!(selected.key.as_deref(), Some("/deploy"));

        let custom_cluster = Cluster {
            default_user: Some("ci-deploy".into()),
            ..cluster.clone()
        };
        let selected = Node::default().with_cluster_defaults(&custom_cluster);
        assert_eq!(selected.user.as_deref(), Some("ci-deploy"));

        let node_override = Node {
            user: Some("node-deploy".into()),
            key: Some("/node-deploy".into()),
            ..Default::default()
        };
        let selected = node_override.with_cluster_defaults(&custom_cluster);
        assert_eq!(selected.user.as_deref(), Some("node-deploy"));
        assert_eq!(selected.key.as_deref(), Some("/node-deploy"));
    }

    #[test]
    fn deploy_endpoint_uses_peer_host_and_peer_port() {
        let cluster = Cluster::default();
        let node = Node {
            name: "n".into(),
            host: "127.0.0.1".into(),
            peer_host: "172.17.0.3".into(),
            port: Some(2221),
            peer_port: Some(22),
            ..Default::default()
        };
        let e = DeployEndpoint::from_deploy_node(&node.with_cluster_defaults(&cluster));
        assert_eq!((e.host.as_str(), e.port), ("172.17.0.3", 22));

        // without peer_port, other nodes use port, then 22
        let e = DeployEndpoint::from_deploy_node(
            &Node {
                peer_port: None,
                ..node.clone()
            }
            .with_cluster_defaults(&cluster),
        );
        assert_eq!(e.port, 2221);
        let e = DeployEndpoint::from_deploy_node(
            &Node {
                port: None,
                peer_port: None,
                ..node
            }
            .with_cluster_defaults(&cluster),
        );
        assert_eq!(e.port, 22);
    }

    #[test]
    fn admin_credential_selection_prefers_node_then_cluster_and_falls_back_to_deploy() {
        let cluster = Cluster {
            name: "c".into(),
            admin_user: Some("admin".into()),
            admin_key: Some("/admin".into()),
            default_user: Some("deploy".into()),
            default_key: Some("/deploy".into()),
            deploy_keys: vec![],
            ingress: Default::default(),
            pinned_id_region: None,
            nodes: vec![],
        };
        let node = Node {
            name: "n".into(),
            admin_user: Some("node-admin".into()),
            admin_key: None,
            ..Default::default()
        };
        let (selected, configured) = node.with_cluster_admin_defaults(&cluster);
        assert!(configured);
        assert_eq!(selected.user.as_deref(), Some("node-admin"));
        assert_eq!(selected.key.as_deref(), Some("/admin"));
        let plain = Cluster {
            admin_user: None,
            admin_key: None,
            ..cluster
        };
        let (selected, configured) = Node::default().with_cluster_admin_defaults(&plain);
        assert!(!configured);
        assert_eq!(selected.user.as_deref(), Some("deploy"));
        assert_eq!(selected.key.as_deref(), Some("/deploy"));
    }

    fn ok() -> Response {
        Response::Status {
            success: true,
            error: None,
        }
    }

    fn failed(e: &str) -> Response {
        Response::Status {
            success: false,
            error: Some(e.into()),
        }
    }

    /// Asserts the transport ran exactly one gateway session as `deploy` with one
    /// request, and returns it.
    fn sent_request(t: &MockTransport) -> Request {
        let calls = t.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].command, "skatelet gateway-client --id deploy");
        // one-shot sessions close stdin; reused ones (apply, delete) keep it open
        let (hello, request) = calls[0].frames();
        assert_eq!(
            hello,
            Hello {
                version: VERSION,
                id: "deploy".into()
            }
        );
        request
    }

    #[tokio::test]
    async fn apply_sends_manifest_as_frame_payload() {
        let t = MockTransport::with_responses(&[
            Response::Stdout {
                data: "applied\n".into(),
            },
            Response::Stderr {
                data: "warn\n".into(),
            },
            ok(),
        ]);
        let out = gateway_apply(&t, &GatewayPool::new("deploy", 1), MANIFEST, None)
            .await
            .unwrap();
        assert_eq!(out, ("applied".into(), "warn".into()));
        assert_eq!(
            sent_request(&t),
            Request::Apply {
                manifest: MANIFEST.into(),
                prune: false,
                expect: None,
            }
        );
    }

    #[tokio::test]
    async fn new_gateway_operations_send_expected_requests_and_report_failures() {
        let t = MockTransport::with_responses(&[ok()]);
        gateway_cordon(&t, "deploy", true).await.unwrap();
        assert_eq!(sent_request(&t), Request::Cordon {});

        let t = MockTransport::with_responses(&[failed("denied")]);
        assert!(
            gateway_cordon(&t, "deploy", false)
                .await
                .unwrap_err()
                .to_string()
                .contains("denied")
        );
        assert_eq!(sent_request(&t), Request::Uncordon {});

        let t = MockTransport::with_responses(&[failed("job failed")]);
        assert!(
            gateway_create_job(&t, "deploy", "ns", "cronjob/nightly", "run", true)
                .await
                .unwrap_err()
                .to_string()
                .contains("job failed")
        );
        assert_eq!(
            sent_request(&t),
            Request::CreateJob {
                namespace: "ns".into(),
                from: "cronjob/nightly".into(),
                name: "run".into(),
                wait: true
            }
        );

        for (kind, name) in [("pod", "p"), ("deployment", "web"), ("cronjob", "nightly")] {
            let t = MockTransport::with_responses(&[
                Response::Stdout {
                    data: "line\n".into(),
                },
                Response::Stderr {
                    data: "warn\n".into(),
                },
                ok(),
            ]);
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let request = crate::api::LogRequest {
                kind: kind.into(),
                name: name.into(),
                namespace: "ns".into(),
                follow: true,
                tail: 5,
            };
            gateway_logs(&t, "deploy", "n1", &request, tx)
                .await
                .unwrap();
            let mut chunks = vec![];
            while let Some(c) = rx.recv().await {
                chunks.push((c.node, c.stream, c.text));
            }
            assert_eq!(
                chunks,
                vec![
                    ("n1".into(), crate::api::LogStream::Stdout, "line\n".into()),
                    ("n1".into(), crate::api::LogStream::Stderr, "warn\n".into()),
                ]
            );
            assert_eq!(
                sent_request(&t),
                Request::Logs {
                    kind: kind.into(),
                    name: name.into(),
                    namespace: "ns".into(),
                    follow: true,
                    tail: Some(5)
                }
            );
        }
    }

    #[tokio::test]
    async fn apply_failed_status_is_an_error() {
        let t = MockTransport::with_responses(&[failed("admission denied")]);
        let err = gateway_apply(&t, &GatewayPool::new("deploy", 1), MANIFEST, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("failed to apply resource: admission denied")
        );
    }

    #[tokio::test]
    async fn remove_by_kind_and_name_sends_delete() {
        let t = MockTransport::with_responses(&[ok()]);
        gateway_remove(
            &t,
            &GatewayPool::new("deploy", 1),
            "n1",
            ResourceType::Deployment,
            "web",
            "ns",
            Some(6),
        )
        .await
        .unwrap();
        assert_eq!(
            sent_request(&t),
            Request::Delete {
                manifest: None,
                kind: Some("deployment".into()),
                name: Some("web".into()),
                namespace: Some("ns".into()),
                tombstone: Some(6),
            }
        );
    }

    #[tokio::test]
    async fn remove_failed_status_is_an_error() {
        let t = MockTransport::with_responses(&[failed("no such resource")]);
        let err = gateway_remove(
            &t,
            &GatewayPool::new("deploy", 1),
            "n1",
            ResourceType::Pod,
            "p",
            "ns",
            None,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("n1 - failed to remove resource: no such resource")
        );
    }

    #[tokio::test]
    async fn remove_by_manifest_sends_delete_with_manifest() {
        let t = MockTransport::with_responses(&[ok()]);
        gateway_remove_by_manifest(&t, &GatewayPool::new("deploy", 1), MANIFEST)
            .await
            .unwrap();
        assert_eq!(
            sent_request(&t),
            Request::Delete {
                manifest: Some(MANIFEST.into()),
                kind: None,
                name: None,
                namespace: None,
                tombstone: None,
            }
        );
    }

    #[tokio::test]
    async fn remove_by_manifest_failed_status_is_an_error() {
        let t = MockTransport::with_responses(&[failed("reserved")]);
        let err = gateway_remove_by_manifest(&t, &GatewayPool::new("deploy", 1), MANIFEST)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("failed to remove resource: reserved")
        );
    }

    fn node_with_routes(routes: Option<RoutesReport>) -> NodeState {
        HostInfo {
            node_name: "n1".into(),
            skatelet_version: Some("1.0.0".into()),
            system_info: Some(SystemInfo {
                routes,
                ..Default::default()
            }),
            ..Default::default()
        }
        .into()
    }

    fn routes_status(present: &[(&str, bool)], age_secs: i64) -> RoutesReport {
        use crate::skatelet::routes::{RouteStatus, RoutesStatus};
        RoutesReport::Present {
            status: RoutesStatus {
                updated_at: chrono::Utc::now(),
                routes: present
                    .iter()
                    .enumerate()
                    .map(|(i, (name, present))| RouteStatus {
                        node_name: name.to_string(),
                        subnet_cidr: format!("20.{}.0.0/16", i + 2),
                        via: format!("192.168.1.{}", i + 12),
                        present: *present,
                        error: None,
                    })
                    .collect(),
            },
            age_secs,
        }
    }

    #[test]
    fn fresh_routes_give_no_message() {
        let n = node_with_routes(Some(routes_status(&[("n2", true), ("n3", true)], 30)));
        assert_eq!(n.status, NodeStatus::Healthy);
        assert_eq!(n.message, None);
    }

    #[test]
    fn a_missing_route_is_a_message_on_a_healthy_node() {
        let n = node_with_routes(Some(routes_status(&[("n2", true), ("n3", false)], 30)));
        assert_eq!(n.status, NodeStatus::Healthy);
        assert_eq!(
            n.message.as_deref(),
            Some("Routes missing to n3 (20.3.0.0/16 via 192.168.1.13)")
        );
    }

    #[test]
    fn a_stale_route_status_is_a_message() {
        let n = node_with_routes(Some(routes_status(&[("n2", true)], 600)));
        assert_eq!(n.status, NodeStatus::Healthy);
        assert_eq!(
            n.message.as_deref(),
            Some("Routes last checked 10m ago: check skate-routes.timer")
        );
        // at the threshold the status is still fresh
        let n = node_with_routes(Some(routes_status(&[("n2", true)], ROUTES_STALE_SECS)));
        assert_eq!(n.message, None);
    }

    #[test]
    fn a_missing_or_unreadable_route_status_is_a_message() {
        let n = node_with_routes(Some(RoutesReport::Missing));
        assert_eq!(n.status, NodeStatus::Healthy);
        assert!(n.message.unwrap().starts_with("Routes status missing"));
        let n = node_with_routes(Some(RoutesReport::Unreadable {
            error: "bad json".into(),
        }));
        assert_eq!(
            n.message.as_deref(),
            Some("Routes status unreadable: bad json")
        );
    }

    #[test]
    fn an_old_skatelet_without_route_status_gives_no_message() {
        // system info JSON from a skatelet before node-route-heartbeat: no `routes` field
        let mut json = serde_json::to_value(SystemInfo::default()).unwrap();
        json.as_object_mut().unwrap().remove("routes");
        let si: SystemInfo = serde_json::from_value(json).unwrap();
        assert_eq!(si.routes, None);
        let n = node_with_routes(si.routes);
        assert_eq!(n.status, NodeStatus::Healthy);
        assert_eq!(n.message, None);
    }

    #[test]
    fn route_warnings_follow_the_unhealthy_reason() {
        let mut info = HostInfo {
            node_name: "n1".into(),
            skatelet_version: Some("1.0.0".into()),
            system_info: Some(SystemInfo {
                cordoned: true,
                routes: Some(routes_status(&[("n2", false)], 30)),
                ..Default::default()
            }),
            ..Default::default()
        };
        let n: NodeState = info.clone().into();
        assert_eq!(n.status, NodeStatus::Unhealthy);
        assert_eq!(
            n.message.as_deref(),
            Some("Node is cordoned. Routes missing to n2 (20.2.0.0/16 via 192.168.1.12)")
        );
        info.system_info.as_mut().unwrap().cordoned = false;
        assert_eq!(NodeState::from(info).status, NodeStatus::Healthy);
    }

    #[test]
    fn os_release_names_the_os_for_people() {
        let pretty = OsRelease::from_str(
            "NAME=\"Fedora Linux\"\nVARIANT_ID=coreos\nPRETTY_NAME=\"Fedora CoreOS 41.20241215.3.0\"\n",
        );
        assert_eq!(
            pretty.display_name().as_deref(),
            Some("Fedora CoreOS 41.20241215.3.0")
        );
        assert_eq!(
            OsRelease::from_str("NAME='Debian'\n")
                .display_name()
                .as_deref(),
            Some("Debian")
        );
        assert_eq!(OsRelease::from_str("ID=x\n").display_name(), None);
    }

    #[test]
    fn admin_host_info_reports_the_machine_id() {
        let os_release = general_purpose::STANDARD.encode("NAME=\"Ubuntu\"\nVARIANT_ID=\n");
        let stdout = format!(
            "hostname=host-1\nmachineid=0123456789abcdef0123456789abcdef\narch=x86_64\nos=Linux\nosrelease={os_release}\nskatelet=v1.2.0\npodman=5.2.1\novs=\n"
        );
        let info = parse_admin_host_info("n1", &stdout).unwrap();
        assert_eq!(info.node_name, "n1");
        assert_eq!(info.hostname, "host-1");
        assert_eq!(info.machine_id, "0123456789abcdef0123456789abcdef");
        assert_eq!(info.platform.arch, "x86_64");
        assert_eq!(info.platform.distribution, Distribution::Ubuntu);
        assert_eq!(info.skatelet_version.as_deref(), Some("1.2.0"));
        assert_eq!(info.podman_version.as_deref(), Some("5.2.1"));
        assert_eq!(info.ovs_version, None);
    }

    fn facts_event() -> Response {
        Response::Event {
            data: serde_json::json!({
                HOST_FACTS_EVENT: HostFacts {
                    hostname: "host-1".into(),
                    machine_id: "0123456789abcdef0123456789abcdef".into(),
                    arch: "aarch64".into(),
                    os: "linux".into(),
                    os_release: "NAME=\"Ubuntu\"\nVARIANT_ID=\n".into(),
                    skatelet_version: "v0.2.0".into(),
                    podman_version: Some("5.2.1".into()),
                    ovs_version: None,
                }
            }),
        }
    }

    #[tokio::test]
    async fn info_uses_get_info_and_host_facts() {
        let sys = serde_json::to_string(&SystemInfo {
            num_cpus: 4,
            cordoned: true,
            ..Default::default()
        })
        .unwrap();
        let t = MockTransport::with_responses(&[
            facts_event(),
            Response::Stdout {
                data: format!("{}\n", sys),
            },
            ok(),
        ]);
        let info = gateway_host_info(&t, "deploy", "n1", &InfoScope::everything())
            .await
            .unwrap();
        assert_eq!(
            sent_request(&t),
            Request::GetInfo {
                scope: crate::skatelet::protocol::InfoScope::everything()
            }
        );
        assert_eq!(info.node_name, "n1");
        assert_eq!(info.hostname, "host-1");
        assert_eq!(info.machine_id, "0123456789abcdef0123456789abcdef");
        assert_eq!(info.platform.arch, "aarch64");
        assert_eq!(info.platform.distribution, Distribution::Ubuntu);
        assert_eq!(info.skatelet_version.as_deref(), Some("0.2.0"));
        assert_eq!(info.podman_version.as_deref(), Some("5.2.1"));
        assert_eq!(info.ovs_version, None);
        // no PRETTY_NAME, so NAME
        assert_eq!(info.os_name.as_deref(), Some("Ubuntu"));
        let sys = info.system_info.unwrap();
        assert_eq!(sys.num_cpus, 4);
        assert!(sys.cordoned);
        assert_eq!(sys.platform.arch, "aarch64");
    }

    #[tokio::test]
    async fn info_failed_status_is_an_error() {
        let t = MockTransport::with_responses(&[failed("database locked")]);
        let err = gateway_host_info(&t, "deploy", "n1", &InfoScope::everything())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("database locked"));
    }

    #[tokio::test]
    async fn node_details_use_their_own_request() {
        let details = serde_json::to_string(&NodeDetails {
            uptime_secs: 90,
            kernel_version: Some("6.8.0".to_string()),
            ..Default::default()
        })
        .unwrap();
        let t = MockTransport::with_responses(&[
            Response::Stdout {
                data: format!("{details}\n"),
            },
            ok(),
        ]);
        let got = gateway_node_details(&t, "deploy").await.unwrap();
        assert_eq!(sent_request(&t), Request::GetNodeDetails {});
        assert_eq!(got.uptime_secs, 90);
        assert_eq!(got.kernel_version.as_deref(), Some("6.8.0"));
    }

    #[tokio::test]
    async fn an_older_gateway_rejects_the_node_details_request() {
        let t = MockTransport::with_responses(&[Response::Status {
            success: false,
            error: Some("unknown variant `get-node-details`".to_string()),
        }]);
        let err = gateway_node_details(&t, "deploy").await.unwrap_err();
        assert!(err.to_string().contains("node details"), "{err}");
    }

    #[tokio::test]
    async fn info_asks_only_for_its_scope_and_returns_a_rejection() {
        let scope = InfoScope::listing(ResourceType::Secret);
        let t = MockTransport::with_responses(&[
            facts_event(),
            Response::Stdout {
                data: format!(
                    "{}\n",
                    serde_json::to_string(&SystemInfo::default()).unwrap()
                ),
            },
            ok(),
        ]);
        gateway_host_info(&t, "deploy", "n1", &scope).await.unwrap();
        assert_eq!(
            sent_request(&t),
            Request::GetInfo {
                scope: scope.clone()
            }
        );

        // an older gateway refuses the scoped request: the error is returned, once
        let t = MockTransport::with_responses(&[Response::Status {
            success: false,
            error: Some("unknown field `scope`".to_string()),
        }]);
        let err = gateway_host_info(&t, "deploy", "n1", &scope)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
        assert_eq!(t.calls().len(), 1, "no retry");
    }

    #[tokio::test]
    async fn info_without_host_facts_is_an_error() {
        let t = MockTransport::with_responses(&[Response::Stdout { data: "{}".into() }, ok()]);
        let err = gateway_host_info(&t, "deploy", "n1", &InfoScope::everything())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("host facts"));
    }

    #[tokio::test]
    async fn applies_and_deletes_share_one_gateway_session() {
        let ok = Response::Status {
            success: true,
            error: None,
        };
        let t = MockTransport::with_events(vec![
            ChannelEvent::Stdout(crate::test_helpers::ssh_mocks::response_bytes(
                &[ok.clone()],
            )),
            ChannelEvent::Stdout(crate::test_helpers::ssh_mocks::response_bytes(
                &[ok.clone()],
            )),
            ChannelEvent::Stdout(crate::test_helpers::ssh_mocks::response_bytes(&[ok])),
        ]);
        let conn = GatewayPool::new("deploy", 1);
        gateway_apply(&t, &conn, MANIFEST, None).await.unwrap();
        gateway_apply(&t, &conn, MANIFEST, None).await.unwrap();
        gateway_remove_by_manifest(&t, &conn, MANIFEST)
            .await
            .unwrap();
        assert_eq!(t.calls().len(), 1);
    }
}
