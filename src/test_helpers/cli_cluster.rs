//! A config file and mock nodes for testing CLI commands end to end, without SSH.
use crate::config::{Cluster, Config, Node};
use crate::deps::{SshManager, With};
use crate::node_client::{NodeClient, NodeClientError, NodeClientErrors, NodeClients};
use crate::skate::ConfigFileArgs;
use crate::test_helpers::ssh_mocks::MockNodeClient;
use crate::test_helpers::tempdir::TempDir;
use async_trait::async_trait;
use std::sync::{Arc, Mutex};

/// The current context's cluster in [`config_file`]: nodes `n1` and `n2`.
pub const CURRENT: &str = "pin-current";
/// Another cluster in [`config_file`]: nodes `o1` and `o2`.
pub const OTHER: &str = "pin-other";

/// Mock nodes per cluster, recording which cluster each connection was for.
#[derive(Clone, Default)]
pub struct Nodes {
    pub current: Vec<MockNodeClient>,
    pub other: Vec<MockNodeClient>,
    /// The cluster of each `node_connect` or `cluster_connect`, in order.
    pub connected: Arc<Mutex<Vec<String>>>,
    /// Nodes `cluster_connect` reports as unreachable.
    pub unreachable: Vec<String>,
}

impl Nodes {
    pub fn new(current: Vec<MockNodeClient>) -> Self {
        Nodes {
            current,
            other: vec![MockNodeClient::new("o1"), MockNodeClient::new("o2")],
            connected: Default::default(),
            unreachable: vec![],
        }
    }

    fn of(&self, cluster: &Cluster) -> &[MockNodeClient] {
        self.connected.lock().unwrap().push(cluster.name.clone());
        match cluster.name.as_str() {
            OTHER => &self.other,
            _ => &self.current,
        }
    }

    pub fn connected(&self) -> Vec<String> {
        self.connected.lock().unwrap().clone()
    }
}

#[async_trait]
impl SshManager for Nodes {
    async fn node_connect(
        &self,
        cluster: &Cluster,
        node: &Node,
    ) -> Result<Box<dyn NodeClient>, NodeClientError> {
        let client = self
            .of(cluster)
            .iter()
            .find(|c| c.name == node.name)
            .unwrap_or_else(|| panic!("no mock node {}", node.name));
        Ok(Box::new(client.clone()))
    }

    async fn cluster_connect(
        &self,
        cluster: &Cluster,
    ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
        let clients = self
            .of(cluster)
            .iter()
            .map(|c| Box::new(c.clone()) as Box<dyn NodeClient>)
            .collect();
        let errors = (!self.unreachable.is_empty()).then(|| NodeClientErrors {
            errors: self
                .unreachable
                .iter()
                .map(|n| NodeClientError {
                    node_name: n.clone(),
                    error: "connection refused".into(),
                })
                .collect(),
        });
        (Some(NodeClients { clients }), errors)
    }
}

impl With<dyn SshManager> for Nodes {
    fn get(&self) -> Box<dyn SshManager> {
        Box::new(self.clone())
    }
}

/// Writes a config with [`CURRENT`] as the current context and [`OTHER`] beside it, and
/// returns args for it, with `context` as `--context`.
pub fn config_args(dir: &TempDir, context: Option<&str>) -> ConfigFileArgs {
    let node = |name: &str, host: &str, cidr: &str| Node {
        name: name.to_string(),
        host: host.to_string(),
        subnet_cidr: cidr.to_string(),
        ..Default::default()
    };
    let config = Config {
        current_context: Some(CURRENT.to_string()),
        clusters: vec![
            Cluster {
                name: CURRENT.to_string(),
                nodes: vec![
                    node("n1", "127.0.0.1", "20.1.0.0/16"),
                    node("n2", "127.0.0.2", "20.2.0.0/16"),
                ],
                ..Default::default()
            },
            Cluster {
                name: OTHER.to_string(),
                nodes: vec![
                    node("o1", "127.0.1.1", "20.3.0.0/16"),
                    node("o2", "127.0.1.2", "20.4.0.0/16"),
                ],
                ..Default::default()
            },
        ],
    };
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, serde_yaml::to_string(&config).unwrap()).unwrap();
    ConfigFileArgs {
        skateconfig: path.to_string_lossy().to_string(),
        context: context.map(str::to_string),
    }
}

impl crate::refresh::RefreshDeps for Nodes {}
impl crate::apply::ApplyDeps for Nodes {}
impl crate::cluster::ClusterDeps for Nodes {}
impl crate::cordon::CordonDeps for Nodes {}
impl crate::drain::DrainDeps for Nodes {}
impl crate::rollout::RolloutDeps for Nodes {}
impl crate::create::CreateDeps for Nodes {}
impl crate::delete::DeleteDeps for Nodes {}
