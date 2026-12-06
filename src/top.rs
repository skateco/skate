//! `skate top`: what the cluster's pods and nodes use (openspec change `pod-usage`,
//! design D4). Like `kubectl top`, structured output is metrics objects, never Pods.
use crate::api::{self, Filter, PodUsage};
use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::refresh::{Refresh, RefreshDeps};
use crate::skate::ConfigFileArgs;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::InfoScope;
use crate::skatelet::system::NodeDetails;
use crate::state::state::ClusterState;
use anyhow::anyhow;
use chrono::{DateTime, Local};
use clap::{Args, Subcommand, ValueEnum};
use serde::Serialize;
use std::collections::HashMap;
use tabled::settings::Style;
use tabled::{Table, Tabled};

#[derive(Debug, Args)]
pub struct TopArgs {
    #[command(subcommand)]
    command: TopCommands,
}

#[derive(Debug, Subcommand)]
pub enum TopCommands {
    #[command(
        alias = "pod",
        long_about = "What each pod uses: CPU in cores, and memory"
    )]
    Pods(TopPodArgs),
    #[command(
        alias = "node",
        long_about = "What each node uses of its CPU and memory"
    )]
    Nodes(TopNodeArgs),
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum TopOutput {
    Json,
    Yaml,
}

#[derive(Debug, Args)]
pub struct TopPodArgs {
    #[command(flatten)]
    config: ConfigFileArgs,
    #[arg(long, short, long_help = "Filter by namespace")]
    namespace: Option<String>,
    #[arg(
        long,
        short = 'A',
        conflicts_with = "namespace",
        long_help = "Every namespace except skate's internal `skate` namespace. This is the default without -n."
    )]
    all_namespaces: bool,
    #[arg()]
    id: Option<String>,
    #[arg(
        long,
        short,
        long_help = "Print PodMetrics (metrics.k8s.io/v1beta1) as json or yaml instead of a table"
    )]
    output: Option<TopOutput>,
}

#[derive(Debug, Args)]
pub struct TopNodeArgs {
    #[command(flatten)]
    config: ConfigFileArgs,
    #[arg(
        long,
        short,
        long_help = "Print NodeMetrics (metrics.k8s.io/v1beta1) as json or yaml instead of a table"
    )]
    output: Option<TopOutput>,
}

pub trait TopDeps: With<dyn SshManager> + RefreshDeps {}

pub struct Top<D: TopDeps> {
    pub deps: D,
}

impl<D: TopDeps> Top<D> {
    pub async fn top(&self, args: TopArgs) -> Result<(), SkateError> {
        match args.command {
            TopCommands::Pods(args) => self.pods(args).await,
            TopCommands::Nodes(args) => self.nodes(args).await,
        }
    }

    async fn pods(&self, args: TopPodArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        // pods and their containers' usage: the details request, which only `skate ui`'s
        // refresh and this send (design D3)
        let refreshed = api::refreshed_with_details(
            &self.deps,
            &config,
            args.config.context.clone(),
            &InfoScope::listing(ResourceType::Pod),
        )
        .await?;
        if let Some(errors) = refreshed.connect_errors {
            eprintln!("{errors}");
        }
        let state = refreshed
            .state
            .ok_or_else(|| anyhow!("failed to connect to any node"))?;
        let filter = Filter {
            namespace: args.namespace.clone(),
            name: args.id.clone(),
        };
        let pods = top_pods(&state, &refreshed.node_details, &filter);
        match args.output {
            None => print_table(pod_rows(&pods), "No pods found"),
            Some(o) => print(o, &list(pod_metrics(&pods, Local::now()))),
        }
        Ok(())
    }

    async fn nodes(&self, args: TopNodeArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let cluster = config.active_cluster(args.config.context.clone())?;
        let (conns, errors) = self.deps.get().cluster_connect(cluster).await;
        if let Some(errors) = errors {
            eprintln!("{errors}");
        }
        let conns = conns.ok_or_else(|| anyhow!("failed to connect to any node"))?;
        // the host figures `GetInfo` already reports: no details request
        let state = Refresh::<D>::refreshed_state(
            &cluster.name,
            &conns,
            &config,
            &InfoScope::listing(ResourceType::Node),
        )
        .await?;
        let nodes = top_nodes(&state);
        match args.output {
            None => print_table(node_rows(&nodes), "No nodes found"),
            Some(o) => print(o, &list(node_metrics(&nodes, Local::now()))),
        }
        Ok(())
    }
}

/// A pod and what it uses, `None` when its node didn't report it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TopPod {
    pub namespace: String,
    pub name: String,
    pub node: String,
    pub usage: Option<PodUsage>,
}

