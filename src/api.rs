//! Typed views of a cluster, shared by the CLI and `skate ui` (openspec change
//! `add-web-ui-shell`, design D1). Functions here return data; printing and rendering stay
//! with their callers.
use crate::config::Config;
use crate::deps::SshManager;
use crate::errors::SkateError;
use crate::node_client::SecretValues;
use crate::refresh::{Refresh, RefreshDeps};
use crate::state::state::{ClusterState, NodeState, NodeStatus};
use futures::future::join_all;
use serde::Serialize;
use std::collections::{HashMap, HashSet};

/// The outcome of connecting to a cluster and refreshing its state.
pub(crate) struct Refreshed {
    /// The refreshed state, or `None` when no node connected.
    pub state: Option<ClusterState>,
    /// Nodes that failed to connect, as the CLI prints them. A refresh can succeed with
    /// some nodes unreachable.
    pub connect_errors: Option<String>,
}

/// Connects to the active cluster of `config` over the deploy path and refreshes its state,
/// as `skate get` does. The state is keyed by the config's current context.
pub(crate) async fn refreshed_state<D: RefreshDeps>(
    deps: &D,
    config: &Config,
    context: Option<String>,
) -> Result<Refreshed, SkateError> {
    let mgr: Box<dyn SshManager> = deps.get();
    let (conns, errors) = mgr.cluster_connect(config.active_cluster(context)?).await;
    let connect_errors = errors.map(|e| e.to_string());
    let Some(conns) = conns else {
        return Ok(Refreshed {
            state: None,
            connect_errors,
        });
    };
    let state = Refresh::<D>::refreshed_state(
        &config.current_context.clone().unwrap_or_default(),
        &conns,
        config,
    )
    .await?;
    Ok(Refreshed {
        state: Some(state),
        connect_errors,
    })
}

/// Like [`refreshed_state`], but a node that connects and then fails to report its system
/// info is marked `Unhealthy` with the error, instead of failing the whole refresh. Every
/// node that wasn't refreshed this time has its cached host info dropped, so stale load
/// figures are never shown as current. For `skate ui`; the CLI keeps the strict refresh.
pub(crate) async fn refreshed_state_per_node<D: RefreshDeps>(
    deps: &D,
    config: &Config,
    context: Option<String>,
) -> Result<Refreshed, SkateError> {
    let mgr: Box<dyn SshManager> = deps.get();
    let (conns, errors) = mgr.cluster_connect(config.active_cluster(context)?).await;
    let connect_errors = errors.map(|e| e.to_string());
    let Some(conns) = conns else {
        return Ok(Refreshed {
            state: None,
            connect_errors,
        });
    };

    let results = join_all(conns.clients.iter().map(|c| async move {
        let info = c.get_node_system_info(SecretValues::Redacted).await;
        (c.node_name(), info.map_err(|e| e.to_string()))
    }))
    .await;
    let mut infos = Vec::new();
    let mut failed: HashMap<String, String> = HashMap::new();
    for (node, result) in results {
        match result {
            Ok(info) => infos.push(info),
            Err(e) => {
                failed.insert(node, e);
            }
        }
    }

    let cluster_name = config.current_context.clone().unwrap_or_default();
    let mut state = Refresh::<D>::cached_state(&cluster_name);
    state
        .reconcile_all_nodes(&cluster_name, config, &infos)
        .map_err(|e| SkateError::String(e.to_string()))?;
    let refreshed: HashSet<&str> = infos.iter().map(|i| i.node_name.as_str()).collect();
    for node in &mut state.nodes {
        if let Some(e) = failed.remove(&node.node_name) {
            node.status = NodeStatus::Unhealthy;
            node.message = Some(format!("failed to read system info: {e}"));
        }
        if !refreshed.contains(node.node_name.as_str()) {
            node.host_info = None;
        }
    }
    Ok(Refreshed {
        state: Some(state),
        connect_errors,
    })
}

