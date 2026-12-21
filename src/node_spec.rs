//! The declarative node specification (design.md D5).
//!
//! `skate create node` builds a [`NodeSpec`] on the client from the cluster config and
//! the node's detected platform, uploads it as JSON, and runs `skatelet admin setup`
//! against it in a single sudo elevation. Setup converges the node to the spec; see
//! `src/skatelet/admin/`.
//!
//! The spec carries content and names only. The node decides where each part lives
//! (`/etc/containers/...`, `/etc/systemd/system/...`), so a spec can't direct a write
//! outside the files setup manages. [`NodeSpec::validate`] checks every name and value
//! that setup passes to a command or uses in a path.

use crate::admission::policy::Policy;
use crate::config::{Cluster, Node};
use crate::oci;
use crate::skate::{Distribution, Platform};
use crate::storage::PinnedRegion;
use crate::util::{ImageTagFormat, RE_CIDR, RE_IP, split_container_image};
use crate::validation::dns1123_label;
use anyhow::{Context, anyhow, bail};
use base64::Engine;
use itertools::Itertools;
use k8s_openapi::api::apps::v1::DaemonSet;
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};

pub const NODE_SPEC_VERSION: u32 = 1;

/// The floor tested for userns=auto (design.md D1): Ubuntu 24.04 ships podman 4.9.3 on
/// kernel 6.8. Older versions are unsupported rather than known broken.
pub const PODMAN_VERSION_SEMVER_REQUEST: &str = ">=4.9.3";

/// The user that owns the subuid/subgid range podman's `--userns=auto` allocates from.
pub const USERNS_USER: &str = "containers";
/// Size of the `containers` range. Podman gives each auto pod 1024 IDs by default.
pub const USERNS_RANGE_SIZE: u64 = 1_000_000;

/// The Unix user and group used by deploy connections to reach the gateway socket.
pub const DEPLOY_USER: &str = "skate-deploy";
pub const DEPLOY_GROUP: &str = "skate-deploy";

const COREDNS_MANIFEST: &str = include_str!("../manifests/coredns.yaml");
const CONTAINERS_CONF: &str = include_str!("resources/containers.conf");
const NETAVARK_NETWORK: &str = include_str!("resources/podman-network-netavark.json");
const RSYSLOG_CONF: &str = include_str!("resources/10-skate.conf");
const KEEPALIVED_CONF: &str = include_str!("resources/keepalived.conf");
const SKATE_ROUTES_UNIT: &str = include_str!("resources/skate-routes.service");
const SKATE_ROUTES_TIMER: &str = include_str!("resources/skate-routes.timer");
const SKATE_GATEWAY_SOCKET: &str = include_str!("resources/skate-gateway.socket");
const SKATE_IPVSMON_SERVICE: &str = include_str!("resources/skate-ipvsmon.service");
const SKATE_IPVSMON_TIMER: &str = include_str!("resources/skate-ipvsmon.timer");
const SKATE_DNS_SERVICE: &str = include_str!("resources/skate-dns.service");
const SKATE_DNS_TIMER: &str = include_str!("resources/skate-dns.timer");
const SKATE_GATEWAY_SERVICE: &str = include_str!("resources/skate-gateway@.service");
const DEFAULT_POLICY: &str = include_str!("resources/default-policy.yaml");

