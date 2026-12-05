//! The UI's everyday actions as typed, non-printing functions, shared with the CLI
//! (openspec change `web-ui-api-actions`). Callers pick the cluster and own any prompts.
use crate::config::Cluster;
use crate::deps::SshManager;
use crate::errors::SkateError;
use crate::node_client::NodeClients;
use crate::object_list_item::ObjectListItem;
use crate::scheduler::DefaultScheduler;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::system::podman::PodmanPodInfo;
use crate::state::state::ClusterState;
use crate::supported_resources::SupportedResources;
use crate::util::{NamespacedName, SkateLabels};
use itertools::Itertools;
use serde_yaml::Value;
use std::ops::Deref;

/// Cordons (`true`) or uncordons (`false`) `node` of `cluster`.
pub(crate) async fn cordon(
    ssh: &dyn SshManager,
    cluster: &Cluster,
    node: &str,
    cordon: bool,
) -> Result<(), SkateError> {
    let node = cluster
        .nodes
        .iter()
        .find(|n| n.name == node)
        .ok_or("node not found".to_string())?;
    let conn = ssh
        .node_connect(cluster, node)
        .await
        .map_err(|e| SkateError::from(anyhow::anyhow!("{}", e)))?;
    conn.cordon(cordon).await?;
    Ok(())
}

/// Fails unless `kind` can be restarted: a Deployment or a DaemonSet.
pub(crate) fn restartable(kind: &ResourceType) -> Result<(), SkateError> {
    match kind {
        ResourceType::Deployment | ResourceType::DaemonSet => Ok(()),
        _ => Err("resource type not supported".to_string().into()),
    }
}

/// The objects of `kind` in `namespace` (only `name`, if given) that `restart` would
/// reschedule, failing with "No resources found" if there are none.
pub(crate) fn restart_targets(
    state: &ClusterState,
    kind: &ResourceType,
    namespace: &str,
    name: Option<&str>,
) -> Result<Vec<NamespacedName>, SkateError> {
    restartable(kind)?;
    let mut state = state.clone();
    let targets = state
        .catalogue_mut(None, &[])
        .iter()
        .filter(|item| selected(&item.object, kind, namespace, name))
        .filter_map(|item| SupportedResources::try_from(item.object.deref()).ok())
        .map(|r| r.name().clone())
        .collect_vec();
    if targets.is_empty() {
        return Err("No resources found".to_string().into());
    }
    Ok(targets)
}

/// Reschedules `targets` of `kind`, as `skate rollout restart` does: clears the stored
/// hash of each object and its pods, so the scheduler sees them as changed. The scheduler
/// prints its progress.
pub(crate) async fn restart(
    conns: &NodeClients,
    state: &mut ClusterState,
    kind: &ResourceType,
    targets: &[NamespacedName],
    dry_run: bool,
) -> Result<(), SkateError> {
    restartable(kind)?;
    let mut catalogue = state.catalogue_mut(None, &[]);
    let resources = catalogue
        .iter_mut()
        .filter(|item| {
            item.object.resource_type == *kind
                && item.object.manifest.is_some()
                && targets.contains(&item.object.name)
        })
        .filter_map(|item| {
            let deserialized = SupportedResources::try_from(item.object.deref()).ok();
            // invalidate the stored hash, so the scheduler sees a change
            item.object.manifest_hash = "".to_string();
            item.object.manifest = item.object.manifest.clone().map(taint_manifest);
            deserialized
        })
        .collect_vec();
    if resources.is_empty() {
        return Err("No resources found".to_string().into());
    }
    let names = resources.iter().map(|s| s.name().clone()).collect_vec();
    let label = format!("skate.io/{}", kind.to_string().to_ascii_lowercase());
    taint_pods(
        state,
        |o| NamespacedName {
            name: o.labels.get(&label).cloned().unwrap_or_default(),
            namespace: o
                .labels
                .get(&SkateLabels::Namespace.to_string())
                .cloned()
                .unwrap_or_default(),
        },
        names,
    );
    let scheduler = DefaultScheduler::new();
    crate::apply::schedule_resources(&scheduler, conns, state, resources, dry_run).await
}

fn taint_manifest(mut v: Value) -> Value {
    v["metadata"]["labels"][SkateLabels::Hash.to_string().as_str()] = Value::from("");
    v
}

pub(crate) fn taint_pods(
    state: &mut ClusterState,
    name_selector: impl Fn(&PodmanPodInfo) -> NamespacedName,
    names: Vec<NamespacedName>,
) {
    state.nodes.iter_mut().for_each(|n| {
        if let Some(hi) = n.host_info.as_mut() {
            if let Some(si) = hi.system_info.as_mut() {
                if let Some(v) = &mut si.pods {
                    v.iter_mut()
                        .filter(|item| names.contains(&name_selector(item)))
                        .for_each(|item| {
                            item.labels
                                .insert(SkateLabels::Hash.to_string(), "".to_string());
                        });
                }
            };
        }
    })
}

/// Whether `restart` targets `object`: the right type, in `namespace`, and named `name`
/// when one was given.
pub(crate) fn selected(
    object: &ObjectListItem,
    resource_type: &ResourceType,
    namespace: &str,
    name: Option<&str>,
) -> bool {
    &object.resource_type == resource_type
        && object.manifest.is_some()
        && object.name.namespace == namespace
        && name.is_none_or(|n| object.name.name == n)
}

/// Starts job `job_name` from CronJob `namespace/name` on the first node holding it, and
/// returns that node. With `wait`, returns once the job has finished.
pub(crate) async fn run_cronjob(
    conns: &NodeClients,
    state: &ClusterState,
    namespace: &str,
    name: &str,
    job_name: &str,
    wait: bool,
) -> Result<String, SkateError> {
    let cjobs = state.catalogue(None, &[ResourceType::CronJob], Some(namespace), Some(name));
    let node = cjobs
        .first()
        .and_then(|c| c.nodes.first())
        .map(|n| n.node_name.clone())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no cronjobs found by name of cronjob/{} in namespace {}",
                name,
                namespace
            )
        })?;
    let conn = conns
        .find(&node)
        .ok_or_else(|| anyhow::anyhow!("node {} is not connected", node))?;
    conn.create_job(namespace, &format!("cronjob/{name}"), job_name, wait)
        .await?;
    Ok(node)
}