/// One node as the CLI's node table and the UI show it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct NodeSummary {
    pub name: String,
    /// `Healthy`, `Unhealthy` or `Unknown`.
    pub status: String,
    /// Why the node isn't healthy, empty when it is.
    pub message: String,
    pub cordoned: bool,
    /// Pods podman reports on the node.
    pub pods: usize,
    pub cpus: Option<usize>,
    /// CPU usage in percent, across all CPUs.
    pub cpu_usage_percent: Option<f32>,
    pub memory_used_mib: Option<u64>,
    pub memory_total_mib: Option<u64>,
    pub disk_available_mib: Option<u64>,
    pub disk_total_mib: Option<u64>,
    pub skatelet_version: Option<String>,
}

impl From<&NodeState> for NodeSummary {
    fn from(n: &NodeState) -> Self {
        let host = n.host_info.as_ref();
        let si = host.and_then(|h| h.system_info.as_ref());
        let disk = si.and_then(|s| s.root_disk.as_ref());
        NodeSummary {
            name: n.node_name.clone(),
            status: n.status.to_string(),
            message: n.message.clone().unwrap_or_default(),
            cordoned: si.map(|s| s.cordoned).unwrap_or(false),
            pods: si
                .and_then(|s| s.pods.as_ref())
                .map(|p| p.len())
                .unwrap_or(0),
            cpus: si.map(|s| s.num_cpus),
            cpu_usage_percent: si.map(|s| s.cpu_usage),
            memory_used_mib: si.map(|s| s.used_memory_mib),
            memory_total_mib: si.map(|s| s.total_memory_mib),
            disk_available_mib: disk.map(|d| d.available_space_mib),
            disk_total_mib: disk.map(|d| d.total_space_mib),
            skatelet_version: host.and_then(|h| h.skatelet_version.clone()),
        }
    }
}

/// A summary of every node in `state`, in state order.
pub(crate) fn node_summaries(state: &ClusterState) -> Vec<NodeSummary> {
    state.nodes.iter().map(NodeSummary::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::objects::{WithPod, node_state};
    use k8s_openapi::api::core::v1::Pod;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    fn state(nodes: Vec<NodeState>) -> ClusterState {
        ClusterState {
            cluster_name: "test".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes,
        }
    }

    #[test]
    fn summarises_a_healthy_node() {
        let s = node_summaries(&state(vec![node_state("n1")]));
        assert_eq!(
            s,
            vec![NodeSummary {
                name: "n1".to_string(),
                status: "Healthy".to_string(),
                message: String::new(),
                cordoned: false,
                pods: 0,
                cpus: Some(1),
                cpu_usage_percent: Some(0.0),
                memory_used_mib: Some(0),
                memory_total_mib: Some(1000),
                disk_available_mib: Some(30_000),
                disk_total_mib: Some(40_000),
                skatelet_version: Some("1.0.0".to_string()),
            }]
        );
    }

    #[test]
    fn summarises_a_cordoned_node_with_pods() {
        let pod = |name: &str| Pod {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut n = node_state("n1").with_pod(&pod("a")).with_pod(&pod("b"));
        n.status = NodeStatus::Unhealthy;
        n.message = Some("Node is cordoned".to_string());
        let si = n.host_info.as_mut().unwrap().system_info.as_mut().unwrap();
        si.cordoned = true;
        let s = node_summaries(&state(vec![n]));
        assert!(s[0].cordoned);
        assert_eq!(s[0].pods, 2);
        assert_eq!(s[0].status, "Unhealthy");
        assert_eq!(s[0].message, "Node is cordoned");
    }

    #[test]
    fn summarises_a_node_without_host_info() {
        let mut n = node_state("n1");
        n.status = NodeStatus::Unknown;
        n.host_info = None;
        let s = node_summaries(&state(vec![n]));
        assert_eq!(s[0].status, "Unknown");
        assert_eq!(s[0].pods, 0);
        assert!(!s[0].cordoned);
        assert_eq!(s[0].cpus, None);
        assert_eq!(s[0].disk_total_mib, None);
        assert_eq!(s[0].skatelet_version, None);
    }
}
