use crate::config::{Cluster, Node};
use crate::gateway_session::{
    ChannelEvent, ExecChannel, ExecTransport, GatewaySession, exec_with_stdin,
};
use crate::github;
use crate::skate::{Distribution, Platform};
use crate::skatelet::SystemInfo;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::{HOST_FACTS_EVENT, HostFacts, Request};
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
use semver::Version;
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::fmt;
use std::fmt::{Debug, Formatter};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::mpsc;
use zeroize::Zeroizing;

// TODO - move this to a config file
const FALLBACK_SKATELET_VERSION: &str = "v0.1.55";

/// Operations on one node.
///
/// Deploy-path operations (`apply_resource`, `remove_resource*`,
/// `get_node_system_info(Redacted)`) go through the skatelet gateway protocol (see
/// `gateway_session`). The `*_admin` operations, `get_node_bootstrap_info`,
/// `get_node_system_info(Include)` and the raw `execute*` calls run `sudo` directly and
/// are for node administration only.
#[async_trait]
pub trait NodeClient: Send + Sync {
    /// `Redacted` asks the gateway; `Include` (Secret propagation) is an admin call.
    async fn get_node_system_info(
        &self,
        secret_values: SecretValues,
    ) -> Result<HostInfo, Box<dyn Error>>;
    /// Admin path: host info for provisioning and upgrades. Works before skatelet is
    /// installed, in which case `skatelet_version` is `None`. Runs without sudo, so
    /// `system_info` is always `None`.
    async fn get_node_bootstrap_info(&self) -> Result<HostInfo, Box<dyn Error>>;
    async fn install_skatelet(&self, platform: Platform) -> Result<(), Box<dyn Error>>;
    /// Admin path: stages the skatelet binary and the node spec, then runs one
    /// password-authenticated sudo elevation that verifies and installs the binary and
    /// runs `skatelet admin setup`. See `admin_session`.
    async fn admin_provision(
        &self,
        binary: &[u8],
        spec_json: &[u8],
        password: &Zeroizing<String>,
    ) -> Result<(), Box<dyn Error>>;
    async fn apply_resource(&self, manifest: &str) -> Result<(String, String), Box<dyn Error>>;
    /// Admin path: `sudo skatelet apply -`, for the admin-only `skate` namespace.
    async fn apply_resource_admin(
        &self,
        manifest: &str,
    ) -> Result<(String, String), Box<dyn Error>>;
    async fn remove_resource(
        &self,
        resource_type: ResourceType,
        name: &str,
        namespace: &str,
    ) -> Result<(String, String), Box<dyn Error>>;
    async fn remove_resource_by_manifest(
        &self,
        manifest: &str,
    ) -> Result<(String, String), Box<dyn Error>>;
    /// Admin path: `sudo skatelet delete -`, for the admin-only `skate` namespace.
    async fn remove_resource_by_manifest_admin(
        &self,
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
    async fn logs(
        &self,
        kind: &str,
        name: &str,
        namespace: &str,
        follow: bool,
        tail: i32,
    ) -> Result<(), Box<dyn Error>>;
    async fn execute_stdout(
        &self,
        cmd: &str,
        print_command: bool,
        prefix_output: bool,
    ) -> Result<(), Box<dyn Error>>;
    async fn execute_to_sender(
        &self,
        cmd: &str,
        sender: mpsc::Sender<String>,
    ) -> Result<(), Box<dyn Error>>;
    async fn execute(&self, cmd: &str, print_cmd: bool) -> Result<String, Box<dyn Error>>;
    fn node_name(&self) -> String;
    async fn connect(n: &Node) -> Result<Self, NodeClientError>
    where
        Self: Sized;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SecretValues {
    #[default]
    Redacted,
    Include,
}

#[derive(Clone)]
pub struct RealSsh {
    pub node_name: String,
    /// The SSH user, sent as the deployer id on gateway sessions.
    pub user: String,
    pub client: Client,
    /// Separate administrator SSH session used only by admin operations.
    pub admin_client: Option<Client>,
}

struct SshExecChannel(russh::Channel<russh::client::Msg>);

#[async_trait]
impl ExecChannel for SshExecChannel {
    async fn write_stdin(&mut self, data: &[u8]) -> anyhow::Result<()> {
        Ok(self.0.data(data).await?)
    }

    async fn close_stdin(&mut self) -> anyhow::Result<()> {
        Ok(self.0.eof().await?)
    }

    async fn next_event(&mut self) -> Option<ChannelEvent> {
        loop {
            match self.0.wait().await? {
                ChannelMsg::Data { data } => return Some(ChannelEvent::Stdout(data.to_vec())),
                ChannelMsg::ExtendedData { data, ext: 1 } => {
                    return Some(ChannelEvent::Stderr(data.to_vec()));
                }
                ChannelMsg::ExitStatus { exit_status } => {
                    return Some(ChannelEvent::Exit(exit_status));
                }
                _ => {}
            }
        }
    }
}

#[async_trait]
impl ExecTransport for RealSsh {
    async fn open_exec(&self, command: &str) -> anyhow::Result<Box<dyn ExecChannel>> {
        let ch = self.client.get_channel().await?;
        ch.exec(true, command).await?;
        Ok(Box::new(SshExecChannel(ch)))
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
    deployer_id: &str,
    manifest: &str,
) -> Result<(String, String), Box<dyn Error>> {
    let out = GatewaySession::new(transport, deployer_id)
        .collect(Request::Apply {
            manifest: manifest.to_string(),
            prune: false,
        })
        .await
        .map_err(|e| anyhow!("failed to apply resource: {}", e))?;
    Ok((out.stdout.trim().to_string(), out.stderr.trim().to_string()))
}

/// Deploy path: deletes one resource by kind, name and namespace through the gateway.
pub(crate) async fn gateway_remove(
    transport: &dyn ExecTransport,
    deployer_id: &str,
    node_name: &str,
    resource_type: ResourceType,
    name: &str,
    namespace: &str,
) -> Result<(String, String), Box<dyn Error>> {
    let out = GatewaySession::new(transport, deployer_id)
        .collect(Request::Delete {
            manifest: None,
            kind: Some(resource_type.to_string().to_lowercase()),
            name: Some(name.to_string()),
            namespace: Some(namespace.to_string()),
        })
        .await
        .map_err(|e| anyhow!("{} - failed to remove resource: {}", node_name, e))?;
    Ok((out.stdout, out.stderr))
}

/// Deploy path: deletes the resources in a manifest through the gateway.
pub(crate) async fn gateway_remove_by_manifest(
    transport: &dyn ExecTransport,
    deployer_id: &str,
    manifest: &str,
) -> Result<(String, String), Box<dyn Error>> {
    let out = GatewaySession::new(transport, deployer_id)
        .collect(Request::Delete {
            manifest: Some(manifest.to_string()),
            kind: None,
            name: None,
            namespace: None,
        })
        .await
        .map_err(|e| anyhow!("failed to remove resource: {}", e))?;
    Ok((out.stdout, out.stderr))
}

/// Deploy path: host info from the gateway's `GetInfo` (Secret values redacted).
pub(crate) async fn gateway_host_info(
    transport: &dyn ExecTransport,
    deployer_id: &str,
    node_name: &str,
) -> Result<HostInfo, Box<dyn Error>> {
    let out = GatewaySession::new(transport, deployer_id)
        .collect(Request::GetInfo)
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
        platform: Platform {
            arch: facts.arch,
            distribution: Distribution::from_dist_variant(&os_release.name, &os_release.variant_id),
        },
        skatelet_version: non_empty(Some(strip_v(&facts.skatelet_version))),
        system_info: Some(system_info),
        podman_version: non_empty(facts.podman_version),
        ovs_version: non_empty(facts.ovs_version),
    })
}

pub(crate) async fn gateway_cordon(
    t: &dyn ExecTransport,
    id: &str,
    cordon: bool,
) -> Result<(), Box<dyn Error>> {
    GatewaySession::new(t, id)
        .collect(if cordon {
            Request::Cordon
        } else {
            Request::Uncordon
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
pub(crate) async fn gateway_logs(
    t: &dyn ExecTransport,
    id: &str,
    kind: &str,
    name: &str,
    namespace: &str,
    follow: bool,
    tail: i32,
) -> Result<(), Box<dyn Error>> {
    let mut callback = |out| match out {
        crate::gateway_session::GatewayOutput::Stdout(s) => print!("{}", s),
        crate::gateway_session::GatewayOutput::Stderr(s) => eprint!("{}", s),
        crate::gateway_session::GatewayOutput::Event(_) => {}
    };
    GatewaySession::new(t, id)
        .run(
            Request::Logs {
                kind: kind.into(),
                name: name.into(),
                namespace: namespace.into(),
                follow,
                tail: (tail > 0).then_some(tail as u32),
            },
            &mut callback,
        )
        .await
        .map_err(|e| anyhow!("{}", e))?;
    Ok(())
}

fn admin_result(
    what: &str,
    out: crate::gateway_session::ExecOutput,
) -> Result<(String, String), Box<dyn Error>> {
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

pub(crate) const ADMIN_APPLY_COMMAND: &str = "sudo skatelet apply -";
pub(crate) const ADMIN_DELETE_COMMAND: &str = "sudo skatelet delete -";

/// Admin path: `sudo skatelet apply -` with the manifest on stdin.
pub(crate) async fn admin_apply(
    transport: &dyn ExecTransport,
    manifest: &str,
) -> Result<(String, String), Box<dyn Error>> {
    let out = exec_with_stdin(transport, ADMIN_APPLY_COMMAND, manifest.as_bytes()).await?;
    admin_result("apply resource", out)
}

/// Admin path: `sudo skatelet delete -` with the manifest on stdin.
pub(crate) async fn admin_remove_by_manifest(
    transport: &dyn ExecTransport,
    manifest: &str,
) -> Result<(String, String), Box<dyn Error>> {
    let out = exec_with_stdin(transport, ADMIN_DELETE_COMMAND, manifest.as_bytes()).await?;
    admin_result("remove resource", out)
}

/// The latest skatelet release for `platform`: its version and archive URL.
pub(crate) async fn skatelet_release_url(
    platform: &Platform,
) -> Result<(Version, String), Box<dyn Error>> {
    let github_client = github::Client::new();
    let resp = github_client.get_latest_release().await?;

    let version = match resp.version() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("ERROR: failed to get skatelet version: {}", e);
            eprintln!(
                "ERROR: falling back to version {}",
                FALLBACK_SKATELET_VERSION
            );
            Version::parse(FALLBACK_SKATELET_VERSION.strip_prefix('v').unwrap())?
        }
    };

    let download_url = match resp.find_skatelet_archive(platform) {
        Some(url) => url,
        None => {
            eprintln!("ERROR: failed to find skatelet archive for platform");
            eprintln!("ERROR: falling back to blind url download");

            let (dl_arch, dl_os, dl_gnu) = platform.arch_as_linux_target_triple();
            format!(
                "https://github.com/skateco/skate/releases/download/v{version}/skatelet-{dl_arch}-{dl_os}-{dl_gnu}.tar.gz"
            )
        }
    };

    Ok((version, download_url))
}

impl Debug for RealSsh {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshClient")
            .field("node_name", &self.node_name)
            .finish()
    }
}

pub struct NodeClients {
    pub clients: Vec<Box<dyn NodeClient>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct HostInfo {
    pub node_name: String,
    pub hostname: String,
    pub platform: Platform,
    pub skatelet_version: Option<String>,
    pub system_info: Option<SystemInfo>,
    pub podman_version: Option<String>,
    pub ovs_version: Option<String>,
}

impl From<HostInfo> for NodeState {
    fn from(val: HostInfo) -> Self {
        let (status, message) = match val.healthy() {
            Ok(_) => (NodeStatus::Healthy, None),
            Err(errs) => (NodeStatus::Unhealthy, Some(errs.join(". ").to_string())),
        };
        NodeState {
            node_name: val.node_name.to_string(),
            status,
            message,
            host_info: Some(val),
        }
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
            errs.push("Node is cordoned".to_string());
        }
        if errs.is_empty() {
            return Ok(());
        }
        Err(errs)
    }
}

impl RealSsh {
    fn admin_transport(&self) -> Self {
        let mut transport = self.clone();
        if let Some(client) = &self.admin_client {
            transport.client = client.clone();
        }
        transport
    }

    /// Admin path: host info via a shell script. With `system_info` set it also runs
    /// `sudo skatelet system info` (`Some(true)` includes Secret values); with `None` it
    /// runs nothing under sudo. Tolerates skatelet not being installed yet.
    async fn admin_host_info(&self, system_info: Option<bool>) -> Result<HostInfo, Box<dyn Error>> {
        let system_info_command = match system_info {
            Some(true) => "sudo skatelet system info --include-secret-values",
            Some(false) => "sudo skatelet system info",
            None => "true",
        };
        let command = r#"
hostname > /tmp/hostname-$$ &
arch > /tmp/arch-$$ &
uname -s > /tmp/os-$$ &
skatelet -V|awk '{print $NF}' > /tmp/skatelet-$$ &
podman --version|awk '{print $NF}' > /tmp/podman-$$ &
SYSTEM_INFO_COMMAND|base64 -w0 > /tmp/sys-$$ &
ovs-vsctl --version|head -1| awk '{print $NF}' > /tmp/ovs-$$ &

wait;

echo hostname="$(cat /tmp/hostname-$$)";
echo arch="$(cat /tmp/arch-$$)";
echo os="$(cat /tmp/os-$$)";
echo osrelease="$(cat /etc/os-release|base64 -w0)";
echo skatelet="$(cat /tmp/skatelet-$$)";
echo podman="$(cat /tmp/podman-$$)";
echo sys="$(cat /tmp/sys-$$)";
echo ovs="$(cat /tmp/ovs-$$)";
"#;
        let command = command.replace("SYSTEM_INFO_COMMAND", system_info_command);

        let result = self.client.execute(&command).await?;

        if result.exit_status > 0 {
            let mut errlines = result.stderr.lines();
            return Err(anyhow!(errlines.join("\n")).into());
        }
        let lines = result.stdout.split("\n");
        let mut host_info = HostInfo {
            node_name: self.node_name.clone(),
            hostname: "".to_string(),
            platform: Platform {
                arch: "".to_string(),
                distribution: Distribution::Unknown,
            },
            skatelet_version: None,
            system_info: None,
            podman_version: None,
            ovs_version: None,
        };
        let mut arch: Option<String> = None;
        for line in lines {
            if let Some((k, v)) = line.split_once('=') {
                match k {
                    "hostname" => host_info.hostname = v.to_string(),
                    "arch" => arch = Some(v.to_string()),
                    "osrelease" => {
                        let v = general_purpose::STANDARD.decode(v)?;
                        let os_release = OsRelease::from_str(String::from_utf8_lossy(&v).as_ref());
                        host_info.platform.distribution = Distribution::from_dist_variant(
                            &os_release.name,
                            &os_release.variant_id,
                        );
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
                    "sys" => {
                        if !v.is_empty() {
                            let v = general_purpose::STANDARD.decode(v)?;
                            let sys_info = serde_json::from_slice(&v)?;
                            host_info.system_info = sys_info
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

        if let Some(arch) = &arch {
            host_info.platform.arch = arch.clone();
            host_info.system_info = host_info.system_info.map(|mut sys_info| {
                sys_info.platform.arch = arch.clone();
                sys_info
            })
        }

        if system_info.is_some()
            && host_info.skatelet_version.is_some()
            && host_info.system_info.is_none()
        {
            return Err(anyhow!(
                "skatelet installed ({}) but failed to return system info",
                host_info.skatelet_version.unwrap()
            )
            .into());
        }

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

    fn print_crypto_vec(
        self: &RealSsh,
        data: &CryptoVec,
        prefix_output: bool,
        prev_last_char: char,
    ) -> char {
        let binding = data.to_vec();
        let s = String::from_utf8_lossy(&binding);
        if prefix_output && prev_last_char == '\n' {
            print!("{} | {}", self.node_name, s);
        } else {
            print!("{}", s);
        }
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
}

impl OsRelease {
    fn from_str(s: &str) -> OsRelease {
        let mut name = "".to_string();
        let mut variant_id = "".to_string();
        for line in s.lines() {
            if let Some((k, v)) = line.split_once('=') {
                match k {
                    "NAME" => name = v.to_string(),
                    "VARIANT_ID" => variant_id = v.to_string(),
                    _ => {}
                }
            }
        }
        OsRelease { name, variant_id }
    }
}

#[async_trait]
impl NodeClient for RealSsh {
    fn node_name(&self) -> String {
        self.node_name.clone()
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

        let result = tokio::time::timeout(
            timeout,
            Client::connect(
                (&*node.host, node.port.unwrap_or(22)),
                node.user.clone().unwrap_or(String::from("")).as_str(),
                auth_method,
                ServerCheckMethod::NoCheck,
            ),
        )
        .await;

        let result: Result<_, Box<dyn Error>> = match result {
            Ok(r2) => r2.map_err(|e| e.into()),
            _ => Err(anyhow!("timeout").into()),
        };

        let ssh_client = result.map_err(|e| NodeClientError {
            node_name: node.name.clone(),
            error: e.to_string(),
        })?;

        Ok(RealSsh {
            node_name: node.name.clone(),
            user: node.user.clone().unwrap_or_default(),
            client: ssh_client,
            admin_client: None,
        })
    }

    async fn get_node_system_info(
        &self,
        secret_values: SecretValues,
    ) -> Result<HostInfo, Box<dyn Error>> {
        match secret_values {
            SecretValues::Redacted => gateway_host_info(self, &self.user, &self.node_name).await,
            SecretValues::Include => self.admin_transport().admin_host_info(Some(true)).await,
        }
    }

    async fn get_node_bootstrap_info(&self) -> Result<HostInfo, Box<dyn Error>> {
        self.admin_transport().admin_host_info(None).await
    }

    async fn install_skatelet(&self, platform: Platform) -> Result<(), Box<dyn Error>> {
        let (version, download_url) = skatelet_release_url(&platform).await?;

        println!("installing skatelet version {}", version);

        let cmd = format!(
            "cd /tmp && wget {} -O skatelet.tar.gz && tar -xvf ./skatelet.tar.gz && chmod +x skatelet && sudo mv skatelet /usr/local/bin",
            download_url
        );
        self.execute_stdout(&cmd, true, true).await?;

        Ok(())
    }
    async fn admin_provision(
        &self,
        binary: &[u8],
        spec_json: &[u8],
        password: &Zeroizing<String>,
    ) -> Result<(), Box<dyn Error>> {
        crate::admin_session::admin_provision(
            &self.admin_transport(),
            &self.node_name,
            binary,
            spec_json,
            password,
        )
        .await
    }

    async fn apply_resource(&self, manifest: &str) -> Result<(String, String), Box<dyn Error>> {
        gateway_apply(self, &self.user, manifest).await
    }
    async fn apply_resource_admin(
        &self,
        manifest: &str,
    ) -> Result<(String, String), Box<dyn Error>> {
        admin_apply(&self.admin_transport(), manifest).await
    }
    async fn remove_resource(
        &self,
        resource_type: ResourceType,
        name: &str,
        namespace: &str,
    ) -> Result<(String, String), Box<dyn Error>> {
        gateway_remove(
            self,
            &self.user,
            &self.node_name,
            resource_type,
            name,
            namespace,
        )
        .await
    }
    async fn remove_resource_by_manifest(
        &self,
        manifest: &str,
    ) -> Result<(String, String), Box<dyn Error>> {
        gateway_remove_by_manifest(self, &self.user, manifest).await
    }
    async fn remove_resource_by_manifest_admin(
        &self,
        manifest: &str,
    ) -> Result<(String, String), Box<dyn Error>> {
        admin_remove_by_manifest(&self.admin_transport(), manifest).await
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
        kind: &str,
        name: &str,
        namespace: &str,
        follow: bool,
        tail: i32,
    ) -> Result<(), Box<dyn Error>> {
        gateway_logs(self, &self.user, kind, name, namespace, follow, tail).await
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
    async fn execute_stdout(
        self: &RealSsh,
        cmd: &str,
        print_command: bool,
        prefix_output: bool,
    ) -> Result<(), Box<dyn Error>> {
        if print_command {
            cmd.lines()
                .for_each(|l| println!("{} | > {}", self.node_name, l.green()));
        }

        let mut ch = self.client.get_channel().await?;
        ch.exec(true, cmd).await?;

        let mut result: Option<_> = None;
        let mut last_char = '\n';

        while let Some(msg) = ch.wait().await {
            //dbg!(&msg);
            match msg {
                // If we get data, add it to the buffer
                ChannelMsg::Data { ref data } => {
                    last_char = self.print_crypto_vec(data, prefix_output, last_char);
                }
                ChannelMsg::ExtendedData { ref data, ext } => {
                    if ext == 1 {
                        last_char = self.print_crypto_vec(data, prefix_output, last_char);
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
    pub(crate) fn with_cluster_defaults(&self, cluster: &Cluster) -> Node {
        Node {
            name: self.name.clone(),
            host: self.host.clone(),
            peer_host: self.peer_host.clone(),
            subnet_cidr: self.subnet_cidr.clone(),
            port: self.port.or(Some(22)),
            user: self.user.clone().or(cluster.default_user.clone()),
            key: self.key.clone().or(cluster.default_key.clone()),
            admin_user: self.admin_user.clone(),
            admin_key: self.admin_key.clone(),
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
        secret_values: SecretValues,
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
    fn admin_credential_selection_prefers_node_then_cluster_and_falls_back_to_deploy() {
        let cluster = Cluster {
            name: "c".into(),
            admin_user: Some("admin".into()),
            admin_key: Some("/admin".into()),
            default_user: Some("deploy".into()),
            default_key: Some("/deploy".into()),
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

    /// Asserts the transport ran exactly one gateway session as `deploy` and returns
    /// its request.
    fn sent_request(t: &MockTransport) -> Request {
        let calls = t.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].command, "skatelet gateway-client --id deploy");
        assert!(calls[0].stdin_closed);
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
        let out = gateway_apply(&t, "deploy", MANIFEST).await.unwrap();
        assert_eq!(out, ("applied".into(), "warn".into()));
        assert_eq!(
            sent_request(&t),
            Request::Apply {
                manifest: MANIFEST.into(),
                prune: false
            }
        );
    }

    #[tokio::test]
    async fn new_gateway_operations_send_expected_requests_and_report_failures() {
        let t = MockTransport::with_responses(&[ok()]);
        gateway_cordon(&t, "deploy", true).await.unwrap();
        assert_eq!(sent_request(&t), Request::Cordon);

        let t = MockTransport::with_responses(&[failed("denied")]);
        assert!(
            gateway_cordon(&t, "deploy", false)
                .await
                .unwrap_err()
                .to_string()
                .contains("denied")
        );
        assert_eq!(sent_request(&t), Request::Uncordon);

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
            gateway_logs(&t, "deploy", kind, name, "ns", true, 5)
                .await
                .unwrap();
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
        let err = gateway_apply(&t, "deploy", MANIFEST).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("failed to apply resource: admission denied")
        );
    }

    #[tokio::test]
    async fn remove_by_kind_and_name_sends_delete() {
        let t = MockTransport::with_responses(&[ok()]);
        gateway_remove(&t, "deploy", "n1", ResourceType::Deployment, "web", "ns")
            .await
            .unwrap();
        assert_eq!(
            sent_request(&t),
            Request::Delete {
                manifest: None,
                kind: Some("deployment".into()),
                name: Some("web".into()),
                namespace: Some("ns".into()),
            }
        );
    }

    #[tokio::test]
    async fn remove_failed_status_is_an_error() {
        let t = MockTransport::with_responses(&[failed("no such resource")]);
        let err = gateway_remove(&t, "deploy", "n1", ResourceType::Pod, "p", "ns")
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
        gateway_remove_by_manifest(&t, "deploy", MANIFEST)
            .await
            .unwrap();
        assert_eq!(
            sent_request(&t),
            Request::Delete {
                manifest: Some(MANIFEST.into()),
                kind: None,
                name: None,
                namespace: None,
            }
        );
    }

    #[tokio::test]
    async fn remove_by_manifest_failed_status_is_an_error() {
        let t = MockTransport::with_responses(&[failed("reserved")]);
        let err = gateway_remove_by_manifest(&t, "deploy", MANIFEST)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("failed to remove resource: reserved")
        );
    }

    fn facts_event() -> Response {
        Response::Event {
            data: serde_json::json!({
                HOST_FACTS_EVENT: HostFacts {
                    hostname: "host-1".into(),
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
        let info = gateway_host_info(&t, "deploy", "n1").await.unwrap();
        assert_eq!(sent_request(&t), Request::GetInfo);
        assert_eq!(info.node_name, "n1");
        assert_eq!(info.hostname, "host-1");
        assert_eq!(info.platform.arch, "aarch64");
        assert_eq!(info.platform.distribution, Distribution::Ubuntu);
        assert_eq!(info.skatelet_version.as_deref(), Some("0.2.0"));
        assert_eq!(info.podman_version.as_deref(), Some("5.2.1"));
        assert_eq!(info.ovs_version, None);
        let sys = info.system_info.unwrap();
        assert_eq!(sys.num_cpus, 4);
        assert!(sys.cordoned);
        assert_eq!(sys.platform.arch, "aarch64");
    }

    #[tokio::test]
    async fn info_failed_status_is_an_error() {
        let t = MockTransport::with_responses(&[failed("database locked")]);
        let err = gateway_host_info(&t, "deploy", "n1").await.unwrap_err();
        assert!(err.to_string().contains("database locked"));
    }

    #[tokio::test]
    async fn info_without_host_facts_is_an_error() {
        let t = MockTransport::with_responses(&[Response::Stdout { data: "{}".into() }, ok()]);
        let err = gateway_host_info(&t, "deploy", "n1").await.unwrap_err();
        assert!(err.to_string().contains("host facts"));
    }

    #[tokio::test]
    async fn admin_apply_passes_manifest_on_stdin() {
        let t = MockTransport::with_events(vec![
            ChannelEvent::Stdout(b"ok\n".to_vec()),
            ChannelEvent::Exit(0),
        ]);
        let out = admin_apply(&t, MANIFEST).await.unwrap();
        assert_eq!(out.0, "ok");
        let call = &t.calls()[0];
        assert_eq!(call.command, "sudo skatelet apply -");
        assert_eq!(call.stdin, MANIFEST.as_bytes());
        assert!(call.stdin_closed);
    }

    #[tokio::test]
    async fn admin_apply_nonzero_exit_is_an_error() {
        let t = MockTransport::with_events(vec![
            ChannelEvent::Stderr(b"boom\n".to_vec()),
            ChannelEvent::Exit(2),
        ]);
        let err = admin_apply(&t, MANIFEST).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "failed to apply resource: exit code 2, boom"
        );
    }

    #[tokio::test]
    async fn admin_remove_passes_manifest_on_stdin() {
        let t = MockTransport::with_events(vec![ChannelEvent::Exit(0)]);
        admin_remove_by_manifest(&t, MANIFEST).await.unwrap();
        let call = &t.calls()[0];
        assert_eq!(call.command, "sudo skatelet delete -");
        assert_eq!(call.stdin, MANIFEST.as_bytes());
    }
}
