use crate::errors::SkateError;
use crate::storage::PinnedRegion;
use anyhow::anyhow;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::hash::Hash;
use std::path::Path;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Config {
    pub current_context: Option<String>,
    pub clusters: Vec<Cluster>,
}

#[derive(Serialize, Deserialize, Hash, Clone, Debug, PartialEq, Eq)]
pub struct DeployKeyConfig {
    pub id: String,
    pub public_key: String,
}

#[derive(Serialize, Deserialize, Hash, Clone, Default)]
pub struct Cluster {
    #[serde(default)]
    pub ingress: crate::ingress_access::IngressAccess,
    pub name: String,
    #[serde(default)]
    pub admin_user: Option<String>,
    #[serde(default)]
    pub admin_key: Option<String>,
    pub default_user: Option<String>,
    pub default_key: Option<String>,
    #[serde(rename = "deploy_keys", default, skip_serializing_if = "Vec::is_empty")]
    pub deploy_keys: Vec<DeployKeyConfig>,
    /// The subuid/subgid region PVC UID bases are allocated from, the same on every
    /// node. Chosen by `skate create node` or `skate upgrade node` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_id_region: Option<PinnedRegion>,
    pub nodes: Vec<Node>,
}

fn default_string() -> String {
    "".to_string()
}
#[derive(Serialize, Deserialize, Clone, Debug, Hash, Default)]
pub struct Node {
    pub name: String,
    pub host: String,
    #[serde(default = "default_string")]
    pub peer_host: String,
    pub subnet_cidr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// The SSH port other nodes reach this node on at `peer_host`. Defaults to `port`.
    /// Differs from `port` when the CLI reaches the node through NAT, port forwarding or
    /// a bastion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_key: Option<String>,
    /// How fast this node sends to other nodes, from `skate cluster probe-transfer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_rate: Option<TransferRate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_key: Option<String>,
}

/// A node's probed transfer rate (openspec change `add-movable-storage-class`, design D1).
#[derive(Serialize, Deserialize, Clone, Debug, Hash, PartialEq, Eq)]
pub struct TransferRate {
    /// Bytes per second.
    pub rate: u64,
    /// The node it was measured against.
    pub reference: String,
    /// RFC 3339.
    pub measured_at: String,
}

impl Node {
    /// The SSH port other nodes connect to: `peer_port`, else `port`, else 22.
    pub fn effective_peer_port(&self) -> u16 {
        self.peer_port.or(self.port).unwrap_or(22)
    }
}

impl Config {
    pub fn active_cluster(&self, name: Option<String>) -> Result<&Cluster, SkateError> {
        if self.clusters.is_empty() {
            return Err(anyhow!("no clusters in config").into());
        }

        let first = &(self.clusters)
            .first()
            .ok_or("no first cluster".to_string())?;

        // an explicit name (`--context`) wins, then the current context, then the first
        let cluster_name = name
            .or_else(|| self.current_context.clone())
            .unwrap_or(first.name.to_owned());

        let cluster = self
            .clusters
            .iter()
            .find(|c| c.name == cluster_name)
            .ok_or(format!("found no cluster by name of {}", cluster_name))?;
        Ok(cluster)
    }

    pub fn replace_cluster(&mut self, cluster: &Cluster) -> Result<(), SkateError> {
        let idx = self
            .clusters
            .iter()
            .position(|c| c.name == cluster.name)
            .ok_or("cluster not found".to_string())?;
        self.clusters[idx] = cluster.clone();
        Ok(())
    }

    pub fn delete_cluster(&mut self, cluster: &Cluster) -> Result<(), SkateError> {
        let idx = self
            .clusters
            .iter()
            .position(|c| c.name == cluster.name)
            .ok_or("cluster not found".to_string())?;
        self.clusters.remove(idx);
        Ok(())
    }
}

pub fn config_dir() -> String {
    shellexpand::tilde("~/.skate").to_string()
}

pub fn cache_dir() -> String {
    config_dir() + "/cache"
}

pub fn ensure_config() -> Result<(), SkateError> {
    ensure_config_in(Path::new(&config_dir()))
}

