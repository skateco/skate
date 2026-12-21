//! The UI's everyday actions as typed, non-printing functions, shared with the CLI
//! (openspec change `web-ui-api-actions`). Callers pick the cluster and own any prompts.
use crate::config::Cluster;
use crate::deps::SshManager;
use crate::errors::SkateError;
use crate::node_client::NodeClients;
use crate::object_list_item::ObjectListItem;
use crate::scheduler::DefaultScheduler;
use crate::scheduler::pvc_label;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::system::podman::PodmanPodInfo;
use crate::state::state::ClusterState;
use crate::storage::{pvc_home_node, pvc_stale_copies};
use crate::supported_resources::SupportedResources;
use crate::util::{NamespacedName, SkateLabels};
use anyhow::anyhow;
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

/// Fails unless `kind` can be restarted: a Deployment, StatefulSet or DaemonSet.
pub(crate) fn restartable(kind: &ResourceType) -> Result<(), SkateError> {
    match kind {
        ResourceType::Deployment | ResourceType::StatefulSet | ResourceType::DaemonSet => Ok(()),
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
        .filter(|item| selected(item.object, kind, namespace, name))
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
    lease: Option<crate::write_lease::LeaseWatch>,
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
            let deserialized = SupportedResources::from_record(item.object.deref()).ok();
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
    let scheduler = DefaultScheduler::new().watching(lease);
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
        if let Some(hi) = n.host_info.as_mut()
            && let Some(si) = hi.system_info.as_mut()
            && let Some(v) = &mut si.pods
        {
            v.iter_mut()
                .filter(|item| names.contains(&name_selector(item)))
                .for_each(|item| {
                    item.labels
                        .insert(SkateLabels::Hash.to_string(), "".to_string());
                });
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

/// What each connected node said to a delete.
#[derive(Debug)]
pub(crate) struct DeleteOutcome {
    pub nodes: Vec<NodeDeletion>,
}

#[derive(Debug)]
pub(crate) struct NodeDeletion {
    pub node: String,
    /// The node's output lines, or its error.
    pub result: Result<Vec<String>, String>,
}

/// Removes `kind` `namespace/name` on every connected node, one at a time. A PVC goes
/// through [`delete_pvc`] instead, which checks it isn't in use.
pub(crate) async fn delete(
    conns: &NodeClients,
    kind: &ResourceType,
    namespace: &str,
    name: &str,
    tombstone: bool,
) -> Result<DeleteOutcome, SkateError> {
    if *kind == ResourceType::IngressClass {
        return Err(anyhow::anyhow!(
            "IngressClass deletion requires admin access and a cluster-wide reference check"
        )
        .into());
    }
    if *kind == ResourceType::PersistentVolumeClaim {
        return Err(anyhow::anyhow!("a PersistentVolumeClaim is deleted with delete_pvc").into());
    }
    Ok(remove_everywhere(conns, kind, namespace, name, tombstone).await)
}

/// Removes PVC `namespace/name` on every connected node, unless [`check_pvc_deletable`]
/// refuses it.
pub(crate) async fn delete_pvc(
    conns: &NodeClients,
    state: &ClusterState,
    namespace: &str,
    name: &str,
    tombstone: bool,
) -> Result<DeleteOutcome, SkateError> {
    check_pvc_deletable(state, namespace, name)?;
    Ok(remove_everywhere(
        conns,
        &ResourceType::PersistentVolumeClaim,
        namespace,
        name,
        tombstone,
    )
    .await)
}

async fn remove_everywhere(
    conns: &NodeClients,
    kind: &ResourceType,
    namespace: &str,
    name: &str,
    tombstone: bool,
) -> DeleteOutcome {
    let mut nodes = vec![];
    for conn in &conns.clients {
        let result = match conn
            .remove_resource(kind.clone(), name, namespace, tombstone.then_some(1))
            .await
        {
            Ok((stdout, _)) if stdout.is_empty() => Ok(vec![]),
            Ok((stdout, _)) => Ok(stdout.trim().split('\n').map(str::to_string).collect()),
            Err(e) => Err(e.to_string()),
        };
        nodes.push(NodeDeletion {
            node: conn.node_name(),
            result,
        });
    }
    DeleteOutcome { nodes }
}

/// Refuses to delete PVC `namespace/name` while a pod mounts it (naming the pods), or
/// while its home node, which holds its volumes, is unreachable.
pub(crate) fn check_pvc_deletable(
    state: &ClusterState,
    namespace: &str,
    name: &str,
) -> Result<(), SkateError> {
    let Some(pvc) = DefaultScheduler::pvc_record(state, namespace, name) else {
        return Err(anyhow!("PersistentVolumeClaim {}/{} not found", namespace, name).into());
    };
    let label = pvc_label(name);
    let users: Vec<String> = state
        .filter_pods(&|p| p.namespace() == namespace && p.labels.contains_key(&label))
        .into_iter()
        .map(|(p, n)| format!("{} on node {}", p.name, n.node_name))
        .collect();
    if !users.is_empty() {
        return Err(anyhow!(
            "PersistentVolumeClaim {}/{} is mounted by pod {}; delete the pod first",
            namespace,
            name,
            users.join(", ")
        )
        .into());
    }
    // a CronJob mounts it between runs too (cronjob-pvcs D4)
    let crons: Vec<String> = state
        .catalogue(None, &[ResourceType::CronJob], Some(namespace), None)
        .into_iter()
        .filter(|c| {
            c.object
                .manifest
                .clone()
                .and_then(|m| serde_yaml::from_value(m).ok())
                .and_then(|cron| DefaultScheduler::cron_run_pod(&cron))
                .is_some_and(|pod| crate::scheduler::pod_claims(&pod).iter().any(|c| c == name))
        })
        .map(|c| {
            let node = c.nodes.first().map(|n| n.node_name.as_str()).unwrap_or("-");
            format!("{}/{} on node {}", namespace, c.object.name.name, node)
        })
        .unique()
        .collect();
    if !crons.is_empty() {
        return Err(anyhow!(
            "PersistentVolumeClaim {}/{} is mounted by cronjob {}; delete the cronjob first",
            namespace,
            name,
            crons.join(", ")
        )
        .into());
    }
    // the home node and every node holding a stale copy keep volumes of the PVC
    let unreachable = |node: &str| {
        !state
            .nodes
            .iter()
            .any(|n| n.node_name == node && n.host_info.is_some())
    };
    if let Some(node) = pvc_stale_copies(&pvc).into_keys().find(|n| unreachable(n)) {
        return Err(anyhow!(
            "PersistentVolumeClaim {}/{} has a stale copy on node {}, which is unreachable; it would be left behind",
            namespace,
            name,
            node
        )
        .into());
    }
    if let Some(home) = pvc_home_node(&pvc)
        && unreachable(home)
    {
        return Err(anyhow!(
            "PersistentVolumeClaim {}/{} keeps its volume on node {}, which is unreachable; its volume would be left behind",
            namespace,
            name,
            home
        )
        .into());
    }
    Ok(())
}