/// The pods `filter` selects, with their usage.
pub(crate) fn top_pods(
    state: &ClusterState,
    details: &HashMap<String, NodeDetails>,
    filter: &Filter,
) -> Vec<TopPod> {
    let mut usage = api::pod_usage(state, details);
    api::pods(state, filter)
        .into_iter()
        .map(|p| TopPod {
            usage: usage.remove(&(p.node.clone(), p.namespace.clone(), p.name.clone())),
            namespace: p.namespace,
            name: p.name,
            node: p.node,
        })
        .collect()
}

/// A node's CPU and memory in use, and its capacity; `None` without its figures.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TopNode {
    pub name: String,
    /// Cores in use and cores in all.
    pub cpu: Option<(f64, usize)>,
    /// Bytes in use and bytes in all.
    pub memory: Option<(u64, u64)>,
}

pub(crate) fn top_nodes(state: &ClusterState) -> Vec<TopNode> {
    api::node_summaries(state)
        .into_iter()
        .map(|n| TopNode {
            cpu: n
                .cpu_usage_percent
                .zip(n.cpus)
                .filter(|(_, cpus)| *cpus > 0)
                .map(|(pct, cpus)| (pct as f64 / 100.0 * cpus as f64, cpus)),
            memory: n
                .memory_used_mib
                .zip(n.memory_total_mib)
                .filter(|(_, total)| *total > 0)
                .map(|(used, total)| (used << 20, total << 20)),
            name: n.name,
        })
        .collect()
}

const UNKNOWN: &str = "<unknown>";

#[derive(Debug, Tabled, PartialEq)]
pub(crate) struct TopPodRow {
    #[tabled(rename = "NAMESPACE")]
    namespace: String,
    #[tabled(rename = "NAME")]
    name: String,
    #[tabled(rename = "NODE")]
    node: String,
    #[tabled(rename = "CPU(cores)")]
    cpu: String,
    #[tabled(rename = "MEMORY")]
    memory: String,
}

pub(crate) fn pod_rows(pods: &[TopPod]) -> Vec<TopPodRow> {
    pods.iter()
        .map(|p| TopPodRow {
            namespace: p.namespace.clone(),
            name: p.name.clone(),
            node: p.node.clone(),
            cpu: p
                .usage
                .as_ref()
                .map_or(UNKNOWN.to_string(), |u| cores(u.cpu_cores)),
            memory: p
                .usage
                .as_ref()
                .map_or(UNKNOWN.to_string(), |u| memory(u.memory_bytes)),
        })
        .collect()
}

#[derive(Debug, Tabled, PartialEq)]
pub(crate) struct TopNodeRow {
    #[tabled(rename = "NAME")]
    name: String,
    #[tabled(rename = "CPU(cores)")]
    cpu: String,
    #[tabled(rename = "CPU%")]
    cpu_percent: String,
    #[tabled(rename = "MEMORY")]
    memory: String,
    #[tabled(rename = "MEMORY%")]
    memory_percent: String,
}

pub(crate) fn node_rows(nodes: &[TopNode]) -> Vec<TopNodeRow> {
    let pct = |used: f64, total: f64| format!("{:.0}%", used * 100.0 / total);
    nodes
        .iter()
        .map(|n| TopNodeRow {
            name: n.name.clone(),
            cpu: n.cpu.map_or(UNKNOWN.to_string(), |(used, _)| cores(used)),
            cpu_percent: n
                .cpu
                .map_or(UNKNOWN.to_string(), |(used, all)| pct(used, all as f64)),
            memory: n
                .memory
                .map_or(UNKNOWN.to_string(), |(used, _)| memory(used)),
            memory_percent: n.memory.map_or(UNKNOWN.to_string(), |(used, all)| {
                pct(used as f64, all as f64)
            }),
        })
        .collect()
}

/// Cores to two decimals, eg `0.25`.
pub(crate) fn cores(c: f64) -> String {
    format!("{c:.2}")
}

/// Memory in Kubernetes' binary units for a table: `64Mi` up to a gibibyte, then `1.2Gi`.
pub(crate) fn memory(bytes: u64) -> String {
    const MI: f64 = (1u64 << 20) as f64;
    const GI: f64 = (1u64 << 30) as f64;
    match bytes as f64 {
        b if b >= GI => format!("{:.1}Gi", b / GI),
        b => format!("{:.0}Mi", b / MI),
    }
}

/// A CPU quantity in millicores, as metrics objects give it, eg `250m`.
fn cpu_quantity(cores: f64) -> String {
    format!("{:.0}m", cores * 1000.0)
}

/// A memory quantity in kibibytes, as metrics objects give it, eg `65536Ki`.
fn memory_quantity(bytes: u64) -> String {
    format!("{}Ki", bytes / 1024)
}

