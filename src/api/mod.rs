//! Typed views of a cluster, shared by the CLI and `skate ui` (openspec change
//! `add-web-ui-shell`, design D1). Functions here return data; printing and rendering stay
//! with their callers.
pub(crate) mod actions;
mod config;
mod describe;
pub(crate) mod drain;
mod filter;
mod logs;
pub(crate) mod manifest;
mod network;
mod nodes;
pub(crate) mod overview;
pub(crate) mod pod_source;
mod storage;
pub(crate) mod usage;
mod workloads;

pub(crate) use actions::{
    DeleteOutcome, cordon, delete, delete_pvc, restart, restart_targets, restartable, run_cronjob,
};
pub(crate) use config::{ConfigMapSummary, SecretSummary, configmaps, secrets};
pub(crate) use describe::{
    PvcDescription, describe_configmap, describe_node, describe_pvc, describe_statefulset,
};
pub(crate) use filter::Filter;
pub(crate) use logs::{LogChunk, LogRequest, LogSender, LogStream, logs};
pub(crate) use network::{IngressSummary, ServiceSummary, ingresses, services};
pub(crate) use nodes::{NodeDetail, NodeSummary, node_detail, node_summaries};
pub(crate) use overview::{Attention, Overview, RefreshOutcome, overview};
pub(crate) use storage::{PvcSummary, pvcs};
pub(crate) use usage::{PodKey, PodUsage, pod_usage, with_usage};
pub(crate) use workloads::{
    CronJobSummary, DaemonSetSummary, DeploymentSummary, PodSummary, StatefulSetSummary, cronjobs,
    daemonsets, deployments, node_pods, pods, statefulsets, workload_pods,
};

use crate::config::Config;
use crate::deps::SshManager;
use crate::errors::SkateError;
use crate::node_client::SecretValues;
use crate::object_list_item::ObjectListItem;
use crate::refresh::{Refresh, RefreshDeps};
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::InfoScope;
use crate::skatelet::system::NodeDetails;
use crate::state::state::{ClusterState, NodeStatus};
use futures::future::join_all;
use std::collections::{HashMap, HashSet};

/// The stored objects of `resource_type` in `state` that `filter` selects, one per object
/// across nodes.
fn catalogued<'a>(
    state: &'a ClusterState,
    resource_type: ResourceType,
    filter: &Filter,
) -> Vec<&'a ObjectListItem> {
    state
        .catalogue(
            None,
            &[resource_type],
            Some(filter.namespace()),
            Some(filter.name()),
        )
        .into_iter()
        .map(|c| c.object)
        .collect()
}

/// The outcome of connecting to a cluster and refreshing its state.
pub(crate) struct Refreshed {
    /// The refreshed state, or `None` when no node connected.
    pub state: Option<ClusterState>,
    /// Nodes that failed to connect, as the CLI prints them. A refresh can succeed with
    /// some nodes unreachable.
    pub connect_errors: Option<String>,
    /// Each node's figures that only `skate ui` shows, by node name; a node that didn't
    /// report them is missing (openspec change `web-ui-node-detail`, design D1). Always
    /// empty from [`refreshed_state`].
    pub node_details: HashMap<String, NodeDetails>,
}

/// Connects to the active cluster of `config` over the deploy path and refreshes its state,
/// as `skate get` does. The state is that cluster's, whichever context is current.
pub(crate) async fn refreshed_state<D: RefreshDeps>(
    deps: &D,
    config: &Config,
    context: Option<String>,
    scope: &InfoScope,
) -> Result<Refreshed, SkateError> {
    let mgr: Box<dyn SshManager> = deps.get();
    let cluster = config.active_cluster(context)?;
    let (conns, errors) = mgr.cluster_connect(cluster).await;
    let connect_errors = errors.map(|e| e.to_string());
    let Some(conns) = conns else {
        return Ok(Refreshed {
            state: None,
            connect_errors,
            node_details: HashMap::new(),
        });
    };
    let state = Refresh::<D>::refreshed_state(&cluster.name, &conns, config, scope).await?;
    Ok(Refreshed {
        state: Some(state),
        connect_errors,
        node_details: HashMap::new(),
    })
}

