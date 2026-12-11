use crate::config::{Cluster, Node};
use crate::exec::{RealExec, ShellExec};
use crate::node_client::{NodeClient, NodeClientError, NodeClientErrors, NodeClients, RealSsh};
use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use itertools::{Either, Itertools};
use sqlx::SqlitePool;

pub trait With<T: ?Sized> {
    fn get(&self) -> Box<T>;
}

pub trait WithDB {
    fn get_db(&self) -> SqlitePool;
}

/// The node admission policy. Loaded per call so a changed policy file takes effect
/// without restarting anything.
pub trait WithPolicy {
    fn get_policy(&self) -> Result<crate::admission::Policy, anyhow::Error>;
}

pub trait WithRef<'a, T: ?Sized> {
    fn get_ref(&'a self) -> &'a Box<T>;
}

#[derive(Clone)]
pub struct SkateDeps {}

// impl<'a> WithRef<'a, dyn Store> for Deps {
//     fn get_ref(&'a self) -> &'a Box<dyn Store> {
//         &self.store
//     }
// }

impl With<dyn ShellExec> for SkateDeps {
    fn get(&self) -> Box<dyn ShellExec> {
        Box::new(RealExec {})
    }
}

#[async_trait]
pub trait SshManager: Send + Sync {
    async fn node_connect(
        &self,
        cluster: &Cluster,
        node: &Node,
    ) -> Result<Box<dyn NodeClient>, NodeClientError>;
    async fn cluster_connect(
        &self,
        cluster: &Cluster,
    ) -> (Option<NodeClients>, Option<NodeClientErrors>);
    async fn node_connect_admin(
        &self,
        cluster: &Cluster,
        node: &Node,
    ) -> Result<Box<dyn NodeClient>, NodeClientError> {
        self.node_connect(cluster, node).await
    }
    async fn cluster_connect_admin(
        &self,
        cluster: &Cluster,
    ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
        self.cluster_connect(cluster).await
    }
    /// The SSH host key `node` presents at its `host` and `port`, read without logging
    /// in. `None` where keys can't be read (test doubles), so pinning is skipped.
    async fn fetch_host_key(&self, _node: &Node) -> Result<Option<russh::keys::PublicKey>, String> {
        Ok(None)
    }
}

pub struct RealSshManager {}

impl RealSshManager {
    async fn _node_connect(
        cluster: &Cluster,
        node: &Node,
    ) -> Result<Box<dyn NodeClient>, NodeClientError> {
        let deploy_node = node.with_cluster_defaults(cluster);
        match RealSsh::connect(&deploy_node).await {
            Ok(mut c) => {
                c.endpoint = Some(crate::node_client::DeployEndpoint::from_deploy_node(
                    &deploy_node,
                ));
                let (admin_node, configured) = node.with_cluster_admin_defaults(cluster);
                if configured {
                    c.admin_client = Some(RealSsh::connect(&admin_node).await?.client);
                } else {
                    eprintln!(
                        "warning: no admin credential configured for cluster {}; falling back to deploy credential",
                        cluster.name
                    );
                    c.admin_client = Some(c.client.clone());
                }
                Ok(Box::new(c))
            }
            Err(e) => Err(e),
        }
    }

    async fn _node_connect_admin(
        cluster: &Cluster,
        node: &Node,
    ) -> Result<Box<dyn NodeClient>, NodeClientError> {
        let (admin, configured) = node.with_cluster_admin_defaults(cluster);
        if !configured {
            eprintln!(
                "warning: no admin credential configured for cluster {}; falling back to deploy credential",
                cluster.name
            );
        }
        match RealSsh::connect(&admin).await {
            Ok(c) => Ok(Box::new(c)),
            Err(e) => Err(e),
        }
    }
}

#[async_trait]
impl SshManager for RealSshManager {
    async fn node_connect(
        &self,
        cluster: &Cluster,
        node: &Node,
    ) -> Result<Box<dyn NodeClient>, NodeClientError> {
        Self::_node_connect(cluster, node).await
    }
    async fn cluster_connect(
        &self,
        cluster: &Cluster,
    ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
        let fut: FuturesUnordered<_> = cluster
            .nodes
            .iter()
            .map(|n| Self::_node_connect(cluster, n))
            .collect();

        let results: Vec<_> = fut.collect().await;

        let (clients, errs): (Vec<_>, Vec<NodeClientError>) =
            results.into_iter().partition_map(|r| match r {
                Ok(client) => Either::Left(client),
                Err(err) => Either::Right(err),
            });

        (
            match clients.len() {
                0 => None,
                _ => {
                    let clients = NodeClients { clients };
                    Some(clients)
                }
            },
            match errs.len() {
                0 => None,
                _ => Some(NodeClientErrors { errors: errs }),
            },
        )
    }
    async fn node_connect_admin(
        &self,
        cluster: &Cluster,
        node: &Node,
    ) -> Result<Box<dyn NodeClient>, NodeClientError> {
        Self::_node_connect_admin(cluster, node).await
    }
    async fn fetch_host_key(&self, node: &Node) -> Result<Option<russh::keys::PublicKey>, String> {
        crate::host_key::fetch(&node.host, node.port.unwrap_or(22))
            .await
            .map(Some)
    }
    async fn cluster_connect_admin(
        &self,
        cluster: &Cluster,
    ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
        let fut: FuturesUnordered<_> = cluster
            .nodes
            .iter()
            .map(|n| Self::_node_connect_admin(cluster, n))
            .collect();
        let results: Vec<_> = fut.collect().await;
        let (clients, errs): (Vec<_>, Vec<NodeClientError>) =
            results.into_iter().partition_map(|r| match r {
                Ok(c) => Either::Left(c),
                Err(e) => Either::Right(e),
            });
        (
            if clients.is_empty() {
                None
            } else {
                Some(NodeClients { clients })
            },
            if errs.is_empty() {
                None
            } else {
                Some(NodeClientErrors { errors: errs })
            },
        )
    }
}

impl With<dyn SshManager> for SkateDeps {
    fn get(&self) -> Box<dyn SshManager> {
        let m = RealSshManager {};
        Box::new(m)
    }
}