const METRICS_API: &str = "metrics.k8s.io/v1beta1";

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MetricsList<T> {
    api_version: &'static str,
    kind: &'static str,
    items: Vec<T>,
}

fn list<T>(items: Vec<T>) -> MetricsList<T> {
    MetricsList {
        api_version: "v1",
        kind: "List",
        items,
    }
}

#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct MetricsMeta {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace: Option<String>,
}

#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct Usage {
    cpu: String,
    memory: String,
}

#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct ContainerMetrics {
    name: String,
    usage: Usage,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PodMetrics {
    api_version: &'static str,
    kind: &'static str,
    metadata: MetricsMeta,
    timestamp: String,
    window: &'static str,
    containers: Vec<ContainerMetrics>,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NodeMetrics {
    api_version: &'static str,
    kind: &'static str,
    metadata: MetricsMeta,
    timestamp: String,
    window: &'static str,
    usage: Usage,
}

/// `PodMetrics` for each pod with known usage, as metrics APIs leave out the rest.
pub(crate) fn pod_metrics(pods: &[TopPod], at: DateTime<Local>) -> Vec<PodMetrics> {
    pods.iter()
        .filter_map(|p| {
            let u = p.usage.as_ref()?;
            Some(PodMetrics {
                api_version: METRICS_API,
                kind: "PodMetrics",
                metadata: MetricsMeta {
                    name: p.name.clone(),
                    namespace: Some(p.namespace.clone()),
                },
                timestamp: at.to_rfc3339(),
                window: "0s",
                containers: u
                    .containers
                    .iter()
                    .map(|c| ContainerMetrics {
                        name: c.name.clone(),
                        usage: Usage {
                            cpu: cpu_quantity(c.cpu_cores),
                            memory: memory_quantity(c.memory_bytes),
                        },
                    })
                    .collect(),
            })
        })
        .collect()
}

/// `NodeMetrics` for each node with known figures.
pub(crate) fn node_metrics(nodes: &[TopNode], at: DateTime<Local>) -> Vec<NodeMetrics> {
    nodes
        .iter()
        .filter_map(|n| {
            let ((cores, _), (bytes, _)) = n.cpu.zip(n.memory)?;
            Some(NodeMetrics {
                api_version: METRICS_API,
                kind: "NodeMetrics",
                metadata: MetricsMeta {
                    name: n.name.clone(),
                    namespace: None,
                },
                timestamp: at.to_rfc3339(),
                window: "0s",
                usage: Usage {
                    cpu: cpu_quantity(cores),
                    memory: memory_quantity(bytes),
                },
            })
        })
        .collect()
}

fn print_table<T: Tabled>(rows: Vec<T>, empty: &str) {
    if rows.is_empty() {
        println!("{empty}");
        return;
    }
    let mut table = Table::new(rows);
    table.with(Style::empty());
    println!("{table}");
}

fn print<T: Serialize>(format: TopOutput, value: &T) {
    match format {
        TopOutput::Json => println!("{}", serde_json::to_string_pretty(value).unwrap()),
        TopOutput::Yaml => print!("{}", serde_yaml::to_string(value).unwrap()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::usage::ContainerUse;
    use crate::state::state::NodeStatus;
    use crate::test_helpers::objects::node_state;

    fn usage(cores: f64, mib: u64) -> PodUsage {
        PodUsage {
            cpu_cores: cores,
            memory_bytes: mib << 20,
            memory_limit_bytes: None,
            containers: vec![ContainerUse {
                name: "app".to_string(),
                cpu_cores: cores,
                memory_bytes: mib << 20,
            }],
        }
    }

    fn pod(name: &str, usage: Option<PodUsage>) -> TopPod {
        TopPod {
            namespace: "web".to_string(),
            name: name.to_string(),
            node: "n1".to_string(),
            usage,
        }
    }

    #[test]
    fn pod_rows_show_cores_and_memory_or_unknown() {
        let rows = pod_rows(&[
            pod("api-1", Some(usage(0.25, 64))),
            pod("big", Some(usage(1.5, 1536))),
            pod("new", None),
        ]);
        let cells: Vec<(&str, &str, &str)> = rows
            .iter()
            .map(|r| (r.name.as_str(), r.cpu.as_str(), r.memory.as_str()))
            .collect();
        assert_eq!(
            cells,
            [
                ("api-1", "0.25", "64Mi"),
                ("big", "1.50", "1.5Gi"),
                ("new", "<unknown>", "<unknown>")
            ]
        );
        assert_eq!(rows[0].node, "n1");
    }

    #[test]
    fn node_rows_show_use_against_capacity() {
        let rows = node_rows(&[
            TopNode {
                name: "n1".to_string(),
                cpu: Some((2.0, 4)),
                memory: Some((2 << 30, 8 << 30)),
            },
            TopNode {
                name: "n2".to_string(),
                cpu: None,
                memory: None,
            },
        ]);
        assert_eq!(
            (
                rows[0].cpu.as_str(),
                rows[0].cpu_percent.as_str(),
                rows[0].memory.as_str(),
                rows[0].memory_percent.as_str()
            ),
            ("2.00", "50%", "2.0Gi", "25%")
        );
        assert_eq!(rows[1].cpu, "<unknown>");
    }

    #[test]
    fn top_nodes_reads_the_host_figures() {
        let mut n1 = node_state("n1");
        let si = n1.host_info.as_mut().unwrap().system_info.as_mut().unwrap();
        si.num_cpus = 4;
        si.cpu_usage = 50.0;
        si.used_memory_mib = 2048;
        si.total_memory_mib = 8192;
        let mut n2 = node_state("n2");
        n2.status = NodeStatus::Unhealthy;
        n2.host_info = None;
        let state = ClusterState {
            cluster_name: "test".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![n1, n2],
        };
        assert_eq!(
            top_nodes(&state),
            vec![
                TopNode {
                    name: "n1".to_string(),
                    cpu: Some((2.0, 4)),
                    memory: Some((2 << 30, 8 << 30)),
                },
                TopNode {
                    name: "n2".to_string(),
                    cpu: None,
                    memory: None,
                },
            ]
        );
    }

    #[test]
    fn top_pods_filters_by_namespace_and_name() {
        use crate::test_helpers::objects::WithPod;
        use crate::util::NamespacedName;
        use k8s_openapi::api::core::v1::Pod;
        let pod = |name: &str, ns: &str| Pod {
            metadata: NamespacedName::from(format!("{name}.{ns}").as_str()).into(),
            ..Default::default()
        };
        let state = ClusterState {
            cluster_name: "test".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![
                node_state("n1")
                    .with_pod(&pod("api-1", "web"))
                    .with_pod(&pod("api-2", "web"))
                    .with_pod(&pod("db-0", "data"))
                    .with_pod(&pod("dns", "skate")),
            ],
        };
        let names = |filter: Filter| -> Vec<String> {
            top_pods(&state, &HashMap::new(), &filter)
                .into_iter()
                .map(|p| format!("{}/{}", p.namespace, p.name))
                .collect()
        };
        // without a namespace, everything but skate's own
        let mut all = names(Filter::default());
        all.sort();
        assert_eq!(all, ["data/db-0", "web/api-1", "web/api-2"]);
        let mut web = names(Filter {
            namespace: Some("web".to_string()),
            name: None,
        });
        web.sort();
        assert_eq!(web, ["web/api-1", "web/api-2"]);
        assert_eq!(
            names(Filter {
                namespace: Some("web".to_string()),
                name: Some("api-2".to_string()),
            }),
            ["web/api-2"]
        );
        // no details: usage unknown
        assert!(
            top_pods(&state, &HashMap::new(), &Filter::default())
                .iter()
                .all(|p| p.usage.is_none())
        );
    }

    #[test]
    fn metrics_are_metrics_objects_without_pod_fields() {
        let at = Local::now();
        let pods = [pod("api-1", Some(usage(0.25, 64))), pod("new", None)];
        let yaml = serde_yaml::to_string(&list(pod_metrics(&pods, at))).unwrap();
        let v: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(v["kind"], "List");
        // a pod without usage is left out
        assert_eq!(v["items"].as_sequence().unwrap().len(), 1);
        let item = &v["items"][0];
        assert_eq!(item["apiVersion"], "metrics.k8s.io/v1beta1");
        assert_eq!(item["kind"], "PodMetrics");
        assert_eq!(item["metadata"]["name"], "api-1");
        assert_eq!(item["metadata"]["namespace"], "web");
        assert_eq!(item["window"], "0s");
        assert_eq!(item["containers"][0]["name"], "app");
        assert_eq!(item["containers"][0]["usage"]["cpu"], "250m");
        assert_eq!(item["containers"][0]["usage"]["memory"], "65536Ki");
        for pod_field in ["spec", "status"] {
            assert!(item.get(pod_field).is_none(), "{pod_field}: {yaml}");
        }

        let nodes = [TopNode {
            name: "n1".to_string(),
            cpu: Some((2.0, 4)),
            memory: Some((2 << 30, 8 << 30)),
        }];
        let json = serde_json::to_value(list(node_metrics(&nodes, at))).unwrap();
        let item = &json["items"][0];
        assert_eq!(item["kind"], "NodeMetrics");
        assert!(item["metadata"].get("namespace").is_none());
        assert_eq!(item["usage"]["cpu"], "2000m");
        assert_eq!(item["usage"]["memory"], "2097152Ki");
    }
}