const SSH_KEY_TYPES: &[&str] = &[
    "ssh-ed25519",
    "ssh-rsa",
    "ssh-dss",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

/// The address on every node where coredns answers pods.
pub const CLUSTER_DNS_IP: &str = "169.254.53.53";
pub const CLUSTER_DNS_INTERFACE: &str = "skate-dns";

const RESOLVED_DROPIN: &str = "[Resolve]\nDNS=127.0.0.1:5053#cluster.skate\n";
// no-resolv makes dnsmasq respect our localhost upstream; otherwise it sees localhost in
// /etc/resolv.conf and ignores ours
const DNSMASQ_DROPIN: &str = "server=/cluster.skate/127.0.0.1#5053\nno-resolv\ncache-size=0\nbind-dynamic\nexcept-interface=skate-dns\n";

fn policy_for_cluster(cluster: &Cluster) -> anyhow::Result<String> {
    if cluster
        .policy
        .as_ref()
        .is_none_or(|grants| grants.is_empty())
    {
        return Ok(DEFAULT_POLICY.to_string());
    }
    let mut policy = Policy::embedded_default("shipped default policy");
    if let Some(grants) = &cluster.policy {
        if grants.contains_key("skate") {
            bail!("cluster policy cannot override the reserved skate namespace grants");
        }
        if grants.contains_key("defaults") {
            bail!(
                "cluster policy cannot set defaults; unlisted namespaces must remain default-deny"
            );
        }
        policy.namespaces.extend(grants.clone());
    }
    let yaml = serde_yaml::to_string(&policy).context("failed to serialize node policy")?;
    Policy::parse(&yaml, "generated node policy")?;
    Ok(yaml)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeSpec {
    /// Format version, currently [`NODE_SPEC_VERSION`].
    pub version: u32,
    pub node_name: String,
    /// This node's host-network address.
    #[serde(default)]
    pub host: String,
    /// This node's peer-network address. Empty only for older serialized specs.
    #[serde(default)]
    pub peer_host: String,
    pub distribution: Distribution,
    pub packages: Packages,
    pub kernel_security: KernelSecurity,
    pub containers: Containers,
    /// Written to `/etc/containers/oci/hooks.d/<name>.json`.
    pub oci_hooks: Vec<OciHook>,
    /// Written to `/etc/containers/networks/<name>.json`.
    pub network: PodmanNetwork,
    pub dns: Dns,
    pub rsyslog: Rsyslog,
    /// Written to `/etc/keepalived/keepalived.conf`.
    pub keepalived_conf: String,
    /// Directories under `/var/lib/skate`, relative to it.
    pub skate_dirs: Vec<String>,
    pub userns: Userns,
    /// The cluster's pinned ID region, reserved in `/etc/subuid` and `/etc/subgid` as
    /// `skate-pinned:<base>:<size>`. `None` in specs from before PVCs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_id_region: Option<PinnedRegion>,
    /// Units to install, enable and start, in order.
    pub units: Vec<Unit>,
    /// Units to stop and disable if present (apparmor, firewalld).
    pub disable_units: Vec<String>,
    /// Content of `/etc/skate/policy.yaml`.
    pub policy: String,
    // An older CLI must not reset an explicitly configured source policy.
    pub ingress: crate::ingress_access::IngressAccess,
    /// The other nodes in the cluster.
    pub peers: Vec<Peer>,
    /// Images to pull if missing.
    pub images: Vec<String>,
    /// Deploy access (`skate-deploy` user/group and forced-command `authorized_keys`).
    #[serde(default)]
    pub deploy: Deploy,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageManager {
    Apt,
    Dnf,
    /// Packages come with the OS image (Fedora CoreOS).
    None,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Packages {
    pub manager: PackageManager,
    pub install: Vec<String>,
    /// Semver requirement the installed podman must meet, checked after installing.
    pub podman_version: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelSecurity {
    /// Tear down and purge apparmor (Ubuntu 24.04 apparmor breaks podman,
    /// https://bugs.launchpad.net/ubuntu/+source/libpod/+bug/2040483).
    pub purge_apparmor: bool,
    /// Set SELinux to permissive, now and in `/etc/selinux/config`.
    pub selinux_permissive: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Containers {
    /// Content of `/etc/containers/containers.conf`.
    pub containers_conf: String,
    /// Podman's network backend. A node on another backend is reset.
    pub network_backend: String,
    /// Set in skatelet's drop-in `/etc/containers/registries.conf.d/99-skate.conf`.
    pub unqualified_search_registries: Vec<String>,
    /// Set in the same drop-in.
    pub short_name_mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OciHook {
    pub name: String,
    pub hook: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PodmanNetwork {
    pub name: String,
    pub subnet_cidr: String,
    pub gateway: String,
    pub config: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dns {
    /// Content of `/etc/systemd/resolved.conf.d/skate.conf`.
    pub resolved_dropin: String,
    /// Content of `/etc/dnsmasq.d/skate.conf`.
    pub dnsmasq_dropin: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rsyslog {
    /// Content of `/etc/rsyslog.d/10-skate.conf`.
    pub config: String,
    /// Owner of the config, `/var/log/skate.log` and `/var/lib/rsyslog`; created if missing.
    pub user: String,
    pub group: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Userns {
    pub user: String,
    pub range_size: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unit {
    /// Unit name, eg `skate-routes.service`.
    pub name: String,
    /// Written to `/etc/systemd/system/<name>` when set. `None` for units the OS ships.
    pub content: Option<String>,
    pub enable: bool,
    /// Keep the unit active. An enabled unit that isn't kept active is a oneshot: setup
    /// runs it again (`systemctl restart`) when its file or its inputs change.
    pub start: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    pub node_name: String,
    pub host: String,
    pub subnet_cidr: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Deploy {
    pub user: Option<String>,
    pub group: Option<String>,
    pub keys: Vec<DeployKey>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeployKey {
    /// The deployer id bound to the key.
    pub id: String,
    pub public_key: String,
}

impl NodeSpec {
    /// The spec for `node` in `cluster` on `platform`.
    pub fn generate(cluster: &Cluster, node: &Node, platform: &Platform) -> anyhow::Result<Self> {
        let (manager, install, purge_apparmor, selinux_permissive, disable_units, short_name) =
            match platform.distribution {
                Distribution::Debian | Distribution::Raspbian | Distribution::Ubuntu => (
                    PackageManager::Apt,
                    vec!["podman", "keepalived", "zstd", "nftables"],
                    true,
                    false,
                    vec!["apparmor.service"],
                    None,
                ),
                Distribution::Fedora => (
                    PackageManager::Dnf,
                    vec!["podman", "keepalived", "zstd", "nftables"],
                    false,
                    true,
                    vec!["firewalld.service"],
                    Some("permissive"),
                ),
                Distribution::FedoraCoreOs => (
                    PackageManager::None,
                    vec![],
                    false,
                    true,
                    vec![],
                    Some("permissive"),
                ),
                Distribution::Unknown => bail!("unknown distribution"),
            };

        let network_backend = "netavark";
        let mut handlebars = crate::template::new();
        handlebars.register_escape_fn(handlebars::no_escape);
        let containers_conf = handlebars
            .render_template(
                CONTAINERS_CONF,
                &serde_json::json!({
                    "default_subnet": node.subnet_cidr,
                    "network_backend": network_backend,
                    "cluster_dns": CLUSTER_DNS_IP,
                }),
            )
            .context("failed to render containers.conf")?;

        // the gateway is .1; ip allocation starts at 10, reserving 1-9
        let gateway = node.subnet_cidr.split('.').take(3).join(".") + ".1";
        let network = NETAVARK_NETWORK
            .replace("%%subnet%%", &node.subnet_cidr)
            .replace("%%gateway%%", &gateway);
        let network: serde_json::Value =
            serde_json::from_str(&network).context("invalid netavark network template")?;

        let (coredns_image, coredns_tag) = coredns_image()?;
        if matches!(coredns_tag, ImageTagFormat::None) {
            bail!("coredns image tag not found");
        }

        let spec = NodeSpec {
            version: NODE_SPEC_VERSION,
            node_name: node.name.clone(),
            host: node.host.clone(),
            peer_host: node.peer_host.clone(),
            distribution: platform.distribution.clone(),
            packages: Packages {
                manager,
                install: install.into_iter().map(String::from).collect(),
                podman_version: PODMAN_VERSION_SEMVER_REQUEST.to_string(),
            },
            kernel_security: KernelSecurity {
                purge_apparmor,
                selinux_permissive,
            },
            containers: Containers {
                containers_conf,
                network_backend: network_backend.to_string(),
                unqualified_search_registries: vec!["docker.io".to_string()],
                short_name_mode: short_name.map(String::from),
            },
            oci_hooks: vec![
                skatelet_hook("skatelet-poststart", "poststart", oci::Stage::PostStart)?,
                skatelet_hook("skatelet-poststop", "poststop", oci::Stage::PostStop)?,
            ],
            network: PodmanNetwork {
                name: "skate".to_string(),
                subnet_cidr: node.subnet_cidr.clone(),
                gateway,
                config: network,
            },
            dns: Dns {
                resolved_dropin: RESOLVED_DROPIN.to_string(),
                dnsmasq_dropin: DNSMASQ_DROPIN.to_string(),
            },
            rsyslog: Rsyslog {
                config: RSYSLOG_CONF.to_string(),
                user: "syslog".to_string(),
                group: "adm".to_string(),
            },
            keepalived_conf: KEEPALIVED_CONF.to_string(),
            skate_dirs: [
                "ingress",
                "ingress/letsencrypt_storage",
                "dns",
                "keepalived",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            userns: Userns {
                user: USERNS_USER.to_string(),
                range_size: USERNS_RANGE_SIZE,
            },
            pinned_id_region: cluster.pinned_id_region,
            units: vec![
                Unit {
                    name: "podman-restart.service".to_string(),
                    content: None,
                    enable: true,
                    start: true,
                },
                Unit {
                    name: "skate-dns.service".to_string(),
                    content: Some(
                        SKATE_DNS_SERVICE
                            .replace("%%interface%%", CLUSTER_DNS_INTERFACE)
                            .replace("%%address%%", CLUSTER_DNS_IP),
                    ),
                    enable: true,
                    start: false,
                },
                Unit {
                    name: "skate-dns.timer".to_string(),
                    content: Some(SKATE_DNS_TIMER.to_string()),
                    enable: true,
                    start: true,
                },
                Unit {
                    name: "keepalived.service".to_string(),
                    content: None,
                    enable: true,
                    start: true,
                },
                Unit {
                    // A oneshot: enabled so it runs at boot, run each minute by
                    // skate-routes.timer, and run again by setup when the peers change.
                    name: "skate-routes.service".to_string(),
                    content: Some(SKATE_ROUTES_UNIT.to_string()),
                    enable: true,
                    start: false,
                },
                Unit {
                    name: "skate-routes.timer".to_string(),
                    content: Some(SKATE_ROUTES_TIMER.to_string()),
                    enable: true,
                    start: true,
                },
                Unit {
                    name: "skate-gateway.socket".to_string(),
                    content: Some(SKATE_GATEWAY_SOCKET.to_string()),
                    enable: true,
                    start: true,
                },
                Unit {
                    // Run by skate-ipvsmon.timer and started by skatelet when services or
                    // pods change.
                    name: "skate-ipvsmon.service".to_string(),
                    content: Some(SKATE_IPVSMON_SERVICE.to_string()),
                    enable: false,
                    start: false,
                },
                Unit {
                    name: "skate-ipvsmon.timer".to_string(),
                    content: Some(SKATE_IPVSMON_TIMER.to_string()),
                    enable: true,
                    start: true,
                },
                Unit {
                    // Template unit instantiated per connection by skate-gateway.socket (Accept=yes).
                    name: "skate-gateway@.service".to_string(),
                    content: Some(SKATE_GATEWAY_SERVICE.to_string()),
                    enable: false,
                    start: false,
                },
            ],
            disable_units: disable_units.into_iter().map(String::from).collect(),
            policy: policy_for_cluster(cluster)?,
            // Preserve disabled preferences in the local config, but keep the
            // node payload readable by releases predating ingress metrics.
            ingress: crate::ingress_access::IngressAccess {
                ranges: cluster.ingress.ranges.clone(),
                metrics: cluster.ingress.metrics.clone().filter(|m| m.enabled),
            },
            peers: cluster
                .nodes
                .iter()
                .filter(|n| n.name != node.name)
                .map(|n| Peer {
                    node_name: n.name.clone(),
                    host: n.peer_host.clone(),
                    subnet_cidr: n.subnet_cidr.clone(),
                })
                .collect(),
            images: vec![format!("{}{}", coredns_image, coredns_tag.to_suffix())],
            deploy: deploy_from_config(cluster, node)?,
        };
        spec.validate()?;
        Ok(spec)
    }

    /// The address other nodes reach this node at.
    pub fn node_address(&self) -> &str {
        if self.peer_host.is_empty() {
            &self.host
        } else {
            &self.peer_host
        }
    }

    /// Checks every name, path component and value that setup uses in a path or passes
    /// to a command. Setup refuses a spec that fails this before changing anything.
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.version != NODE_SPEC_VERSION {
            bail!(
                "unsupported node spec version {}, expected {}",
                self.version,
                NODE_SPEC_VERSION
            );
        }
        host_segment("node_name", &self.node_name)?;
        if !self.peer_host.is_empty() && !RE_IP.is_match(&self.peer_host) {
            bail!("peer_host must be a valid IPv4 address");
        }
        let (expect_manager, valid) = match self.distribution {
            Distribution::Debian | Distribution::Raspbian | Distribution::Ubuntu => {
                (PackageManager::Apt, true)
            }
            Distribution::Fedora => (PackageManager::Dnf, true),
            Distribution::FedoraCoreOs => (PackageManager::None, true),
            Distribution::Unknown => (PackageManager::None, false),
        };
        if !valid {
            bail!("unknown distribution");
        }
        if self.packages.manager != expect_manager {
            bail!(
                "package manager {:?} does not match distribution {}",
                self.packages.manager,
                self.distribution
            );
        }
        if self.packages.manager == PackageManager::None && !self.packages.install.is_empty() {
            bail!("packages to install but no package manager");
        }
        for p in &self.packages.install {
            package_name(p)?;
        }
        VersionReq::parse(&self.packages.podman_version)
            .map_err(|e| anyhow!("invalid packages.podman_version: {}", e))?;

        if self.containers.network_backend != "netavark" {
            bail!(
                "unsupported network backend {:?}, use netavark",
                self.containers.network_backend
            );
        }
        for r in &self.containers.unqualified_search_registries {
            registry(r)?;
        }
        if let Some(m) = &self.containers.short_name_mode
            && !["enforcing", "permissive", "disabled"].contains(&m.as_str())
        {
            bail!("invalid containers.short_name_mode {:?}", m);
        }

        let mut seen = BTreeSet::new();
        for h in &self.oci_hooks {
            file_stem("oci hook name", &h.name)?;
            if !seen.insert(&h.name) {
                bail!("duplicate oci hook {:?}", h.name);
            }
        }
        file_stem("network name", &self.network.name)?;
        if !RE_CIDR.is_match(&self.network.subnet_cidr) {
            bail!("invalid network subnet {:?}", self.network.subnet_cidr);
        }
        if !RE_IP.is_match(&self.network.gateway) {
            bail!("invalid network gateway {:?}", self.network.gateway);
        }

        account_name("rsyslog.user", &self.rsyslog.user)?;
        account_name("rsyslog.group", &self.rsyslog.group)?;
        account_name("userns.user", &self.userns.user)?;
        if self.userns.range_size == 0 {
            bail!("userns.range_size must be positive");
        }
        if let Some(region) = &self.pinned_id_region {
            region.validate()?;
        }

        for d in &self.skate_dirs {
            relative_path("skate_dirs", d)?;
        }

        let mut seen = BTreeSet::new();
        for u in &self.units {
            unit_name(&u.name)?;
            if !seen.insert(&u.name) {
                bail!("duplicate unit {:?}", u.name);
            }
        }
        for u in &self.disable_units {
            unit_name(u)?;
            if seen.contains(u) {
                bail!("unit {:?} is both enabled and disabled", u);
            }
        }

        crate::admission::Policy::parse(&self.policy, "node spec policy")?;

        for p in &self.peers {
            host_segment("peer node_name", &p.node_name)?;
            if p.node_name == self.node_name {
                bail!("node {:?} lists itself as a peer", p.node_name);
            }
            hostname("peer host", &p.host)?;
            if !RE_CIDR.is_match(&p.subnet_cidr) {
                bail!("invalid peer subnet {:?}", p.subnet_cidr);
            }
        }
        for i in &self.images {
            image(i)?;
        }

        if let Some(u) = &self.deploy.user {
            account_name("deploy.user", u)?;
        }
        if let Some(g) = &self.deploy.group {
            account_name("deploy.group", g)?;
        }
        for k in &self.deploy.keys {
            dns1123_label("deploy key id", &k.id)?;
            validate_ssh_public_key(&k.id, &k.public_key)?;
        }
        Ok(())
    }
}

/// Builds the [`Deploy`] section of the spec from `cluster` (and `node` overrides).
///
/// The node always uses `skate-deploy` as the Unix user and group. When `cluster.deploy_keys`
/// is non-empty, each entry's `public_key` is accepted either as inline SSH public key text
/// or as a path to a `.pub` file. When `cluster.deploy_keys` is empty, a single key is
/// derived from the deploy `default_key` (or `node.key` override) by reading `<key>.pub`,
/// with `id` set to the configured deploy user name (`node.user` / `cluster.default_user`,
/// falling back to `"skate-deploy"`).
fn deploy_from_config(cluster: &Cluster, node: &Node) -> anyhow::Result<Deploy> {
    let keys = if !cluster.deploy_keys.is_empty() {
        cluster
            .deploy_keys
            .iter()
            .map(|k| {
                Ok(DeployKey {
                    id: k.id.clone(),
                    public_key: resolve_public_key(&k.public_key)?,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?
    } else {
        let key_path = node
            .key
            .as_deref()
            .or(cluster.default_key.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match key_path {
            Some(path) => {
                let expanded = shellexpand::tilde(path).into_owned();
                let pub_path = if expanded.ends_with(".pub") {
                    expanded
                } else {
                    format!("{expanded}.pub")
                };
                let public_key = std::fs::read_to_string(&pub_path)
                    .with_context(|| {
                        format!(
                            "failed to read deploy public key {} (derived from default_key {:?}; configure deploy_keys in cluster config to specify keys explicitly)",
                            pub_path, path
                        )
                    })?
                    .trim()
                    .to_string();
                let id = node
                    .user
                    .as_deref()
                    .or(cluster.default_user.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(DEPLOY_USER)
                    .to_string();
                vec![DeployKey { id, public_key }]
            }
            None => vec![],
        }
    };
    Ok(Deploy {
        user: Some(DEPLOY_USER.to_string()),
        group: Some(DEPLOY_GROUP.to_string()),
        keys,
    })
}

fn resolve_public_key(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("deploy public key cannot be empty");
    }
    let is_inline_key = trimmed
        .split_ascii_whitespace()
        .next()
        .is_some_and(|tok| SSH_KEY_TYPES.contains(&tok));
    if is_inline_key {
        return Ok(trimmed.to_string());
    }
    let looks_like_path = trimmed.starts_with('/')
        || trimmed.starts_with("~/")
        || trimmed.starts_with("./")
        || trimmed.starts_with("../")
        || trimmed.ends_with(".pub")
        || (!trimmed.contains(char::is_whitespace) && std::path::Path::new(trimmed).exists());
    if looks_like_path {
        let expanded = shellexpand::tilde(trimmed).into_owned();
        let contents = std::fs::read_to_string(&expanded)
            .with_context(|| format!("failed to read deploy public key file {}", expanded))?;
        return Ok(contents.trim().to_string());
    }
    Ok(trimmed.to_string())
}

fn validate_ssh_public_key(id: &str, key: &str) -> anyhow::Result<()> {
    if key.is_empty() || key != key.trim() || key.bytes().any(|b| b < 0x20 || b == 0x7f) {
        bail!(
            "invalid public key for deploy key {:?}: empty, untrimmed, or contains control characters",
            id
        );
    }
    let mut parts = key.split_ascii_whitespace();
    let Some(key_type) = parts.next() else {
        bail!(
            "invalid public key for deploy key {:?}: missing key type",
            id
        );
    };
    if !SSH_KEY_TYPES.contains(&key_type) {
        bail!(
            "invalid public key for deploy key {:?}: unsupported key type {:?} (SSH options are not allowed)",
            id,
            key_type
        );
    }
    let Some(blob) = parts.next() else {
        bail!(
            "invalid public key for deploy key {:?}: missing base64 key material",
            id
        );
    };
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(blob)
        .with_context(|| format!("invalid base64 key data for deploy key {:?}", id))?;
    if decoded.is_empty() {
        bail!(
            "invalid public key for deploy key {:?}: empty key material",
            id
        );
    }
    Ok(())
}

fn skatelet_hook(name: &str, arg: &str, stage: oci::Stage) -> anyhow::Result<OciHook> {
    let hook = oci::HookConfig {
        version: "1.0.0".to_string(),
        hook: oci::Command {
            path: "/usr/local/bin/skatelet".to_string(),
            args: ["skatelet", "oci", arg].map(String::from).to_vec(),
        },
        when: oci::When {
            has_bind_mounts: None,
            annotations: Some(HashMap::from([(
                "io.container.manager".to_string(),
                "libpod".to_string(),
            )])),
            always: None,
            commands: None,
        },
        stages: vec![stage],
    };
    Ok(OciHook {
        name: name.to_string(),
        hook: serde_json::to_value(hook)?,
    })
}

pub fn coredns_image() -> anyhow::Result<(String, ImageTagFormat)> {
    let manifest: DaemonSet = serde_yaml::from_str(COREDNS_MANIFEST)?;
    let image = manifest
        .spec
        .and_then(|s| s.template.spec.and_then(|t| t.containers[0].image.clone()))
        .ok_or_else(|| anyhow!("failed to get coredns image"))?;
    Ok(split_container_image(&image))
}

/// Checks an installed podman version (`podman --version` output) against
/// [`PODMAN_VERSION_SEMVER_REQUEST`] or another requirement.
pub fn validate_podman_version_req(installed: &str, requirement: &str) -> anyhow::Result<()> {
    // HACK since I can't get the request to make semver accept the rc
    let version = installed.split('-').next().unwrap_or_default();
    let req = VersionReq::parse(requirement)?;
    let version = Version::parse(version).map_err(|e| {
        anyhow!(
            "failed to parse installed podman version {:?} (minimum {}): {}",
            installed,
            requirement,
            e
        )
    })?;
    if !req.matches(&version) {
        bail!(
            "installed podman version {} is below the minimum {}, see https://podman.io/docs/installation",
            installed,
            requirement
        );
    }
    Ok(())
}

fn host_segment(field: &str, v: &str) -> anyhow::Result<()> {
    if v.is_empty()
        || v.len() > 128
        || !v
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        bail!("invalid {}: {:?}", field, v);
    }
    Ok(())
}

fn package_name(v: &str) -> anyhow::Result<()> {
    let ok = v.len() <= 128
        && v.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && v.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-')
        });
    if !ok {
        bail!("invalid package name {:?}", v);
    }
    Ok(())
}

/// A user or group name: `[a-z_][a-z0-9_-]*`, at most 32 chars.
fn account_name(field: &str, v: &str) -> anyhow::Result<()> {
    let ok = !v.is_empty()
        && v.len() <= 32
        && v.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && v.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if !ok {
        bail!("invalid {} {:?}", field, v);
    }
    Ok(())
}

/// A file name without extension: `[a-z0-9][a-z0-9_-]*`.
fn file_stem(field: &str, v: &str) -> anyhow::Result<()> {
    let ok = v.len() <= 64
        && v.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && v.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if !ok {
        bail!("invalid {} {:?}", field, v);
    }
    Ok(())
}

pub fn unit_name(v: &str) -> anyhow::Result<()> {
    let Some((stem, ext)) = v.rsplit_once('.') else {
        bail!("invalid unit name {:?}", v);
    };
    let ok = v.len() <= 128
        && ["service", "socket", "timer", "target", "path"].contains(&ext)
        && stem.starts_with(|c: char| c.is_ascii_alphanumeric())
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'@' | b'.'))
        && !stem.contains("..");
    if !ok {
        bail!("invalid unit name {:?}", v);
    }
    Ok(())
}

/// A relative path whose components are plain names: no `..`, `.`, empty components,
/// NUL, or absolute path.
fn relative_path(field: &str, v: &str) -> anyhow::Result<()> {
    let ok = !v.is_empty()
        && v.split('/').all(|c| {
            !c.is_empty()
                && c != "."
                && c != ".."
                && c.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        });
    if !ok {
        bail!("invalid {} entry {:?}", field, v);
    }
    Ok(())
}

fn hostname(field: &str, v: &str) -> anyhow::Result<()> {
    let ok = !v.is_empty()
        && v.len() <= 253
        && v.starts_with(|c: char| c.is_ascii_alphanumeric())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    if !ok {
        bail!("invalid {} {:?}", field, v);
    }
    Ok(())
}

fn registry(v: &str) -> anyhow::Result<()> {
    let ok = !v.is_empty()
        && v.len() <= 253
        && v.starts_with(|c: char| c.is_ascii_alphanumeric())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'/'));
    if !ok {
        bail!("invalid registry {:?}", v);
    }
    Ok(())
}

/// An image reference passed to `podman pull` as one argument. It must not start with
/// `-`, so it can't be read as an option.
fn image(v: &str) -> anyhow::Result<()> {
    let ok = !v.is_empty()
        && v.len() <= 512
        && v.starts_with(|c: char| c.is_ascii_alphanumeric())
        && v.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':' | b'/' | b'@')
        });
    if !ok {
        bail!("invalid image {:?}", v);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn cluster() -> (Cluster, Node) {
        let node = Node {
            name: "node-1".to_string(),
            host: "node-1.example".to_string(),
            peer_host: "192.168.1.11".to_string(),
            subnet_cidr: "20.1.0.0/16".to_string(),
            ..Default::default()
        };
        let cluster = Cluster {
            name: "c".to_string(),
            admin_user: None,
            admin_key: None,
            default_user: None,
            default_key: None,
            deploy_keys: vec![],
            ingress: Default::default(),
            policy: None,
            pinned_id_region: Some(PinnedRegion {
                base: 102_400_000,
                size: 1_048_576,
            }),
            nodes: vec![
                node.clone(),
                Node {
                    name: "node-2".to_string(),
                    host: "node-2.example".to_string(),
                    peer_host: "192.168.1.12".to_string(),
                    subnet_cidr: "20.2.0.0/16".to_string(),
                    ..Default::default()
                },
            ],
        };
        (cluster, node)
    }

    fn spec_for(distribution: Distribution) -> NodeSpec {
        let (cluster, node) = cluster();
        NodeSpec::generate(
            &cluster,
            &node,
            &Platform {
                arch: "aarch64".to_string(),
                distribution,
            },
        )
        .unwrap()
    }

    /// Compares `spec` with `testdata/node-spec/<name>.json`. Set `UPDATE_SNAPSHOTS=1` to
    /// rewrite the file.
    fn assert_snapshot(name: &str, spec: &NodeSpec) {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/node-spec")
            .join(format!("{name}.json"));
        let actual = serde_json::to_string_pretty(spec).unwrap() + "\n";
        if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &actual).unwrap();
        }
        let expected = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{}: {} (run with UPDATE_SNAPSHOTS=1)", path.display(), e));
        assert_eq!(
            actual,
            expected,
            "spec differs from {}; rerun with UPDATE_SNAPSHOTS=1 if intended",
            path.display()
        );
        // and the snapshot is a spec the node accepts
        let parsed: NodeSpec = serde_json::from_str(&expected).unwrap();
        parsed.validate().unwrap();
        assert_eq!(&parsed, spec);
    }

    #[test]
    fn node_spec_snapshot_ubuntu() {
        assert_snapshot("ubuntu", &spec_for(Distribution::Ubuntu));
    }

    #[test]
    fn node_spec_snapshot_fedora() {
        assert_snapshot("fedora", &spec_for(Distribution::Fedora));
    }

    #[test]
    fn node_spec_points_containers_at_the_cluster_dns_address() {
        let spec = spec_for(Distribution::Ubuntu);
        assert!(
            spec.containers
                .containers_conf
                .contains(&format!("dns_servers = [ \"{CLUSTER_DNS_IP}\" ]"))
        );
        let unit = spec
            .units
            .iter()
            .find(|u| u.name == "skate-dns.service")
            .unwrap();
        let content = unit.content.as_deref().unwrap();
        assert!(content.contains(&format!(
            "ip addr replace {CLUSTER_DNS_IP}/32 dev {CLUSTER_DNS_INTERFACE}"
        )));
        assert!(content.contains("Before=podman-restart.service"));
        assert!(unit.enable && !unit.start);
        assert!(!content.contains("RemainAfterExit"));
        let timer = spec
            .units
            .iter()
            .find(|u| u.name == "skate-dns.timer")
            .unwrap();
        assert!(timer.enable && timer.start);
        assert!(
            spec.dns
                .dnsmasq_dropin
                .contains(&format!("except-interface={CLUSTER_DNS_INTERFACE}\n"))
        );
    }

    #[test]
    fn node_spec_merges_namespace_host_path_grants() {
        let (mut cluster, node) = cluster();
        cluster.policy = Some(serde_yaml::from_str(
            "monitoring:\n  hostPath:\n  - prefix: /proc\n    readOnly: true\nhp-test:\n  hostPath:\n  - prefix: /var/lib/skate-test\n",
        ).unwrap());
        let spec = NodeSpec::generate(
            &cluster,
            &node,
            &Platform {
                arch: "aarch64".into(),
                distribution: Distribution::Ubuntu,
            },
        )
        .unwrap();
        let policy = Policy::parse(&spec.policy, "generated").unwrap();
        assert_eq!(policy.namespaces["monitoring"].host_path[0].prefix, "/proc");
        assert!(policy.namespaces["monitoring"].host_path[0].read_only);
        assert_eq!(
            policy.namespaces["hp-test"].host_path[0].prefix,
            "/var/lib/skate-test"
        );
        assert!(policy.namespaces.contains_key("skate"));
        assert!(!policy.defaults.host_network);
    }

    #[test]
    fn node_spec_rejects_reserved_policy_entries() {
        for (entry, expected) in [
            ("skate: {}", "cannot override the reserved skate"),
            ("defaults: {}", "cannot set defaults"),
        ] {
            let (mut cluster, node) = cluster();
            cluster.policy = Some(serde_yaml::from_str(entry).unwrap());
            let err = NodeSpec::generate(
                &cluster,
                &node,
                &Platform {
                    arch: "aarch64".into(),
                    distribution: Distribution::Ubuntu,
                },
            )
            .unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[test]
    fn node_spec_unknown_distribution_is_refused() {
        let (cluster, node) = cluster();
        let err = NodeSpec::generate(&cluster, &node, &Platform::default()).unwrap_err();
        assert!(err.to_string().contains("unknown distribution"), "{err}");
    }

    #[test]
    fn node_spec_peers_exclude_self() {
        let spec = spec_for(Distribution::Ubuntu);
        assert_eq!(
            spec.peers,
            vec![Peer {
                node_name: "node-2".into(),
                host: "192.168.1.12".into(),
                subnet_cidr: "20.2.0.0/16".into(),
            }]
        );
    }

    type Mutation = Box<dyn Fn(&mut NodeSpec)>;

    #[test]
    fn node_spec_validation_rejects_path_escapes_and_bad_names() {
        let base = spec_for(Distribution::Fedora);
        let cases: Vec<(&str, Mutation)> = vec![
            ("dir ..", Box::new(|s| s.skate_dirs.push("../etc".into()))),
            ("dir abs", Box::new(|s| s.skate_dirs.push("/etc".into()))),
            ("dir dot", Box::new(|s| s.skate_dirs.push("a/./b".into()))),
            ("dir empty", Box::new(|s| s.skate_dirs.push("a//b".into()))),
            ("hook /", Box::new(|s| s.oci_hooks[0].name = "../x".into())),
            (
                "hook dup",
                Box::new(|s| s.oci_hooks[1].name = s.oci_hooks[0].name.clone()),
            ),
            ("net /", Box::new(|s| s.network.name = "a/b".into())),
            (
                "unit /",
                Box::new(|s| s.units[0].name = "../x.service".into()),
            ),
            ("unit ext", Box::new(|s| s.units[0].name = "x.conf".into())),
            (
                "unit dup",
                Box::new(|s| s.units[1].name = s.units[0].name.clone()),
            ),
            (
                "unit both",
                Box::new(|s| s.disable_units.push(s.units[0].name.clone())),
            ),
            (
                "pkg opt",
                Box::new(|s| s.packages.install.push("-y".into())),
            ),
            (
                "pkg sp",
                Box::new(|s| s.packages.install.push("a b".into())),
            ),
            ("user", Box::new(|s| s.rsyslog.user = "root;x".into())),
            ("userns", Box::new(|s| s.userns.user = "-o".into())),
            ("range", Box::new(|s| s.userns.range_size = 0)),
            (
                "pinned size",
                Box::new(|s| s.pinned_id_region.as_mut().unwrap().size = 1000),
            ),
            (
                "pinned u32",
                Box::new(|s| s.pinned_id_region.as_mut().unwrap().base = u32::MAX as u64),
            ),
            (
                "image opt",
                Box::new(|s| s.images.push("--privileged".into())),
            ),
            (
                "peer self",
                Box::new(|s| s.peers[0].node_name = "node-1".into()),
            ),
            ("peer host", Box::new(|s| s.peers[0].host = "a b".into())),
            (
                "peer cidr",
                Box::new(|s| s.peers[0].subnet_cidr = "x".into()),
            ),
            (
                "registry",
                Box::new(|s| s.containers.unqualified_search_registries[0] = "a\"]".into()),
            ),
            (
                "short name",
                Box::new(|s| s.containers.short_name_mode = Some("x".into())),
            ),
            (
                "backend",
                Box::new(|s| s.containers.network_backend = "cni".into()),
            ),
            ("version", Box::new(|s| s.version = 2)),
            (
                "manager",
                Box::new(|s| s.packages.manager = PackageManager::Apt),
            ),
            ("policy", Box::new(|s| s.policy = "version: 9\n".into())),
            (
                "deploy id",
                Box::new(|s| {
                    s.deploy.keys.push(DeployKey {
                        id: "../x".into(),
                        public_key: "ssh-ed25519 AAAA".into(),
                    })
                }),
            ),
            (
                "deploy id uppercase",
                Box::new(|s| {
                    s.deploy.keys.push(DeployKey {
                        id: "CI".into(),
                        public_key: "ssh-ed25519 AAAA".into(),
                    })
                }),
            ),
            (
                "deploy id underscore",
                Box::new(|s| {
                    s.deploy.keys.push(DeployKey {
                        id: "ci_bot".into(),
                        public_key: "ssh-ed25519 AAAA".into(),
                    })
                }),
            ),
            (
                "deploy key newline",
                Box::new(|s| {
                    s.deploy.keys.push(DeployKey {
                        id: "ci".into(),
                        public_key: "ssh-ed25519 AAAA\nssh-ed25519 BBBB".into(),
                    })
                }),
            ),
            (
                "deploy key options",
                Box::new(|s| {
                    s.deploy.keys.push(DeployKey {
                        id: "ci".into(),
                        public_key: "command=\"/bin/sh\" ssh-ed25519 AAAA".into(),
                    })
                }),
            ),
            (
                "deploy key bad base64",
                Box::new(|s| {
                    s.deploy.keys.push(DeployKey {
                        id: "ci".into(),
                        public_key: "ssh-ed25519 not!base64".into(),
                    })
                }),
            ),
            (
                "deploy key missing data",
                Box::new(|s| {
                    s.deploy.keys.push(DeployKey {
                        id: "ci".into(),
                        public_key: "ssh-ed25519".into(),
                    })
                }),
            ),
        ];
        base.validate().unwrap();
        for (name, mutate) in cases {
            let mut s = base.clone();
            mutate(&mut s);
            assert!(s.validate().is_err(), "{name} should be rejected");
        }
    }

    #[test]
    fn node_spec_only_sends_enabled_metrics() {
        let (mut cluster, node) = cluster();
        let platform = Platform {
            arch: "aarch64".into(),
            distribution: Distribution::Ubuntu,
        };
        for enabled in [false, true] {
            cluster.ingress = serde_json::from_value(serde_json::json!({
                "metrics": {"enabled":enabled,"allowSourceRanges":["127.0.0.1/32"]}
            }))
            .unwrap();
            let spec = NodeSpec::generate(&cluster, &node, &platform).unwrap();
            assert_eq!(spec.ingress.metrics.is_some(), enabled);
        }
    }

    #[test]
    fn node_spec_requires_ingress_even_when_cluster_uses_defaults() {
        let mut value = serde_json::to_value(spec_for(Distribution::Ubuntu)).unwrap();
        value.as_object_mut().unwrap().remove("ingress");
        assert!(
            serde_json::from_value::<NodeSpec>(value)
                .unwrap_err()
                .to_string()
                .contains("missing field `ingress`")
        );
    }

    #[test]
    fn node_spec_unknown_fields_are_rejected() {
        let mut v = serde_json::to_value(spec_for(Distribution::Ubuntu)).unwrap();
        v["files"] = serde_json::json!([{"path": "/etc/shadow"}]);
        assert!(serde_json::from_value::<NodeSpec>(v).is_err());
    }

    #[test]
    fn test_validate_podman_version() {
        let table = [
            ("2.9.9", false),
            ("3.0.0", false),
            ("4.3.1", false),
            ("4.9.2", false),
            ("4.9.3", true),
            ("4.9.4", true),
            ("5.0.0", true),
            ("5.8.1", true),
            ("5.0.0-rc99", true),
            ("", false),
            ("not-a-version", false),
        ];
        for (input, expected) in table {
            let got = validate_podman_version_req(input, PODMAN_VERSION_SEMVER_REQUEST).is_ok();
            assert_eq!(got, expected, "input: {}", input);
        }
    }

    #[test]
    fn podman_version_error_names_installed_and_minimum() {
        let msg = validate_podman_version_req("4.3.1", PODMAN_VERSION_SEMVER_REQUEST)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("4.3.1"), "{}", msg);
        assert!(msg.contains("4.9.3"), "{}", msg);
    }

    #[test]
    fn node_spec_deploy_keys_from_config_text_and_pub_file() {
        let tmp = crate::test_helpers::tempdir::TempDir::new();
        let pub_path = tmp.path().join("laptop.pub");
        std::fs::write(
            &pub_path,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAB laptop@host\n",
        )
        .unwrap();

        let (mut cluster, node) = cluster();
        cluster.deploy_keys = vec![
            crate::config::DeployKeyConfig {
                id: "ci".to_string(),
                public_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA ci@host".to_string(),
            },
            crate::config::DeployKeyConfig {
                id: "laptop".to_string(),
                public_key: pub_path.to_str().unwrap().to_string(),
            },
        ];
        let spec = NodeSpec::generate(
            &cluster,
            &node,
            &Platform {
                arch: "aarch64".to_string(),
                distribution: Distribution::Ubuntu,
            },
        )
        .unwrap();
        assert_eq!(spec.deploy.user.as_deref(), Some("skate-deploy"));
        assert_eq!(spec.deploy.group.as_deref(), Some("skate-deploy"));
        assert_eq!(
            spec.deploy.keys,
            vec![
                DeployKey {
                    id: "ci".to_string(),
                    public_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA ci@host".to_string(),
                },
                DeployKey {
                    id: "laptop".to_string(),
                    public_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAB laptop@host".to_string(),
                },
            ]
        );
    }

    #[test]
    fn node_spec_derives_deploy_key_from_default_key_pub_file() {
        let tmp = crate::test_helpers::tempdir::TempDir::new();
        let priv_path = tmp.path().join("id_ed25519");
        let pub_path = tmp.path().join("id_ed25519.pub");
        std::fs::write(&priv_path, "PRIVATE").unwrap();
        std::fs::write(
            &pub_path,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAC user@host\n",
        )
        .unwrap();

        let (mut cluster, node) = cluster();
        cluster.default_key = Some(priv_path.to_str().unwrap().to_string());
        let platform = Platform {
            arch: "aarch64".to_string(),
            distribution: Distribution::Ubuntu,
        };

        // Without default_user, id falls back to "skate-deploy"
        let spec = NodeSpec::generate(&cluster, &node, &platform).unwrap();
        assert_eq!(
            spec.deploy.keys,
            vec![DeployKey {
                id: "skate-deploy".to_string(),
                public_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAC user@host".to_string(),
            }]
        );

        // With default_user set, id uses the deploy user name
        cluster.default_user = Some("deployer".to_string());
        let spec = NodeSpec::generate(&cluster, &node, &platform).unwrap();
        assert_eq!(
            spec.deploy.keys,
            vec![DeployKey {
                id: "deployer".to_string(),
                public_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAC user@host".to_string(),
            }]
        );
    }
}