fn ensure_config_in(dir: &Path) -> Result<(), SkateError> {
    fs::create_dir_all(dir.join("cache"))?;
    let path = dir.join("config.yaml");
    if path.try_exists()? {
        return Ok(());
    }

    // Publish a complete file in one step. A concurrent first run must never
    // read a partial config or overwrite one that another process created.
    let config = Config {
        current_context: None,
        clusters: vec![],
    };
    let yaml = serde_yaml::to_string(&config)?;
    let tmp = dir.join(format!(".config-{}", uuid::Uuid::new_v4()));
    let mut file = File::create_new(&tmp)?;
    let result = std::io::Write::write_all(&mut file, yaml.as_bytes())
        .and_then(|_| fs::hard_link(&tmp, &path));
    fs::remove_file(tmp)?;
    if let Err(err) = result
        && err.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(err.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_ranges_require_removal() {
        let dir = crate::test_helpers::tempdir::TempDir::new();
        let path = dir.path().join("config.yaml");
        fs::write(
            &path,
            "clusters: [{name: demo, nodes: [], ingress: {defaultAllowSourceRanges: [0.0.0.0/0]}}]",
        )
        .unwrap();
        assert!(
            Config::load(Some(path.to_string_lossy().into()))
                .err()
                .unwrap()
                .to_string()
                .contains("Remove ingress.defaultAllowSourceRanges")
        );
    }

    #[test]
    fn concurrent_first_runs_share_a_complete_config() {
        let home = crate::test_helpers::tempdir::TempDir::new();
        let dir = home.path().join(".skate");
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    ensure_config_in(&dir).unwrap();
                    let file = File::open(dir.join("config.yaml")).unwrap();
                    let config: Config = serde_yaml::from_reader(file).unwrap();
                    assert!(config.clusters.is_empty());
                });
            }
        });
        assert!(dir.join("cache").is_dir());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);

        let existing = "current-context: home\nclusters: []\n";
        let path = dir.join("config.yaml");
        fs::write(&path, existing).unwrap();
        ensure_config_in(&dir).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), existing);
    }

    #[test]
    fn an_explicit_context_wins_over_the_current_one() {
        let config: Config = serde_yaml::from_str(
            "current-context: a\nclusters:\n- name: a\n  nodes: []\n- name: b\n  nodes: []\n",
        )
        .unwrap();
        assert_eq!(config.active_cluster(Some("b".into())).unwrap().name, "b");
        assert_eq!(config.active_cluster(None).unwrap().name, "a");
        assert!(config.active_cluster(Some("nope".into())).is_err());
        let no_current: Config =
            serde_yaml::from_str("clusters:\n- name: a\n  nodes: []\n- name: b\n  nodes: []\n")
                .unwrap();
        assert_eq!(no_current.active_cluster(None).unwrap().name, "a");
        assert_eq!(
            no_current.active_cluster(Some("b".into())).unwrap().name,
            "b"
        );
    }

    #[test]
    fn old_cluster_config_defaults_admin_credentials_to_none() {
        let config: Config = serde_yaml::from_str(
            "current-context: c\nclusters:\n- name: c\n  default-user: deploy\n  nodes:\n  - name: n\n    host: 127.0.0.1\n    subnet_cidr: 10.0.0.0/24\n",
        )
        .unwrap();
        let cluster = &config.clusters[0];
        assert_eq!(cluster.admin_user, None);
        assert_eq!(cluster.admin_key, None);
        assert!(cluster.deploy_keys.is_empty());
        assert_eq!(cluster.nodes[0].admin_user, None);
        assert_eq!(cluster.nodes[0].admin_key, None);
    }

    #[test]
    fn peer_port_defaults_to_port_then_22() {
        let n: Node = serde_yaml::from_str("name: n\nhost: h\nsubnet_cidr: 20.1.0.0/16\n").unwrap();
        assert_eq!(n.peer_port, None);
        assert_eq!(n.effective_peer_port(), 22);
        let n: Node =
            serde_yaml::from_str("name: n\nhost: h\nsubnet_cidr: 20.1.0.0/16\nport: 2221\n")
                .unwrap();
        assert_eq!(n.effective_peer_port(), 2221);
        let n: Node = serde_yaml::from_str(
            "name: n\nhost: h\nsubnet_cidr: 20.1.0.0/16\nport: 2221\npeer_port: 22\n",
        )
        .unwrap();
        assert_eq!(n.peer_port, Some(22));
        assert_eq!(n.effective_peer_port(), 22);
    }

    #[test]
    fn peer_port_is_serialized_only_when_set() {
        let mut n = Node {
            name: "n".into(),
            port: Some(2221),
            ..Default::default()
        };
        assert!(!serde_yaml::to_string(&n).unwrap().contains("peer_port"));
        n.peer_port = Some(22);
        let yaml = serde_yaml::to_string(&n).unwrap();
        assert!(yaml.contains("peer_port: 22"), "{yaml}");
        let back: Node = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(back.peer_port, Some(22));
    }

    #[test]
    fn legacy_policy_requires_migration_even_on_another_context() {
        let dir = crate::test_helpers::tempdir::TempDir::new();
        let path = dir.path().join("config.yaml");
        for policy in ["{}", "{skate: {}}", "{defaults: {}}", "null"] {
            fs::write(&path, format!(
                "current-context: a\nclusters: [{{name: a, nodes: []}}, {{name: b, policy: {policy}, nodes: []}}]"
            )).unwrap();
            let error = Config::load(Some(path.to_string_lossy().into()))
                .err()
                .unwrap()
                .to_string();
            assert!(
                error.contains("cluster b") && error.contains("migrate-access-policy.py"),
                "{error}"
            );
            if policy.contains("skate") {
                assert!(error.contains("reserved policy entry skate"), "{error}");
            } else if policy.contains("defaults") {
                assert!(error.contains("reserved policy entry defaults"), "{error}");
            }
        }
    }

    #[test]
    fn cluster_config_parses_deploy_keys() {
        let config: Config = serde_yaml::from_str(
            "current-context: c\nclusters:\n- name: c\n  deploy_keys:\n  - id: ci\n    public_key: ssh-ed25519 AAAA test@ci\n  nodes: []\n",
        )
        .unwrap();
        assert_eq!(
            config.clusters[0].deploy_keys,
            vec![DeployKeyConfig {
                id: "ci".to_string(),
                public_key: "ssh-ed25519 AAAA test@ci".to_string(),
            }]
        );
    }

    #[test]
    fn cluster_config_accepts_snake_case_deploy_keys_and_legacy_missing_keys() {
        let config: Config = serde_yaml::from_str(
            "current-context: c\nclusters:\n- name: c\n  deploy_keys: []\n  nodes: []\n",
        )
        .unwrap();
        assert!(config.clusters[0].deploy_keys.is_empty());
    }
}

