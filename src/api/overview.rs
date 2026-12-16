//! A cluster's figures at a glance, for the UI's overview (openspec change
//! `web-ui-overview`, design D2).
use super::{Filter, cronjobs, daemonsets, deployments, node_summaries, statefulsets};
use crate::skatelet::system::podman::{PodmanPodInfo, PodmanPodStatus};
use crate::state::state::ClusterState;
use crate::util::SkateLabels;
use itertools::Itertools;
use serde::Serialize;

/// The most needs-attention items an overview lists; the rest are only counted.
pub(crate) const ATTENTION_LIMIT: usize = 50;

/// Pod statuses in the order the overview counts them.
const POD_STATUSES: [PodmanPodStatus; 7] = [
    PodmanPodStatus::Running,
    PodmanPodStatus::Created,
    PodmanPodStatus::Degraded,
    PodmanPodStatus::Error,
    PodmanPodStatus::Dead,
    PodmanPodStatus::Stopped,
    PodmanPodStatus::Exited,
];

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub(crate) struct Overview {
    pub usage: Usage,
    pub nodes: NodeCounts,
    pub pods: PodCounts,
    pub workloads: WorkloadCounts,
    /// What needs attention, most important first, up to [`ATTENTION_LIMIT`] items.
    pub attention: Vec<Attention>,
    /// Items left out of `attention` by the limit.
    pub attention_omitted: usize,
}

