//! What each pod uses, from its node's container usage (openspec change `pod-usage`,
//! design D2).
use crate::skatelet::system::NodeDetails;
use crate::skatelet::system::podman::PodmanPodInfo;
use crate::state::state::ClusterState;
use serde::Serialize;
use std::collections::HashMap;

/// What one container of a pod uses.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct ContainerUse {
    /// Its name in the pod's manifest.
    pub name: String,
    pub cpu_cores: f64,
    pub memory_bytes: u64,
}

/// What a pod uses: its containers' sums.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct PodUsage {
    pub cpu_cores: f64,
    pub memory_bytes: u64,
    /// The sum of its containers' limits, when every one has a limit.
    pub memory_limit_bytes: Option<u64>,
    pub containers: Vec<ContainerUse>,
}

/// A pod as `(node, namespace, name)`: names can repeat across nodes.
pub(crate) type PodKey = (String, String, String);

/// The usage of every pod in `state` whose node reported it in `details`. A pod whose node
/// sent no details, or none of whose containers is in them, is left out.
pub(crate) fn pod_usage(
    state: &ClusterState,
    details: &HashMap<String, NodeDetails>,
) -> HashMap<PodKey, PodUsage> {
    let mut usage = HashMap::new();
    for node in &state.nodes {
        let Some(d) = details.get(&node.node_name) else {
            continue;
        };
        let pods = node
            .host_info
            .as_ref()
            .and_then(|h| h.system_info.as_ref())
            .and_then(|s| s.pods.as_ref());
        for pod in pods.into_iter().flatten() {
            if let Some(u) = of_pod(pod, d) {
                usage.insert((node.node_name.clone(), pod.namespace(), pod.name()), u);
            }
        }
    }
    usage
}

/// `pods` with their usage from `usage`, where known.
pub(crate) fn with_usage(
    pods: Vec<super::PodSummary>,
    usage: &HashMap<PodKey, PodUsage>,
) -> Vec<super::PodSummary> {
    pods.into_iter()
        .map(|p| super::PodSummary {
            usage: usage
                .get(&(p.node.clone(), p.namespace.clone(), p.name.clone()))
                .cloned(),
            ..p
        })
        .collect()
}