impl Config {
    fn path(path: Option<String>) -> String {
        let path = match path {
            Some(path) => path,
            None => config_dir() + "/config.yaml",
        };
        shellexpand::tilde(&path).to_string()
    }
    pub fn load(path: Option<String>) -> Result<Config, SkateError> {
        let path = Config::path(path);
        let path = Path::new(&path);
        let f =
            fs::File::open(path).map_err(|e| anyhow!(e).context("failed to open config file"))?;
        let yaml: serde_yaml::Value = serde_yaml::from_reader(f)
            .map_err(|e| anyhow!(e).context("failed to read config file"))?;
        if let Some(clusters) = yaml
            .get("clusters")
            .and_then(serde_yaml::Value::as_sequence)
        {
            for cluster in clusters {
                if let Some(policy) = cluster.get("policy") {
                    let name = cluster
                        .get("name")
                        .and_then(serde_yaml::Value::as_str)
                        .unwrap_or("<unnamed>");
                    let reserved = ["skate", "defaults"]
                        .into_iter()
                        .filter(|entry| policy.get(*entry).is_some())
                        .map(|entry| format!(" (reserved policy entry {entry})"))
                        .collect::<String>();
                    return Err(anyhow!(
                        "Legacy policy in cluster {name}{reserved}. Export proposals with hack/migrate-access-policy.py, then remove the policy key from {} and follow UPGRADING.md",
                        path.display()
                    ).into());
                }
            }
        }
        let mut data: Config = serde_yaml::from_value(yaml).map_err(|e| {
            if e.to_string().contains("defaultAllowSourceRanges") {
                anyhow!(
                    "Remove ingress.defaultAllowSourceRanges from {} and use IngressClass resources",
                    path.display()
                )
            } else {
                anyhow!(e).context("failed to read config file")
            }
        })?;
        data.enrich();
        Ok(data)
    }

    fn enrich(&mut self) {
        self.clusters.iter_mut().for_each(|c| {
            c.nodes.iter_mut().for_each(|n| {
                if n.peer_host.is_empty() {
                    n.peer_host = n.host.clone();
                }
            });
        });
    }

    pub fn persist(&self, path: Option<String>) -> Result<(), SkateError> {
        let path = Config::path(path);
        let state_file = File::create(Path::new(&path))
            .map_err(|e| anyhow!(e).context("unable to read config file"))?;
        serde_yaml::to_writer(state_file, self)
            .map_err(|e| anyhow!(e).context("failed to write config file"))?;
        Ok(())
    }
}
