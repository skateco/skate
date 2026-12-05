//! Typed views of a cluster, shared by the CLI and `skate ui` (openspec change
//! `add-web-ui-shell`, design D1). Functions here return data; printing and rendering stay
//! with their callers.
mod config;
mod describe;
mod filter;
mod logs;
pub(crate) mod manifest;
mod network;
mod nodes;
pub(crate) mod pod_source;
mod storage;
mod workloads;

pub(crate) use config::{ConfigMapSummary, SecretSummary, configmaps, secrets};
pub(crate) use describe::{PvcDescription, describe_configmap, describe_node, describe_pvc};
pub(crate) use filter::Filter;
pub(crate) use logs::{LogChunk, LogRequest, LogSender, LogStream, logs};
pub(crate) use network::{IngressSummary, ServiceSummary, ingresses, services};
pub(crate) use nodes::{NodeSummary, node_summaries};
pub(crate) use storage::{PvcSummary, pvcs};
pub(crate) use workloads::{
    CronJobSummary, DaemonSetSummary, DeploymentSummary, PodSummary, cronjobs, daemonsets,
    deployments, pods, workload_pods,
};

use crate::config::Config;
use crate::deps::SshManager;
use crate::errors::SkateError;
use crate::node_client::SecretValues;
use crate::object_list_item::ObjectListItem;
use crate::refresh::{Refresh, RefreshDeps};
use crate::skatelet::database::resource::ResourceType;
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