/// `pod`'s usage from its node's `details`, matching containers by id. Podman's stats may
/// print a prefix of the id.
fn of_pod(pod: &PodmanPodInfo, details: &NodeDetails) -> Option<PodUsage> {
    let prefix = format!("{}-", pod.name);
    let mut containers = vec![];
    let mut limits = Some(0u64);
    for c in pod.containers.iter().flatten() {
        if c.is_infra(&prefix) {
            continue;
        }
        let Some(u) = details
            .containers
            .iter()
            .find(|u| !u.id.is_empty() && c.id.starts_with(&u.id))
        else {
            continue;
        };
        limits = limits.zip(u.memory_limit_bytes).map(|(a, b)| a + b);
        containers.push(ContainerUse {
            name: c.container_name(&prefix),
            cpu_cores: u.cpu_cores,
            memory_bytes: u.memory_bytes,
        });
    }
    if containers.is_empty() {
        return None;
    }
    Some(PodUsage {
        cpu_cores: containers.iter().map(|c| c.cpu_cores).sum(),
        memory_bytes: containers.iter().map(|c| c.memory_bytes).sum(),
        memory_limit_bytes: limits,
        containers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skatelet::system::podman::{PodmanContainerInfo, PodmanPodStatus};
    use crate::skatelet::system::usage::ContainerUsage;
    use crate::state::state::NodeState;
    use crate::test_helpers::objects::node_state;
    use crate::util::SkateLabels;
    use chrono::Local;
    use std::collections::BTreeMap;

    fn container(id: &str, names: &str) -> PodmanContainerInfo {
        PodmanContainerInfo {
            id: id.to_string(),
            names: names.to_string(),
            status: "running".to_string(),
            restart_count: None,
            runtime: None,
        }
    }

    fn pod(name: &str, containers: Vec<PodmanContainerInfo>) -> PodmanPodInfo {
        PodmanPodInfo {
            id: format!("id-{name}"),
            name: format!("{name}.web"),
            status: PodmanPodStatus::Running,
            created: Local::now(),
            labels: BTreeMap::from([
                (SkateLabels::Name.to_string(), name.to_string()),
                (SkateLabels::Namespace.to_string(), "web".to_string()),
            ]),
            containers: Some(containers),
        }
    }

    fn used(id: &str, cores: f64, mib: u64, limit_mib: Option<u64>) -> ContainerUsage {
        ContainerUsage {
            id: id.to_string(),
            cpu_cores: cores,
            memory_bytes: mib << 20,
            memory_limit_bytes: limit_mib.map(|l| l << 20),
        }
    }

    fn node(name: &str, pods: Vec<PodmanPodInfo>) -> NodeState {
        let mut n = node_state(name);
        n.host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .pods = Some(pods);
        n
    }

    fn state(nodes: Vec<NodeState>) -> ClusterState {
        ClusterState {
            cluster_name: "test".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes,
        }
    }

    fn details(containers: Vec<ContainerUsage>) -> NodeDetails {
        NodeDetails {
            containers,
            ..Default::default()
        }
    }

    fn key(node: &str, name: &str) -> PodKey {
        (node.to_string(), "web".to_string(), name.to_string())
    }

    #[test]
    fn a_pod_sums_its_containers_and_skips_infra() {
        let api = pod(
            "api",
            vec![
                container("aaaa1111", "api.web-app"),
                container("bbbb2222", "api.web-sidecar"),
                container("cccc3333", "1234-infra"),
            ],
        );
        let s = state(vec![node("n1", vec![api])]);
        let d = HashMap::from([(
            "n1".to_string(),
            details(vec![
                // podman may print a prefix of the id
                used("aaaa", 0.25, 64, Some(128)),
                used("bbbb2222", 0.5, 32, Some(64)),
                used("cccc3333", 0.01, 1, None),
            ]),
        )]);
        let u = &pod_usage(&s, &d)[&key("n1", "api")];
        assert_eq!(u.cpu_cores, 0.75);
        assert_eq!(u.memory_bytes, 96 << 20);
        assert_eq!(u.memory_limit_bytes, Some(192 << 20));
        let names: Vec<&str> = u.containers.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["app", "sidecar"]);
    }

    #[test]
    fn a_limit_only_when_every_container_has_one() {
        let api = pod(
            "api",
            vec![
                container("a1", "api.web-app"),
                container("b2", "api.web-sidecar"),
            ],
        );
        let s = state(vec![node("n1", vec![api])]);
        let d = HashMap::from([(
            "n1".to_string(),
            details(vec![
                used("a1", 0.1, 10, Some(20)),
                used("b2", 0.1, 10, None),
            ]),
        )]);
        assert_eq!(
            pod_usage(&s, &d)[&key("n1", "api")].memory_limit_bytes,
            None
        );
    }

    #[test]
    fn unknown_without_details_or_matching_containers() {
        let s = state(vec![
            node("n1", vec![pod("old", vec![container("x1", "old.web-app")])]),
            node("n2", vec![pod("new", vec![container("y1", "new.web-app")])]),
        ]);
        // n1 sent details that don't know its pod yet; n2 sent none
        let d = HashMap::from([("n1".to_string(), details(vec![used("zz", 1.0, 1, None)]))]);
        assert!(pod_usage(&s, &d).is_empty());
    }

    #[test]
    fn the_same_pod_name_on_two_nodes_is_kept_apart() {
        let s = state(vec![
            node(
                "n1",
                vec![pod("cron", vec![container("a1", "cron.web-job")])],
            ),
            node(
                "n2",
                vec![pod("cron", vec![container("b2", "cron.web-job")])],
            ),
        ]);
        let d = HashMap::from([
            ("n1".to_string(), details(vec![used("a1", 0.1, 1, None)])),
            ("n2".to_string(), details(vec![used("b2", 0.2, 2, None)])),
        ]);
        let u = pod_usage(&s, &d);
        assert_eq!(u[&key("n1", "cron")].cpu_cores, 0.1);
        assert_eq!(u[&key("n2", "cron")].cpu_cores, 0.2);
    }
}
