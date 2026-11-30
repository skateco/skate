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

use crate::config::{Cluster, Node};
use crate::oci;
use crate::skate::{Distribution, Platform};
use crate::util::{ImageTagFormat, RE_CIDR, RE_IP, split_container_image};
use anyhow::{Context, anyhow, bail};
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

const COREDNS_MANIFEST: &str = include_str!("../manifests/coredns.yaml");
const CONTAINERS_CONF: &str = include_str!("resources/containers.conf");
const NETAVARK_NETWORK: &str = include_str!("resources/podman-network-netavark.json");
const RSYSLOG_CONF: &str = include_str!("resources/10-skate.conf");
const KEEPALIVED_CONF: &str = include_str!("resources/keepalived.conf");
const SKATE_ROUTES_UNIT: &str = include_str!("resources/skate-routes.service");
const DEFAULT_POLICY: &str = include_str!("resources/default-policy.yaml");

const RESOLVED_DROPIN: &str = "[Resolve]\nDNS=127.0.0.1:5053#cluster.skate\n";
// no-resolv makes dnsmasq respect our localhost upstream; otherwise it sees localhost in
// /etc/resolv.conf and ignores ours
const DNSMASQ_DROPIN: &str = "server=/cluster.skate/127.0.0.1#5053\nno-resolv\ncache-size=0\n";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeSpec {
    /// Format version, currently [`NODE_SPEC_VERSION`].
    pub version: u32,
    pub node_name: String,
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
    /// Units to install, enable and start, in order.
    pub units: Vec<Unit>,
    /// Units to stop and disable if present (apparmor, firewalld).
    pub disable_units: Vec<String>,
    /// Content of `/etc/skate/policy.yaml`.
    pub policy: String,
    /// The other nodes in the cluster.
    pub peers: Vec<Peer>,
    /// Images to pull if missing.
    pub images: Vec<String>,
    /// Deploy access. Not applied yet (tasks.md 8.3).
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
    /// Ensured in `/etc/containers/registries.conf` if no such setting exists.
    pub unqualified_search_registries: Vec<String>,
    /// Replaces an existing `short-name-mode` setting in `registries.conf`.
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
                    vec!["podman", "keepalived"],
                    true,
                    false,
                    vec!["apparmor.service"],
                    None,
                ),
                Distribution::Fedora => (
                    PackageManager::Dnf,
                    vec!["podman", "keepalived"],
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
            units: vec![
                Unit {
                    name: "podman-restart.service".to_string(),
                    content: None,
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
                    name: "skate-routes.service".to_string(),
                    content: Some(SKATE_ROUTES_UNIT.to_string()),
                    enable: true,
                    start: true,
                },
            ],
            disable_units: disable_units.into_iter().map(String::from).collect(),
            policy: DEFAULT_POLICY.to_string(),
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
            deploy: Deploy::default(),
        };
        spec.validate()?;
        Ok(spec)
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
            host_segment("deploy key id", &k.id)?;
            if k.public_key.is_empty() || k.public_key.contains(['\n', '\r', '\0']) {
                bail!("invalid public key for deploy key {:?}", k.id);
            }
        }
        Ok(())
    }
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
                        public_key: "k".into(),
                    })
                }),
            ),
            (
                "deploy key",
                Box::new(|s| {
                    s.deploy.keys.push(DeployKey {
                        id: "ci".into(),
                        public_key: "a\nb".into(),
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
}
