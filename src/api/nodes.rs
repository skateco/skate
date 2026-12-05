//! Typed node views.
use crate::state::state::{ClusterState, NodeState};
use serde::Serialize;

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
    use crate::state::state::NodeStatus;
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
