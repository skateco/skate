//! Typed node views.
use super::{PodSummary, node_pods};
use crate::skatelet::system::{LoadAverage, NodeDetails};
use crate::state::state::{ClusterState, NodeState};
use serde::Serialize;
use std::collections::HashMap;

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

/// Everything skate knows about one node, for its page (openspec change
/// `web-ui-node-detail`, design D4). Figures a node didn't report are `None`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct NodeDetail {
    pub summary: NodeSummary,
    pub hostname: Option<String>,
    pub os_name: Option<String>,
    pub arch: Option<String>,
    pub kernel_version: Option<String>,
    pub internal_ip: Option<String>,
    pub cpu_model: Option<String>,
    /// The mean clock per CPU: the skatelet reports the sum across CPUs.
    pub cpu_mhz: Option<u64>,
    pub swap_used_mib: Option<u64>,
    pub swap_total_mib: Option<u64>,
    /// `ssd`, `hdd`, or what the skatelet reported.
    pub disk_kind: Option<String>,
    pub load_average: Option<LoadAverage>,
    pub uptime_secs: Option<u64>,
    pub podman_version: Option<String>,
    pub ovs_version: Option<String>,
    /// It reported its system info but not its details: its skatelet predates them.
    pub skatelet_outdated: bool,
    /// The pods on it, in every namespace.
    pub pods: Vec<PodSummary>,
}

/// Node `name` of `state`, with the details its latest refresh reported, if any. `None`
/// when `state` has no such node.
pub(crate) fn node_detail(
    state: &ClusterState,
    details: &HashMap<String, NodeDetails>,
    name: &str,
) -> Option<NodeDetail> {
    let node = state.nodes.iter().find(|n| n.node_name == name)?;
    let host = node.host_info.as_ref();
    let si = host.and_then(|h| h.system_info.as_ref());
    let details = details.get(name);
    let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
    Some(NodeDetail {
        summary: NodeSummary::from(node),
        hostname: host.and_then(|h| some(&h.hostname)),
        os_name: host.and_then(|h| h.os_name.clone()),
        arch: host.and_then(|h| some(&h.platform.arch)),
        kernel_version: details.and_then(|d| d.kernel_version.clone()),
        internal_ip: si.and_then(|s| s.internal_ip_address.clone()),
        cpu_model: si.and_then(|s| some(s.cpu_brand.trim())),
        cpu_mhz: si
            .filter(|s| s.num_cpus > 0)
            .map(|s| s.cpu_freq_mhz / s.num_cpus as u64)
            .filter(|mhz| *mhz > 0),
        swap_used_mib: si.map(|s| s.used_swap_mib),
        swap_total_mib: si.map(|s| s.total_swap_mib),
        disk_kind: si
            .and_then(|s| s.root_disk.as_ref())
            .map(|d| match d.disk_kind.as_str() {
                // skatelets before this change spelled it `sdd`
                "sdd" => "ssd".to_string(),
                k => k.to_string(),
            }),
        load_average: details.map(|d| d.load_average.clone()),
        uptime_secs: details.map(|d| d.uptime_secs),
        podman_version: host.and_then(|h| h.podman_version.clone()),
        ovs_version: host.and_then(|h| h.ovs_version.clone()),
        skatelet_outdated: si.is_some() && details.is_none(),
        pods: node_pods(state, name),
    })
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

    fn details() -> HashMap<String, NodeDetails> {
        HashMap::from([(
            "n1".to_string(),
            NodeDetails {
                load_average: LoadAverage {
                    one: 0.42,
                    five: 0.38,
                    fifteen: 0.3,
                },
                uptime_secs: 3 * 86400,
                kernel_version: Some("6.8.0".to_string()),
                containers: vec![],
            },
        )])
    }

    #[test]
    fn details_a_current_node_with_its_pods_in_every_namespace() {
        let pod = |name: &str, ns: &str| Pod {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                namespace: Some(ns.to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut n = node_state("n1")
            .with_pod(&pod("a", "web"))
            .with_pod(&pod("dns", "skate"));
        let host = n.host_info.as_mut().unwrap();
        host.os_name = Some("Ubuntu 24.04.1 LTS".to_string());
        let si = host.system_info.as_mut().unwrap();
        si.num_cpus = 4;
        si.cpu_freq_mhz = 4 * 2400;
        si.internal_ip_address = Some("10.0.0.5".to_string());
        si.root_disk.as_mut().unwrap().disk_kind = "sdd".to_string();
        let d = node_detail(&state(vec![n, node_state("n2")]), &details(), "n1").unwrap();
        assert_eq!(d.summary.name, "n1");
        assert_eq!(d.os_name.as_deref(), Some("Ubuntu 24.04.1 LTS"));
        assert_eq!(d.cpu_model.as_deref(), Some("Intel"));
        assert_eq!(d.cpu_mhz, Some(2400));
        assert_eq!(d.internal_ip.as_deref(), Some("10.0.0.5"));
        assert_eq!(d.disk_kind.as_deref(), Some("ssd"));
        assert_eq!(d.kernel_version.as_deref(), Some("6.8.0"));
        assert_eq!(d.uptime_secs, Some(3 * 86400));
        assert_eq!(d.load_average.unwrap().one, 0.42);
        assert_eq!(d.podman_version.as_deref(), Some("3.6.0"));
        assert!(!d.skatelet_outdated);
        assert_eq!(d.pods.len(), 2, "{:?}", d.pods);
    }

    #[test]
    fn a_node_without_details_has_an_outdated_skatelet() {
        let d = node_detail(&state(vec![node_state("n2")]), &details(), "n2").unwrap();
        assert!(d.skatelet_outdated);
        assert_eq!(
            (d.load_average, d.uptime_secs, d.kernel_version),
            (None, None, None)
        );
    }

    #[test]
    fn a_node_without_system_info_has_no_figures_and_no_hint() {
        let mut n = node_state("n1");
        n.host_info = None;
        let d = node_detail(&state(vec![n]), &HashMap::new(), "n1").unwrap();
        assert!(!d.skatelet_outdated);
        assert_eq!(
            (d.cpu_mhz, d.swap_total_mib, d.disk_kind),
            (None, None, None)
        );
        assert_eq!(d.hostname, None);
    }

    #[test]
    fn an_unknown_node_has_no_detail() {
        assert_eq!(
            node_detail(&state(vec![node_state("n1")]), &details(), "n9"),
            None
        );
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