/// Resource use summed across the nodes that reported their system info.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub(crate) struct Usage {
    /// Nodes whose figures are included.
    pub reporting: usize,
    /// Every node in the cluster.
    pub nodes: usize,
    pub cpus: usize,
    /// CPU use in percent of all `cpus`: each node's use weighted by its CPU count.
    pub cpu_percent: f32,
    pub memory_used_mib: u64,
    pub memory_total_mib: u64,
    pub disk_used_mib: u64,
    pub disk_total_mib: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub(crate) struct NodeCounts {
    pub total: usize,
    pub healthy: usize,
    /// Nodes with any status other than healthy.
    pub unhealthy: usize,
    pub cordoned: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub(crate) struct PodCounts {
    pub total: usize,
    /// Each status with pods, in a fixed order.
    pub by_status: Vec<StatusCount>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct StatusCount {
    pub status: String,
    pub count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub(crate) struct WorkloadCounts {
    pub deployments: usize,
    pub statefulsets: usize,
    pub daemonsets: usize,
    pub cronjobs: usize,
}

/// One thing that needs attention.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Attention {
    /// The latest refresh failed; the figures are from an earlier one.
    RefreshError {
        message: String,
    },
    /// Nodes that didn't connect on the latest refresh, as the CLI reports them.
    NotConnected {
        message: String,
    },
    Node {
        name: String,
        message: String,
    },
    Copies {
        resource: String,
        namespace: String,
        name: String,
        message: String,
    },
    Deleted {
        resource: String,
        namespace: String,
        name: String,
        message: String,
    },
    Unpinned {
        nodes: Vec<String>,
    },
    Pod {
        namespace: String,
        name: String,
        status: String,
    },
}

/// How the latest refresh went, beyond the state it produced.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RefreshOutcome<'a> {
    pub error: Option<&'a str>,
    pub connect_errors: Option<&'a str>,
    pub unpinned: &'a [String],
}

/// The overview of `state`. Pod and workload figures follow `filter`; node figures and
/// usage cover the whole cluster.
pub(crate) fn overview(state: &ClusterState, filter: &Filter, refresh: RefreshOutcome) -> Overview {
    let nodes = node_summaries(state);
    let mut usage = Usage {
        nodes: nodes.len(),
        ..Default::default()
    };
    let mut cpu_weighted = 0.0;
    for n in &nodes {
        let (Some(cpus), Some(cpu), Some(used), Some(total)) = (
            n.cpus,
            n.cpu_usage_percent,
            n.memory_used_mib,
            n.memory_total_mib,
        ) else {
            continue;
        };
        usage.reporting += 1;
        usage.cpus += cpus;
        cpu_weighted += cpu * cpus as f32;
        usage.memory_used_mib += used;
        usage.memory_total_mib += total;
        if let (Some(available), Some(total)) = (n.disk_available_mib, n.disk_total_mib) {
            usage.disk_used_mib += total.saturating_sub(available);
            usage.disk_total_mib += total;
        }
    }
    if usage.cpus > 0 {
        usage.cpu_percent = cpu_weighted / usage.cpus as f32;
    }

    let healthy = nodes.iter().filter(|n| n.status == "Healthy").count();
    let node_counts = NodeCounts {
        total: nodes.len(),
        healthy,
        unhealthy: nodes.len() - healthy,
        cordoned: nodes.iter().filter(|n| n.cordoned).count(),
    };

    let pods: Vec<&PodmanPodInfo> = state
        .nodes
        .iter()
        .filter_map(|n| n.host_info.as_ref()?.system_info.as_ref()?.pods.as_ref())
        .flatten()
        .filter(|p| filter.matches(&p.namespace(), &p.id, &p.name()))
        .collect();
    let pod_counts = PodCounts {
        total: pods.len(),
        by_status: POD_STATUSES
            .iter()
            .map(|s| StatusCount {
                status: s.to_string(),
                count: pods.iter().filter(|p| p.status == *s).count(),
            })
            .filter(|c| c.count > 0)
            .collect(),
    };

    let mut attention = vec![];
    if let Some(message) = refresh.error.filter(|m| !m.is_empty()) {
        attention.push(Attention::RefreshError {
            message: message.to_string(),
        });
    }
    if let Some(message) = refresh.connect_errors.filter(|m| !m.is_empty()) {
        attention.push(Attention::NotConnected {
            message: message.to_string(),
        });
    }
    attention.extend(
        nodes
            .iter()
            // a healthy node with a message has a warning, eg a missing route
            .filter(|n| n.status != "Healthy" || !n.message.is_empty())
            .map(|n| Attention::Node {
                name: n.name.clone(),
                message: n.message.clone(),
            }),
    );
    attention.extend(diverged_copies(state, filter));
    attention.extend(deleted_copies(state, filter));
    if !refresh.unpinned.is_empty() {
        attention.push(Attention::Unpinned {
            nodes: refresh.unpinned.to_vec(),
        });
    }
    attention.extend(
        pods.iter()
            .filter(|p| needs_attention(p))
            .map(|p| Attention::Pod {
                namespace: p.namespace(),
                name: p.name(),
                status: p.status.to_string(),
            }),
    );
    let attention_omitted = attention.len().saturating_sub(ATTENTION_LIMIT);
    attention.truncate(ATTENTION_LIMIT);

    Overview {
        usage,
        nodes: node_counts,
        pods: pod_counts,
        workloads: WorkloadCounts {
            deployments: deployments(state, filter).len(),
            statefulsets: statefulsets(state, filter).len(),
            daemonsets: daemonsets(state, filter).len(),
            cronjobs: cronjobs(state, filter).len(),
        },
        attention,
        attention_omitted,
    }
}

/// Whether a pod is in trouble: failed or degraded, or stopped without being a CronJob's,
/// whose pods normally end that way.
fn needs_attention(pod: &PodmanPodInfo) -> bool {
    match pod.status {
        PodmanPodStatus::Error | PodmanPodStatus::Dead | PodmanPodStatus::Degraded => true,
        PodmanPodStatus::Exited | PodmanPodStatus::Stopped => pod
            .labels
            .get(&SkateLabels::Cronjob.to_string())
            .is_none_or(|c| c.is_empty()),
        PodmanPodStatus::Created | PodmanPodStatus::Running => false,
    }
}

fn diverged_copies(state: &ClusterState, filter: &Filter) -> Vec<Attention> {
    state
        .quiet_catalogue(&[], None, None)
        .into_iter()
        .filter(|c| !c.conflict.is_empty())
        .filter(|c| {
            let n = &c.object.name;
            filter.matches(&n.namespace, &n.name, &n.name)
        })
        .map(|c| {
            (
                c.object.name.namespace.clone(),
                c.object.resource_type.to_string(),
                c.object.name.name.clone(),
                c.conflict.iter().map(|r| r.to_string()).join("; "),
            )
        })
        .sorted()
        .map(|(namespace, resource, name, message)| Attention::Copies {
            resource,
            namespace,
            name,
            message,
        })
        .collect()
}

fn deleted_copies(state: &ClusterState, filter: &Filter) -> Vec<Attention> {
    state
        .deleted_copies(&[], None)
        .into_iter()
        .filter(|d| {
            let n = &d.object.name;
            filter.matches(&n.namespace, &n.name, &n.name)
        })
        .map(|d| Attention::Deleted {
            resource: d.object.resource_type.to_string(),
            namespace: d.object.name.namespace.clone(),
            name: d.object.name.name.clone(),
            message: d.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::state::{NodeState, NodeStatus};
    use crate::test_helpers::objects::node_state;
    use chrono::Local;
    use std::collections::BTreeMap;

    fn pod(
        name: &str,
        namespace: &str,
        status: PodmanPodStatus,
        labels: &[(SkateLabels, &str)],
    ) -> PodmanPodInfo {
        let mut l = BTreeMap::from([
            (SkateLabels::Name.to_string(), name.to_string()),
            (SkateLabels::Namespace.to_string(), namespace.to_string()),
        ]);
        l.extend(labels.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        PodmanPodInfo {
            id: format!("id-{name}"),
            name: format!("{name}.{namespace}"),
            status,
            created: Local::now(),
            labels: l,
            containers: None,
        }
    }

    /// Node `name` with `cpus` CPUs at `cpu`%, `used` of `total` MiB of memory, and `pods`.
    fn node(name: &str, cpus: usize, cpu: f32, used: u64, total: u64) -> NodeState {
        let mut n = node_state(name);
        let si = n.host_info.as_mut().unwrap().system_info.as_mut().unwrap();
        si.num_cpus = cpus;
        si.cpu_usage = cpu;
        si.used_memory_mib = used;
        si.total_memory_mib = total;
        n
    }

    fn with_pods(mut n: NodeState, pods: Vec<PodmanPodInfo>) -> NodeState {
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

    fn all() -> Filter {
        Filter::default()
    }

    #[test]
    fn a_healthy_cluster_sums_its_nodes() {
        let s = state(vec![
            with_pods(
                node("n1", 2, 50.0, 2048, 8192),
                vec![
                    pod("a", "web", PodmanPodStatus::Running, &[]),
                    pod("b", "web", PodmanPodStatus::Running, &[]),
                ],
            ),
            with_pods(
                node("n2", 6, 10.0, 2048, 8192),
                vec![pod("c", "web", PodmanPodStatus::Running, &[])],
            ),
        ]);
        let o = overview(&s, &all(), RefreshOutcome::default());
        assert_eq!(
            o.usage,
            Usage {
                reporting: 2,
                nodes: 2,
                cpus: 8,
                // (2 × 50 + 6 × 10) / 8
                cpu_percent: 20.0,
                memory_used_mib: 4096,
                memory_total_mib: 16384,
                disk_used_mib: 20_000,
                disk_total_mib: 80_000,
            }
        );
        assert_eq!(
            o.nodes,
            NodeCounts {
                total: 2,
                healthy: 2,
                unhealthy: 0,
                cordoned: 0
            }
        );
        assert_eq!(o.pods.total, 3);
        assert_eq!(
            o.pods.by_status,
            vec![StatusCount {
                status: "Running".to_string(),
                count: 3
            }]
        );
        assert!(o.attention.is_empty());
        assert_eq!(o.attention_omitted, 0);
    }

    #[test]
    fn a_node_without_figures_is_left_out_of_usage_and_listed() {
        let mut n2 = node_state("n2");
        n2.status = NodeStatus::Unhealthy;
        n2.message = Some("no system info".to_string());
        n2.host_info = None;
        let mut n3 = node("n3", 1, 0.0, 0, 1000);
        n3.host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .cordoned = true;
        let s = state(vec![node("n1", 4, 25.0, 1024, 4096), n2, n3]);
        let o = overview(&s, &all(), RefreshOutcome::default());
        assert_eq!((o.usage.reporting, o.usage.nodes), (2, 3));
        assert_eq!(o.usage.cpus, 5);
        assert_eq!(o.usage.cpu_percent, 20.0);
        assert_eq!(
            o.nodes,
            NodeCounts {
                total: 3,
                healthy: 2,
                unhealthy: 1,
                cordoned: 1
            }
        );
        assert_eq!(
            o.attention,
            vec![Attention::Node {
                name: "n2".to_string(),
                message: "no system info".to_string()
            }]
        );
    }

    #[test]
    fn a_healthy_node_with_a_warning_is_listed() {
        let mut n1 = node("n1", 4, 25.0, 1024, 4096);
        n1.message = Some("Routes missing to n2 (20.2.0.0/16 via 192.168.1.12)".to_string());
        let s = state(vec![n1, node("n2", 4, 25.0, 1024, 4096)]);
        let o = overview(&s, &all(), RefreshOutcome::default());
        assert_eq!(o.nodes.healthy, 2);
        assert_eq!(
            o.attention,
            vec![Attention::Node {
                name: "n1".to_string(),
                message: "Routes missing to n2 (20.2.0.0/16 via 192.168.1.12)".to_string()
            }]
        );
    }

    #[test]
    fn no_nodes_reporting_means_no_cpu_figure() {
        let mut n = node_state("n1");
        n.host_info = None;
        let o = overview(&state(vec![n]), &all(), RefreshOutcome::default());
        assert_eq!(o.usage.reporting, 0);
        assert_eq!(o.usage.cpu_percent, 0.0);
    }

    #[test]
    fn stopped_pods_need_attention_unless_a_cronjob_ran_them() {
        let s = state(vec![with_pods(
            node_state("n1"),
            vec![
                pod("ok", "web", PodmanPodStatus::Running, &[]),
                pod(
                    "job-1",
                    "web",
                    PodmanPodStatus::Exited,
                    &[(SkateLabels::Cronjob, "job")],
                ),
                pod(
                    "api-1",
                    "web",
                    PodmanPodStatus::Exited,
                    &[(SkateLabels::Deployment, "api")],
                ),
                pod("bad", "web", PodmanPodStatus::Error, &[]),
                pod("slow", "web", PodmanPodStatus::Degraded, &[]),
                pod("new", "web", PodmanPodStatus::Created, &[]),
            ],
        )]);
        let o = overview(&s, &all(), RefreshOutcome::default());
        let names: Vec<&str> = o
            .attention
            .iter()
            .map(|a| match a {
                Attention::Pod { name, .. } => name.as_str(),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(names, ["api-1", "bad", "slow"]);
        let counts: Vec<(&str, usize)> = o
            .pods
            .by_status
            .iter()
            .map(|c| (c.status.as_str(), c.count))
            .collect();
        assert_eq!(
            counts,
            [
                ("Running", 1),
                ("Created", 1),
                ("Degraded", 1),
                ("Error", 1),
                ("Exited", 2)
            ]
        );
    }

    #[test]
    fn pods_and_workloads_follow_the_namespace_but_nodes_do_not() {
        let mut n2 = node("n2", 1, 0.0, 0, 1000);
        n2.status = NodeStatus::Unhealthy;
        let s = state(vec![
            with_pods(
                node_state("n1"),
                vec![
                    pod("a", "web", PodmanPodStatus::Error, &[]),
                    pod("b", "db", PodmanPodStatus::Error, &[]),
                    pod("dns", "skate", PodmanPodStatus::Error, &[]),
                ],
            ),
            n2,
        ]);
        let web = Filter {
            namespace: Some("web".to_string()),
            name: None,
        };
        let o = overview(&s, &web, RefreshOutcome::default());
        assert_eq!(o.pods.total, 1);
        assert_eq!(o.nodes.total, 2);
        assert_eq!(o.usage.reporting, 2);
        assert_eq!(o.attention.len(), 2);
        // with no namespace, skate's own pods stay out, as on the Pods page
        let o = overview(&s, &all(), RefreshOutcome::default());
        assert_eq!(o.pods.total, 2);
    }

    #[test]
    fn attention_lists_the_refresh_then_nodes_then_pods_up_to_the_limit() {
        let mut n2 = node_state("n2");
        n2.status = NodeStatus::Unknown;
        let pods = (0..60)
            .map(|i| pod(&format!("p{i}"), "web", PodmanPodStatus::Dead, &[]))
            .collect();
        let s = state(vec![with_pods(node_state("n1"), pods), n2]);
        let refresh = RefreshOutcome {
            error: Some("timed out"),
            connect_errors: Some("n3: refused"),
            ..Default::default()
        };
        let o = overview(&s, &all(), refresh);
        assert_eq!(o.attention.len(), ATTENTION_LIMIT);
        assert_eq!(o.attention_omitted, 63 - ATTENTION_LIMIT);
        assert_eq!(
            o.attention[..3],
            [
                Attention::RefreshError {
                    message: "timed out".to_string()
                },
                Attention::NotConnected {
                    message: "n3: refused".to_string()
                },
                Attention::Node {
                    name: "n2".to_string(),
                    message: String::new()
                },
            ]
        );
        assert!(matches!(&o.attention[3], Attention::Pod { name, .. } if name == "p0"));
    }

    #[test]
    fn empty_refresh_messages_are_not_listed() {
        let refresh = RefreshOutcome {
            error: Some(""),
            connect_errors: Some(""),
            ..Default::default()
        };
        let o = overview(&state(vec![node_state("n1")]), &all(), refresh);
        assert!(o.attention.is_empty());
    }

    fn with_configmap(mut n: NodeState, namespace: &str, generation: i64, hash: &str) -> NodeState {
        let si = n.host_info.as_mut().unwrap().system_info.as_mut().unwrap();
        si.resources.push(crate::object_list_item::ObjectListItem {
            name: format!("app.{namespace}").as_str().into(),
            resource_type: crate::skatelet::database::resource::ResourceType::ConfigMap,
            generation,
            manifest_hash: hash.to_string(),
            ..Default::default()
        });
        n
    }

    #[test]
    fn copies_that_disagree_need_attention_in_the_filtered_namespace() {
        let s = state(vec![
            with_configmap(
                with_configmap(node_state("n1"), "web", 4, "aaa"),
                "db",
                2,
                "x",
            ),
            with_configmap(
                with_configmap(node_state("n2"), "web", 4, "bbb"),
                "db",
                1,
                "y",
            ),
            with_configmap(node_state("n3"), "api", 3, "same"),
        ]);
        let copies: Vec<(String, String, String)> = overview(&s, &all(), RefreshOutcome::default())
            .attention
            .into_iter()
            .filter_map(|a| match a {
                Attention::Copies {
                    resource,
                    namespace,
                    name,
                    ..
                } => Some((resource, namespace, name)),
                _ => None,
            })
            .collect();
        assert_eq!(
            copies,
            vec![
                ("configmap".into(), "db".into(), "app".into()),
                ("configmap".into(), "web".into(), "app".into()),
            ]
        );

        let web = Filter {
            namespace: Some("web".to_string()),
            name: None,
        };
        let o = overview(&s, &web, RefreshOutcome::default());
        assert_eq!(o.attention.len(), 1);
        let Attention::Copies { message, .. } = &o.attention[0] else {
            panic!("expected copies, got {:?}", o.attention[0]);
        };
        assert!(
            message.contains("different content at the latest generation (4)"),
            "{message}"
        );
    }

    #[test]
    fn deleted_copies_still_on_a_node_need_attention() {
        let mut deleted_on = node_state("n1");
        deleted_on
            .host_info
            .as_mut()
            .and_then(|h| h.system_info.as_mut())
            .unwrap()
            .tombstones
            .push(crate::skatelet::database::tombstone::Tombstone {
                resource_type: crate::skatelet::database::resource::ResourceType::ConfigMap,
                namespace: "web".to_string(),
                name: "app".to_string(),
                generation: 5,
                deleted_at: chrono::Utc::now(),
                deleted_by: "ci".to_string(),
            });
        let s = state(vec![
            deleted_on,
            with_configmap(node_state("n3"), "web", 4, "old"),
        ]);
        let o = overview(&s, &all(), RefreshOutcome::default());
        let Attention::Deleted { name, message, .. } = &o.attention[0] else {
            panic!("expected a deleted copy, got {:?}", o.attention);
        };
        assert_eq!(name, "app");
        assert!(message.contains("still on n3"), "{message}");
        assert_eq!(o.attention.len(), 1);
    }

    #[test]
    fn attention_lists_refresh_nodes_copies_unpinned_then_pods() {
        let mut sick = with_configmap(node_state("n2"), "web", 4, "bbb");
        sick.status = NodeStatus::Unhealthy;
        let s = state(vec![
            with_pods(
                with_configmap(node_state("n1"), "web", 4, "aaa"),
                vec![pod("bad", "web", PodmanPodStatus::Error, &[])],
            ),
            sick,
        ]);
        let unpinned = vec!["n1".to_string()];
        let refresh = RefreshOutcome {
            error: Some("timed out"),
            connect_errors: Some("n3: refused"),
            unpinned: &unpinned,
        };
        let kinds: Vec<&str> = overview(&s, &all(), refresh)
            .attention
            .iter()
            .map(|a| match a {
                Attention::RefreshError { .. } => "refresh",
                Attention::NotConnected { .. } => "not connected",
                Attention::Node { .. } => "node",
                Attention::Copies { .. } => "copies",
                Attention::Deleted { .. } => "deleted",
                Attention::Unpinned { .. } => "unpinned",
                Attention::Pod { .. } => "pod",
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "refresh",
                "not connected",
                "node",
                "copies",
                "unpinned",
                "pod"
            ]
        );
    }
}