/// Like [`refreshed_state`] limited to `scope`, plus each node's details (load, uptime,
/// kernel and container usage), asked for in parallel. A node that connects and then
/// fails to report its system info is marked `Unhealthy` with the error, instead of
/// failing the whole refresh, and a node that wasn't refreshed has no host info, so stale
/// figures are never shown as current. This is the only sender of `GetNodeDetails`: for
/// `skate ui`'s refresh and `skate top pods` (openspec change `pod-usage`, design D3).
pub(crate) async fn refreshed_with_details<D: RefreshDeps>(
    deps: &D,
    config: &Config,
    context: Option<String>,
    scope: &InfoScope,
) -> Result<Refreshed, SkateError> {
    let mgr: Box<dyn SshManager> = deps.get();
    let cluster = config.active_cluster(context)?;
    let (conns, errors) = mgr.cluster_connect(cluster).await;
    let connect_errors = errors.map(|e| e.to_string());
    let Some(conns) = conns else {
        return Ok(Refreshed {
            state: None,
            connect_errors,
            node_details: HashMap::new(),
        });
    };

    // each node's details alongside its system info, so the refresh waits for the slower
    // of the two
    let results = join_all(conns.clients.iter().map(|c| async move {
        let (info, details) = futures::join!(
            c.get_node_system_info(SecretValues::Redacted(scope)),
            c.get_node_details()
        );
        (c.node_name(), info.map_err(|e| e.to_string()), details.ok())
    }))
    .await;
    let mut infos = Vec::new();
    let mut failed: HashMap<String, String> = HashMap::new();
    let mut node_details = HashMap::new();
    for (node, result, details) in results {
        if let Some(d) = details {
            node_details.insert(node.clone(), d);
        }
        match result {
            Ok(info) => infos.push(info),
            Err(e) => {
                failed.insert(node, e);
            }
        }
    }

    let cluster_name = cluster.name.clone();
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
        node_details,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Cluster, Node};
    use crate::deps::With;
    use crate::node_client::{NodeClient, NodeClientError, NodeClientErrors, NodeClients};
    use crate::test_helpers::ssh_mocks::MockNodeClient;
    use async_trait::async_trait;

    /// A scoped refresh lists what a full one does (openspec change `scoped-refresh`, D5).
    mod scoped_listing {
        use super::*;
        use crate::skatelet::database::resource::ResourceType::{self, *};
        use crate::state::state::NodeState;
        use crate::test_helpers::objects::{WithPod, node_state, stored_record};
        use crate::util::{NamespacedName, SkateLabels};
        use k8s_openapi::api::core::v1::{PersistentVolumeClaimVolumeSource, Pod, PodSpec, Volume};
        use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

        const STORED: [&str; 8] = [
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: api, namespace: web}\nspec:\n  replicas: 2\n  selector: {matchLabels: {app: api}}\n  template:\n    metadata: {labels: {app: api}}\n    spec:\n      containers: [{name: app, image: nginx:1}]\n",
            "apiVersion: apps/v1\nkind: DaemonSet\nmetadata: {name: agent, namespace: web}\nspec:\n  selector: {matchLabels: {app: agent}}\n  template:\n    metadata: {labels: {app: agent}}\n    spec:\n      containers: [{name: app, image: busybox}]\n",
            "apiVersion: v1\nkind: Service\nmetadata: {name: api, namespace: web}\nspec:\n  selector: {app: api}\n  ports: [{port: 80}]\n",
            "apiVersion: networking.k8s.io/v1\nkind: Ingress\nmetadata: {name: api, namespace: web}\nspec:\n  rules: [{host: example.com}]\n",
            "apiVersion: v1\nkind: Secret\nmetadata: {name: db, namespace: web}\nstringData: {password: one}\n",
            "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: cfg, namespace: web}\ndata: {LEVEL: info}\n",
            "apiVersion: batch/v1\nkind: CronJob\nmetadata: {name: backup, namespace: web}\nspec:\n  schedule: '0 * * * *'\n  jobTemplate:\n    spec:\n      template:\n        spec:\n          containers: [{name: job, image: busybox}]\n          restartPolicy: OnFailure\n",
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {name: data, namespace: web}\nspec:\n  storageClassName: skate-local\n  accessModes: [ReadWriteOnce]\n  resources: {requests: {storage: 1Gi}}\n",
        ];

        /// A pod of `owner` (a `skate.io/<kind>` label) in `web`, mounting PVC `data`.
        fn pod(name: &str, owner: SkateLabels, owner_name: &str) -> Pod {
            let mut meta: ObjectMeta = NamespacedName::from(format!("{name}.web").as_str()).into();
            let labels = meta.labels.get_or_insert_default();
            labels.insert(owner.to_string(), owner_name.to_string());
            // how skate marks a pod that mounts a PVC
            labels.insert(crate::scheduler::pvc_label("data"), "data".to_string());
            Pod {
                metadata: meta,
                spec: Some(PodSpec {
                    volumes: Some(vec![Volume {
                        name: "data".to_string(),
                        persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                            claim_name: "data".to_string(),
                            read_only: None,
                        }),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            }
        }

        fn cluster() -> ClusterState {
            let node = |name: &str| -> NodeState {
                let mut n = node_state(name);
                let si = n.host_info.as_mut().unwrap().system_info.as_mut().unwrap();
                si.resources = STORED.iter().map(|y| stored_record(y, |_| {})).collect();
                n
            };
            ClusterState {
                cluster_name: "test".to_string(),
                pinned_region: None,
                node_rates: Default::default(),
                nodes: vec![
                    node("n1")
                        .with_pod(&pod("dpl-api-0", SkateLabels::Deployment, "api"))
                        .with_pod(&pod("dms-agent-n1", SkateLabels::Daemonset, "agent")),
                    node("n2")
                        .with_pod(&pod("dpl-api-1", SkateLabels::Deployment, "api"))
                        .with_pod(&pod("crn-backup-1", SkateLabels::Cronjob, "backup")),
                ],
            }
        }

        fn listed<T: std::fmt::Debug>(
            kind: ResourceType,
            list: fn(&ClusterState, &Filter) -> Vec<T>,
        ) -> (String, String) {
            let full = cluster();
            let scoped = full.scoped(&InfoScope::listing(kind));
            let filter = Filter::default();
            (
                format!("{:?}", list(&scoped, &filter)),
                format!("{:?}", list(&full, &filter)),
            )
        }

        #[test]
        fn listing_shows_what_a_full_refresh_shows() {
            let cases: Vec<(ResourceType, (String, String))> = vec![
                (Pod, listed(Pod, pods)),
                (Deployment, listed(Deployment, deployments)),
                (DaemonSet, listed(DaemonSet, daemonsets)),
                (CronJob, listed(CronJob, cronjobs)),
                (Service, listed(Service, services)),
                (Ingress, listed(Ingress, ingresses)),
                (PersistentVolumeClaim, listed(PersistentVolumeClaim, pvcs)),
                (ConfigMap, listed(ConfigMap, configmaps)),
                (Secret, listed(Secret, secrets)),
                (Node, listed(Node, |s, _| node_summaries(s))),
            ];
            for (kind, (scoped, full)) in cases {
                assert!(full.len() > 10, "{kind}: the fixture lists nothing: {full}");
                assert_eq!(scoped, full, "{kind}");
            }
        }

        #[test]
        fn removing_and_restarting_find_what_a_full_refresh_finds() {
            let full = cluster();
            let scoped = full.scoped(&InfoScope::removing(&[PersistentVolumeClaim]));
            let mounts = |s: &ClusterState| describe_pvc(s, "web", "data");
            assert!(mounts(&full).is_some_and(|d| !d.pods.is_empty()));
            assert_eq!(mounts(&scoped), mounts(&full));

            for kind in [Deployment, DaemonSet] {
                let scoped = full.scoped(&InfoScope::placing(std::slice::from_ref(&kind)));
                let targets =
                    |s: &ClusterState| format!("{:?}", restart_targets(s, &kind, "web", None));
                assert_eq!(targets(&scoped), targets(&full), "{kind}");
            }
        }
    }

    /// Connects to `client` as every node of the cluster, so tests can read its calls.
    #[derive(Clone)]
    struct Recording(MockNodeClient);

    #[async_trait]
    impl SshManager for Recording {
        async fn node_connect(
            &self,
            _: &Cluster,
            _: &Node,
        ) -> Result<Box<dyn NodeClient>, NodeClientError> {
            panic!("node_connect used")
        }
        async fn cluster_connect(
            &self,
            _: &Cluster,
        ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
            let clients = vec![Box::new(self.0.clone()) as Box<dyn NodeClient>];
            (Some(NodeClients { clients }), None)
        }
    }

    impl With<dyn SshManager> for Recording {
        fn get(&self) -> Box<dyn SshManager> {
            Box::new(self.clone())
        }
    }
    impl RefreshDeps for Recording {}

    fn ops(client: &MockNodeClient) -> Vec<String> {
        client.calls().into_iter().map(|(op, _)| op).collect()
    }

    #[tokio::test]
    async fn only_the_ui_s_refresh_asks_for_node_details() {
        let a = Some("api-ctx-a".to_string());
        let client = MockNodeClient::new("a1");
        let r = refreshed_with_details(
            &Recording(client.clone()),
            &config(),
            a.clone(),
            &InfoScope::everything(),
        )
        .await
        .unwrap();
        assert_eq!(r.node_details["a1"].uptime_secs, 3600);
        assert!(ops(&client).contains(&"get_node_details".to_string()));

        let client = MockNodeClient::new("a1");
        let r = refreshed_state(
            &Recording(client.clone()),
            &config(),
            a,
            &InfoScope::everything(),
        )
        .await
        .unwrap();
        assert!(r.node_details.is_empty());
        assert!(
            !ops(&client).contains(&"get_node_details".to_string()),
            "{:?}",
            ops(&client)
        );
    }

    #[tokio::test]
    async fn a_node_without_details_still_refreshes() {
        let client = MockNodeClient::new("a1").failing_node_details("unknown variant");
        let r = refreshed_with_details(
            &Recording(client),
            &config(),
            None,
            &InfoScope::everything(),
        )
        .await
        .unwrap();
        assert!(r.node_details.is_empty());
        let state = r.state.unwrap();
        assert_eq!(state.nodes[0].node_name, "a1");
        assert!(state.nodes[0].host_info.is_some());
    }

    /// Connects to a mock of each node of the cluster it's asked for.
    struct Ssh;

    #[async_trait]
    impl SshManager for Ssh {
        async fn node_connect(
            &self,
            _: &Cluster,
            _: &Node,
        ) -> Result<Box<dyn NodeClient>, NodeClientError> {
            panic!("node_connect used")
        }
        async fn cluster_connect(
            &self,
            cluster: &Cluster,
        ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
            let clients = cluster
                .nodes
                .iter()
                .map(|n| Box::new(MockNodeClient::new(&n.name)) as Box<dyn NodeClient>)
                .collect();
            (Some(NodeClients { clients }), None)
        }
    }

    struct Deps;
    impl With<dyn SshManager> for Deps {
        fn get(&self) -> Box<dyn SshManager> {
            Box::new(Ssh)
        }
    }
    impl RefreshDeps for Deps {}

    /// Clusters `api-ctx-a` (current, node `a1`) and `api-ctx-b` (node `b1`).
    fn config() -> Config {
        let cluster = |name: &str, node: &str| Cluster {
            name: name.to_string(),
            nodes: vec![Node {
                name: node.to_string(),
                host: "127.0.0.1".to_string(),
                subnet_cidr: "20.1.0.0/16".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        Config {
            current_context: Some("api-ctx-a".to_string()),
            clusters: vec![cluster("api-ctx-a", "a1"), cluster("api-ctx-b", "b1")],
        }
    }

    fn names(r: Refreshed) -> Vec<String> {
        r.state
            .unwrap()
            .nodes
            .into_iter()
            .map(|n| n.node_name)
            .collect()
    }

    #[tokio::test]
    async fn a_refresh_is_of_the_cluster_it_connects_to() {
        let b = Some("api-ctx-b".to_string());
        let r = refreshed_with_details(&Deps, &config(), b.clone(), &InfoScope::everything())
            .await
            .unwrap();
        assert_eq!(names(r), vec!["b1"]);
        let r = refreshed_state(&Deps, &config(), b, &InfoScope::everything())
            .await
            .unwrap();
        assert_eq!(names(r), vec!["b1"]);
        // without a context, the current one
        let r = refreshed_with_details(&Deps, &config(), None, &InfoScope::everything())
            .await
            .unwrap();
        assert_eq!(names(r), vec!["a1"]);
    }
}
