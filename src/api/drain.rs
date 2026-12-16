//! Draining a node (openspec change `drain-nodes`): cordon it and reschedule every object
//! with a pod on it, shared by `skate drain` and the UI. Callers own any prompts.
use crate::errors::SkateError;
use crate::node_client::NodeClients;
use crate::report::{Failure, hang};
use crate::scheduler::{DefaultScheduler, OpType, PlannedOp, ScheduledOperation};
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::InfoScope;
use crate::skatelet::system::podman::{PodmanPodInfo, PodmanPodStatus};
use crate::state::state::{ClusterState, NodeStatus};
use crate::supported_resources::SupportedResources;
use crate::util::{NamespacedName, SkateLabels};
use anyhow::anyhow;
use k8s_openapi::api::core::v1::Pod;

/// What a drain reads from the nodes: pods, and the workloads they belong to.
pub(crate) fn drain_scope() -> InfoScope {
    InfoScope::placing(&[
        ResourceType::Deployment,
        ResourceType::StatefulSet,
        ResourceType::DaemonSet,
        ResourceType::CronJob,
        ResourceType::Pod,
    ])
}

/// Something on the drained node that can't be rescheduled elsewhere (design D3).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Pinned {
    /// What stays, eg `pod web/pg` or `cronjob web/backup`.
    pub what: String,
    pub reason: String,
    /// The pod `--force` stops; `None` for a CronJob, which `--force` leaves (design D4).
    stop: Option<Pod>,
}

impl Pinned {
    /// Whether `--force` stops it.
    pub fn stoppable(&self) -> bool {
        self.stop.is_some()
    }
}

/// What draining a node will do, planned on a copy of the cluster with the node cordoned
/// (design D1).
pub(crate) struct DrainPlan {
    pub node: String,
    /// The operations that reschedule what can move, in plan order.
    ops: Vec<PlannedOp>,
    pub pinned: Vec<Pinned>,
    /// The DaemonSets whose pods keep running on the node, eg `daemonset skate/coredns`:
    /// DaemonSets tolerate cordons, as in Kubernetes (design D2).
    pub kept: Vec<String>,
    /// Failures that leave nothing on the node, eg a replica elsewhere that can't be
    /// placed.
    pub errors: Vec<Failure>,
    /// The cluster as it will be once `ops` have run.
    state: ClusterState,
}

/// How a drain went.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct DrainOutcome {
    /// What `--force` stopped.
    pub stopped: Vec<String>,
    /// What failed or was left on the node.
    pub errors: Vec<Failure>,
}

/// `kind ns/name`, lowercase kind, as drain prints objects.
fn describe(kind: &str, name: &NamespacedName) -> String {
    format!("{} {}/{}", kind.to_lowercase(), name.namespace, name.name)
}

fn pod_name(p: &PodmanPodInfo) -> NamespacedName {
    NamespacedName::from(p.name.as_str())
}

/// The object a pod on the node was applied as: its Deployment, StatefulSet, DaemonSet or
/// CronJob, else the pod itself.
fn owner(p: &PodmanPodInfo) -> (ResourceType, NamespacedName) {
    let ns = p.namespace();
    for (label, kind) in [
        (SkateLabels::Deployment, ResourceType::Deployment),
        (SkateLabels::Statefulset, ResourceType::StatefulSet),
        (SkateLabels::Daemonset, ResourceType::DaemonSet),
        (SkateLabels::Cronjob, ResourceType::CronJob),
    ] {
        if let Some(name) = p.labels.get(&label.to_string()).filter(|n| !n.is_empty()) {
            return (kind, NamespacedName::new(name, &ns));
        }
    }
    // runs played by skate before the cronjob label: `crn-<cronjob>...`, named by
    // `skate.io/name`
    if pod_name(p).name.starts_with("crn-") && !p.name().is_empty() {
        return (ResourceType::CronJob, NamespacedName::new(&p.name(), &ns));
    }
    let name = match p.name() {
        n if n.is_empty() => pod_name(p).name,
        n => n,
    };
    (ResourceType::Pod, NamespacedName::new(&name, &ns))
}

/// Marks `node` cordoned in `state`, as a refresh reports a cordoned node.
fn cordon_in(state: &mut ClusterState, node: &str) -> Result<(), SkateError> {
    let n = state
        .nodes
        .iter_mut()
        .find(|n| n.node_name == node)
        .ok_or_else(|| anyhow!("node {} not found", node))?;
    let si = n
        .host_info
        .as_mut()
        .and_then(|h| h.system_info.as_mut())
        .ok_or_else(|| anyhow!("node {} is unreachable", node))?;
    si.cordoned = true;
    n.status = NodeStatus::Unhealthy;
    n.message = Some("Node is cordoned".into());
    Ok(())
}

fn pods_on(state: &ClusterState, node: &str) -> Vec<PodmanPodInfo> {
    state
        .nodes
        .iter()
        .find(|n| n.node_name == node)
        .map(|n| n.filter_pods(&|_| true))
        .unwrap_or_default()
}

/// What to do with the pods on a node to drain it.
pub(crate) struct DrainTargets {
    /// The objects to reschedule.
    pub targets: Vec<SupportedResources>,
    /// Pods that can't be rescheduled.
    pub pinned: Vec<Pinned>,
    /// DaemonSets whose pods stay, once each.
    pub kept: Vec<String>,
}

/// The objects to reschedule to drain `node` (design D2): the owner of each pod on it,
/// once each, and each CronJob stored on it. DaemonSet pods are left running. A pod whose
/// owner has no stored manifest can't be rescheduled, so it's returned as pinned.
pub(crate) fn drain_targets(state: &ClusterState, node: &str) -> Result<DrainTargets, SkateError> {
    if !state.nodes.iter().any(|n| n.node_name == node) {
        return Err(anyhow!("node {} not found", node).into());
    }
    let mut owners: Vec<(ResourceType, NamespacedName)> = vec![];
    let mut pinned = vec![];
    let mut kept = vec![];
    for pod in pods_on(state, node) {
        let owner = owner(&pod);
        if owner.0 == ResourceType::DaemonSet {
            let ds = describe("daemonset", &owner.1);
            if !kept.contains(&ds) {
                kept.push(ds);
            }
            continue;
        }
        if owner.0 == ResourceType::CronJob {
            // a run: its CronJob moves only if stored here (below), a finished run is
            // left, and one still going finishes where it is
            if matches!(
                pod.status,
                PodmanPodStatus::Running | PodmanPodStatus::Degraded
            ) {
                pinned.push(Pinned {
                    what: describe("pod", &pod_name(&pod)),
                    reason: format!(
                        "a run of {} still going; it finishes on the node",
                        describe("cronjob", &owner.1)
                    ),
                    stop: Some((&pod).into()),
                });
            }
            continue;
        }
        if owners.contains(&owner) {
            continue;
        }
        let stored = state
            .catalogue(
                None,
                std::slice::from_ref(&owner.0),
                Some(&owner.1.namespace),
                Some(&owner.1.name),
            )
            .into_iter()
            .any(|c| c.object.manifest.is_some());
        if stored {
            owners.push(owner);
        } else {
            pinned.push(Pinned {
                what: describe("pod", &pod_name(&pod)),
                reason: format!(
                    "no stored {} to reschedule it from",
                    describe(&owner.0.to_string(), &owner.1)
                ),
                stop: Some((&pod).into()),
            });
        }
    }
    for cron in state.catalogue(Some(node), &[ResourceType::CronJob], None, None) {
        let owner = (ResourceType::CronJob, cron.object.name.clone());
        if cron.object.manifest.is_some() && !owners.contains(&owner) {
            owners.push(owner);
        }
    }
    let targets = owners
        .iter()
        .filter_map(|(kind, name)| {
            state
                .catalogue(
                    None,
                    std::slice::from_ref(kind),
                    Some(&name.namespace),
                    Some(&name.name),
                )
                .into_iter()
                .find(|c| c.object.manifest.is_some())
                .and_then(|c| SupportedResources::from_record(c.object).ok())
        })
        .collect();
    Ok(DrainTargets {
        targets,
        pinned,
        kept,
    })
}

/// What a failed operation leaves on `node`: the pod itself, or the pods (and CronJob) of
/// the object it's for.
fn pinned_by(
    state: &ClusterState,
    pods: &[PodmanPodInfo],
    node: &str,
    op: &ScheduledOperation,
) -> Vec<Pinned> {
    let name = op.resource.name();
    let reason = op.error.clone().unwrap_or_default();
    let pod = |p: &PodmanPodInfo| Pinned {
        what: describe("pod", &pod_name(p)),
        reason: reason.clone(),
        stop: Some(p.into()),
    };
    let mut pinned: Vec<Pinned> = match &op.resource {
        SupportedResources::Pod(_) => pods
            .iter()
            .filter(|p| pod_name(p) == name)
            .map(pod)
            .collect(),
        r => {
            let kind: ResourceType = r.into();
            pods.iter()
                .filter(|p| owner(p) == (kind.clone(), name.clone()))
                .map(pod)
                .collect()
        }
    };
    if let SupportedResources::CronJob(_) = &op.resource
        && !state
            .catalogue(
                Some(node),
                &[ResourceType::CronJob],
                Some(&name.namespace),
                Some(&name.name),
            )
            .is_empty()
    {
        pinned.insert(
            0,
            Pinned {
                what: describe("cronjob", &name),
                reason,
                stop: None,
            },
        );
    }
    pinned
}

/// Plans draining `node` of `state` (design D1, D2, D3) without changing anything.
pub(crate) async fn plan_drain(
    scheduler: &DefaultScheduler,
    conns: &NodeClients,
    state: &ClusterState,
    node: &str,
) -> Result<DrainPlan, SkateError> {
    let mut planned = state.clone();
    cordon_in(&mut planned, node)?;
    let DrainTargets {
        targets,
        mut pinned,
        kept,
    } = drain_targets(&planned, node)?;
    let pods = pods_on(&planned, node);
    let before = planned.clone();
    let (ops, failed) = scheduler.plan_all(conns, &mut planned, targets).await;
    let (bad, mut ops): (Vec<_>, Vec<_>) = ops.into_iter().partition(|p| p.op.error.is_some());
    // a StatefulSet's pods move as an eviction moves them, without its ordering, so a
    // pinned ordinal holds back no other (statefulsets design D5)
    for op in ops.iter_mut() {
        op.gate = None;
    }
    let mut errors = vec![];
    for op in bad.iter().map(|p| &p.op).chain(failed.iter()) {
        let on_node = pinned_by(&before, &pods, node, op);
        if on_node.is_empty() {
            errors.push(Failure {
                what: describe(&op.resource.to_string(), &op.resource.name()),
                node: None,
                reason: op.error.clone().unwrap_or_default(),
            });
        }
        for p in on_node {
            if !pinned.iter().any(|q| q.what == p.what) {
                pinned.push(p);
            }
        }
    }
    Ok(DrainPlan {
        node: node.to_string(),
        ops,
        pinned,
        kept,
        errors,
        state: planned,
    })
}

impl DrainPlan {
    /// The plan as lines to show before confirming (design D5): what's removed, created
    /// and moved, then what stays (or, with `force`, is stopped) and what failed, then the
    /// DaemonSets whose pods keep running.
    pub fn lines(&self, force: bool) -> Vec<String> {
        let mut lines = self.change_lines(force);
        lines.extend(
            self.kept
                .iter()
                .map(|ds| format!("= {ds} keeps its pod on {}", self.node)),
        );
        lines
    }

    fn change_lines(&self, force: bool) -> Vec<String> {
        let mut lines = vec![];
        for p in &self.ops {
            let op = &p.op;
            let what = describe(&op.resource.to_string(), &op.resource.name());
            let node = op
                .node
                .as_ref()
                .map(|n| n.node_name.as_str())
                .unwrap_or("-");
            match op.operation {
                OpType::Delete => lines.push(format!("- {what} removed from {node}")),
                OpType::Create | OpType::Clobber if !op.silent => {
                    lines.push(format!("+ {what} on {node}"))
                }
                OpType::Move => {
                    if let Some(mv) = &op.volume_move {
                        lines.push(format!("⇄ {what} moves: {}", mv.describe()))
                    }
                }
                _ => {}
            }
        }
        for p in &self.pinned {
            let fate = match force && p.stoppable() {
                true => "is stopped on",
                false => "stays on",
            };
            lines.push(format!(
                "✖ {} {fate} {}: {}",
                p.what,
                self.node,
                hang(&p.reason, "  ")
            ));
        }
        lines.extend(
            self.errors
                .iter()
                .map(|e| format!("✖ {}", hang(&e.to_string(), "  "))),
        );
        lines
    }

    /// Whether there's nothing to do: nothing to move, stop or report. DaemonSet pods
    /// that stay don't count.
    pub fn is_empty(&self) -> bool {
        self.change_lines(false).is_empty()
    }
}

/// Runs `plan` (design D1, D3, D4): cordons the node, then reschedules what can move.
/// With `force`, stops the pinned pods on the node too. Fails only if the node can't be
/// cordoned; what failed or was left behind is in the outcome's `errors`.
pub(crate) async fn drain(
    scheduler: &DefaultScheduler,
    conns: &NodeClients,
    plan: DrainPlan,
    force: bool,
) -> Result<DrainOutcome, SkateError> {
    let DrainPlan {
        node,
        mut ops,
        pinned,
        errors: plan_errors,
        mut state,
        ..
    } = plan;
    let conn = conns
        .find(&node)
        .ok_or_else(|| anyhow!("node {} is not connected", node))?;
    conn.cordon(true)
        .await
        .map_err(|e| anyhow!("failed to cordon {}: {}", node, e))?;

    let mut outcome = DrainOutcome::default();
    for p in pinned {
        match (&p.stop, force) {
            (Some(pod), true) => {
                let resource = SupportedResources::Pod(pod.clone());
                let name = resource.name();
                let op = ScheduledOperation::new(OpType::Delete, resource.clone()).node(
                    state
                        .nodes
                        .iter()
                        .find(|n| n.node_name == node)
                        .cloned()
                        .ok_or_else(|| anyhow!("node {} not found", node))?,
                );
                ops.push(PlannedOp {
                    stage: resource.apply_rank(),
                    key: (resource.to_string(), name.namespace, name.name),
                    seq: ops.len(),
                    group: None,
                    home_records: vec![],
                    expect: None,
                    gate: None,
                    op,
                });
                outcome.stopped.push(p.what);
            }
            _ => outcome.errors.push(Failure {
                what: format!("{} stays on {}", p.what, node),
                node: None,
                reason: p.reason,
            }),
        }
    }

    let result = scheduler.run_plan(conns, &mut state, ops).await;
    let failed: Vec<Failure> = result
        .failures()
        .into_iter()
        .map(|op| Failure {
            what: describe(&op.resource.to_string(), &op.resource.name()),
            node: op.node.as_ref().map(|n| n.node_name.clone()),
            reason: op.error.clone().unwrap_or_default(),
        })
        .collect();
    // a stop that failed wasn't a stop
    outcome.stopped.retain(|s| {
        !failed
            .iter()
            .any(|f| f.what == *s && f.node.as_deref() == Some(node.as_str()))
    });
    outcome.errors.extend(failed);
    outcome.errors.extend(plan_errors);
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_client::NodeClient;
    use crate::scheduler::Scheduler;
    use crate::skatelet::system::podman::PodmanPodStatus;
    use crate::storage::{SKATE_LOCAL_CLASS, SKATE_MOVABLE_CLASS};
    use crate::test_helpers::objects::{node_state, stored_record};
    use crate::test_helpers::ssh_mocks::MockNodeClient;
    use std::sync::Arc;

    const BASE: u64 = 102_400_000;

    fn scheduler() -> DefaultScheduler {
        let session = crate::admin_session::testing::ScriptedPrompt::new(&[]).session();
        DefaultScheduler::with_admin_session(Arc::new(session))
    }

    fn no_conns() -> NodeClients {
        NodeClients { clients: vec![] }
    }

    fn cluster(nodes: &[&str]) -> ClusterState {
        ClusterState {
            cluster_name: "test".into(),
            pinned_region: Some(crate::storage::PinnedRegion {
                base: BASE,
                size: 4 * crate::storage::UID_BLOCK,
            }),
            node_rates: Default::default(),
            nodes: nodes
                .iter()
                .map(|n| {
                    let mut node = node_state(n);
                    node.host_info
                        .as_mut()
                        .unwrap()
                        .system_info
                        .as_mut()
                        .unwrap()
                        .pods = Some(vec![]);
                    node
                })
                .collect(),
        }
    }

    fn fixed_up(yaml: &str) -> Vec<SupportedResources> {
        serde_yaml::Deserializer::from_str(yaml)
            .map(|doc| {
                let v = <serde_yaml::Value as serde::Deserialize>::deserialize(doc).unwrap();
                SupportedResources::try_from(&v).unwrap().fixup().unwrap()
            })
            .collect()
    }

    /// Applies `yaml` as `skate apply` would in a dry run, marks its pods running, and
    /// stores the records of Deployments, DaemonSets and Pods, which a dry run leaves to
    /// the nodes.
    async fn apply(state: &mut ClusterState, yaml: &str) {
        let r = scheduler()
            .schedule(&no_conns(), state, fixed_up(yaml), true)
            .await
            .unwrap();
        assert!(r.failures().is_empty(), "{:?}", r.failures());
        for doc in yaml.split("\n---\n") {
            let kind = doc
                .lines()
                .find_map(|l| l.strip_prefix("kind: "))
                .unwrap_or("");
            if !["Deployment", "StatefulSet", "DaemonSet", "Pod"].contains(&kind) {
                continue;
            }
            for n in state.nodes.iter_mut() {
                let si = n.host_info.as_mut().unwrap().system_info.as_mut().unwrap();
                si.resources.push(stored_record(doc, |_| {}));
            }
        }
        for n in state.nodes.iter_mut() {
            for p in n
                .host_info
                .as_mut()
                .unwrap()
                .system_info
                .as_mut()
                .unwrap()
                .pods
                .iter_mut()
                .flatten()
            {
                p.status = PodmanPodStatus::Running;
            }
        }
    }

    /// The node pod `name` (podman name without namespace) runs on.
    fn node_of(state: &ClusterState, name: &str) -> String {
        state
            .nodes
            .iter()
            .find(|n| !n.filter_pods(&|p| pod_name(p).name == name).is_empty())
            .map(|n| n.node_name.clone())
            .unwrap_or_else(|| panic!("no pod {name}"))
    }

    fn deployment(name: &str, replicas: u32, strategy: &str) -> String {
        format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: {name}\n  namespace: web\nspec:\n  replicas: {replicas}\n  strategy: {{type: {strategy}}}\n  selector: {{}}\n  template:\n    spec:\n      containers:\n      - {{name: app, image: busybox}}\n"
        )
    }

    fn bare_pod(name: &str, claims: &[&str]) -> String {
        let volumes: String = claims
            .iter()
            .map(|c| format!("  - {{name: {c}, persistentVolumeClaim: {{claimName: {c}}}}}\n"))
            .collect();
        format!(
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: {name}\n  namespace: web\nspec:\n  containers:\n  - {{name: app, image: busybox}}\n  volumes:\n{volumes}"
        )
    }

    fn pvc(name: &str, class: &str) -> String {
        format!(
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata:\n  name: {name}\n  namespace: web\nspec:\n  storageClassName: {class}\n  resources: {{requests: {{storage: 1Mi}}}}\n"
        )
    }

    const DAEMONSET: &str = "apiVersion: apps/v1\nkind: DaemonSet\nmetadata:\n  name: agent\n  namespace: web\nspec:\n  selector: {}\n  template:\n    spec:\n      containers:\n      - {name: app, image: busybox}\n";

    const CRONJOB: &str = "apiVersion: batch/v1\nkind: CronJob\nmetadata:\n  name: backup\n  namespace: web\nspec:\n  schedule: \"0 * * * *\"\n  jobTemplate:\n    spec:\n      template:\n        spec:\n          containers:\n          - {name: app, image: busybox}\n";

    fn names(targets: &[SupportedResources]) -> Vec<String> {
        targets
            .iter()
            .map(|t| describe(&t.to_string(), &t.name()))
            .collect()
    }

    // --- targets (task 1.1) ----------------------------------------------------

    #[tokio::test]
    async fn targets_are_the_owners_of_the_pods_on_the_node_once_each() {
        let mut state = cluster(&["n1", "n2"]);
        apply(&mut state, &deployment("api", 4, "RollingUpdate")).await;
        apply(&mut state, DAEMONSET).await;
        apply(&mut state, &bare_pod("tool", &[])).await;
        apply(&mut state, CRONJOB).await;
        let n = node_of(&state, "tool");
        let cron_node = state.catalogue(None, &[ResourceType::CronJob], None, None)[0].nodes[0]
            .node_name
            .clone();
        let DrainTargets {
            targets,
            pinned,
            kept,
        } = drain_targets(&state, &n).unwrap();
        assert!(pinned.is_empty(), "{pinned:?}");
        let mut expected = vec!["deployment web/api", "pod web/tool"];
        if cron_node == n {
            expected.push("cronjob web/backup");
        }
        assert_eq!(names(&targets), expected);
        assert_eq!(kept, ["daemonset web/agent"]);
    }

    #[tokio::test]
    async fn a_pod_with_no_stored_owner_is_pinned() {
        let mut state = cluster(&["n1", "n2"]);
        apply(&mut state, &bare_pod("tool", &[])).await;
        let n = node_of(&state, "tool");
        for node in state.nodes.iter_mut() {
            let si = node
                .host_info
                .as_mut()
                .unwrap()
                .system_info
                .as_mut()
                .unwrap();
            si.resources
                .retain(|r| r.resource_type != ResourceType::Pod);
        }
        let DrainTargets {
            targets,
            pinned,
            kept,
        } = drain_targets(&state, &n).unwrap();
        assert!(targets.is_empty());
        assert!(kept.is_empty());
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[0].what, "pod web/tool");
        assert_eq!(
            pinned[0].reason,
            "no stored pod web/tool to reschedule it from"
        );
        assert!(pinned[0].stoppable());
    }

    /// Puts a run pod `crn-<name>` of CronJob `web/backup` on `node`.
    fn add_run(
        state: &mut ClusterState,
        node: &str,
        name: &str,
        labelled: bool,
        status: PodmanPodStatus,
    ) {
        let mut labels = std::collections::BTreeMap::from([
            (SkateLabels::Name.to_string(), "backup".to_string()),
            (SkateLabels::Namespace.to_string(), "web".to_string()),
        ]);
        if labelled {
            labels.insert(SkateLabels::Cronjob.to_string(), "backup".into());
        }
        let n = state
            .nodes
            .iter_mut()
            .find(|n| n.node_name == node)
            .unwrap();
        let si = n.host_info.as_mut().unwrap().system_info.as_mut().unwrap();
        si.pods.get_or_insert_default().push(PodmanPodInfo {
            id: name.into(),
            name: format!("crn-{name}.web"),
            status,
            created: chrono::Local::now(),
            labels,
            containers: None,
        });
    }

    #[tokio::test]
    async fn cronjob_runs_move_nothing_and_a_running_one_is_pinned() {
        let mut state = cluster(&["n1", "n2"]);
        apply(&mut state, CRONJOB).await;
        let cron_node = state.catalogue(None, &[ResourceType::CronJob], None, None)[0].nodes[0]
            .node_name
            .clone();
        let n = if cron_node == "n1" { "n2" } else { "n1" };
        add_run(&mut state, n, "backup", true, PodmanPodStatus::Exited);
        add_run(&mut state, n, "backup-old", false, PodmanPodStatus::Exited);
        add_run(&mut state, n, "backup-now", true, PodmanPodStatus::Running);
        let DrainTargets {
            targets,
            pinned,
            kept,
        } = drain_targets(&state, n).unwrap();
        assert!(targets.is_empty(), "{:?}", names(&targets));
        assert!(kept.is_empty());
        assert_eq!(pinned.len(), 1, "{pinned:?}");
        assert_eq!(pinned[0].what, "pod web/crn-backup-now");
        assert_eq!(
            pinned[0].reason,
            "a run of cronjob web/backup still going; it finishes on the node"
        );
        assert!(pinned[0].stoppable());
    }

    #[test]
    fn an_unknown_node_fails() {
        let state = cluster(&["n1"]);
        let err = drain_targets(&state, "nope").err().unwrap();
        assert!(err.to_string().ends_with("node nope not found"), "{err}");
    }

    // --- planning (task 1.2) ---------------------------------------------------

    async fn plan(state: &ClusterState, node: &str) -> DrainPlan {
        plan_drain(&scheduler(), &no_conns(), state, node)
            .await
            .unwrap()
    }

    fn ops_of(plan: &DrainPlan) -> Vec<(OpType, String, String)> {
        plan.ops
            .iter()
            .filter(|p| !p.op.silent)
            .filter(|p| {
                matches!(
                    p.op.operation,
                    OpType::Delete | OpType::Create | OpType::Move
                )
            })
            .map(|p| {
                (
                    p.op.operation.clone(),
                    p.op.resource.name().name,
                    p.op.node.as_ref().unwrap().node_name.clone(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn a_replica_moves_off_and_the_others_stay() {
        let mut state = cluster(&["n1", "n2"]);
        apply(&mut state, &deployment("api", 2, "RollingUpdate")).await;
        let n = node_of(&state, "dpl-api-0");
        let other = node_of(&state, "dpl-api-1");
        assert_ne!(n, other);
        let plan = plan(&state, &n).await;
        assert!(plan.pinned.is_empty() && plan.errors.is_empty());
        assert_eq!(
            ops_of(&plan),
            [
                (OpType::Delete, "dpl-api-0".into(), n.clone()),
                (OpType::Create, "dpl-api-0".into(), other.clone()),
            ]
        );
        // replica 1 is unchanged where it is
        assert!(plan.ops.iter().any(
            |p| p.op.operation == OpType::Unchanged && p.op.resource.name().name == "dpl-api-1"
        ));
    }

    fn statefulset(replicas: u32, extra: &str) -> String {
        crate::test_helpers::objects::statefulset_yaml("db", "web", replicas, extra)
    }

    #[tokio::test]
    async fn a_statefulset_pod_moves_off_without_gates() {
        let mut state = cluster(&["n1", "n2"]);
        apply(&mut state, &statefulset(2, "")).await;
        let n = node_of(&state, "sts-db-0");
        let other = node_of(&state, "sts-db-1");
        assert_ne!(n, other);
        let plan = plan(&state, &n).await;
        assert!(plan.pinned.is_empty() && plan.errors.is_empty());
        assert_eq!(
            ops_of(&plan),
            [
                (OpType::Delete, "sts-db-0".into(), n.clone()),
                (OpType::Create, "sts-db-0".into(), other.clone()),
            ]
        );
        assert!(plan.ops.iter().all(|p| p.gate.is_none()));
        assert!(drain_scope().includes(&ResourceType::StatefulSet));
    }

    #[tokio::test]
    async fn a_pinned_statefulset_pod_holds_back_no_other() {
        let mut state = cluster(&["n1"]);
        let claims = format!(
            "  volumeClaimTemplates:\n  - metadata: {{name: data}}\n    spec: {{storageClassName: {SKATE_LOCAL_CLASS}, accessModes: [ReadWriteOnce]}}\n"
        );
        apply(&mut state, &statefulset(2, &claims)).await;
        // data-db-1 lost its home node, so its pod may go anywhere
        for n in state.nodes.iter_mut() {
            for r in n
                .host_info
                .as_mut()
                .unwrap()
                .system_info
                .as_mut()
                .unwrap()
                .resources
                .iter_mut()
                .filter(|r| r.name.name == "data-db-1")
            {
                let m = r.manifest.as_mut().unwrap();
                m["metadata"]["annotations"]
                    .as_mapping_mut()
                    .unwrap()
                    .remove(crate::storage::HOME_NODE_ANNOTATION);
            }
        }
        let mut n2 = node_state("n2");
        n2.host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .pods = Some(vec![]);
        state.nodes.push(n2);

        let plan = plan(&state, "n1").await;
        assert_eq!(plan.pinned.len(), 1, "{:?}", plan.lines(false));
        assert_eq!(plan.pinned[0].what, "pod web/sts-db-0");
        assert!(
            plan.pinned[0].reason.contains("data-db-0"),
            "{}",
            plan.pinned[0].reason
        );
        assert_eq!(
            ops_of(&plan),
            [
                (OpType::Delete, "sts-db-1".into(), "n1".into()),
                (OpType::Create, "sts-db-1".into(), "n2".into()),
            ]
        );
        assert!(plan.ops.iter().all(|p| p.gate.is_none()));
    }

    #[tokio::test]
    async fn a_bare_pod_moves() {
        let mut state = cluster(&["n1", "n2"]);
        apply(&mut state, &bare_pod("tool", &[])).await;
        let n = node_of(&state, "tool");
        let other = if n == "n1" { "n2" } else { "n1" };
        let plan = plan(&state, &n).await;
        assert_eq!(
            ops_of(&plan),
            [
                (OpType::Delete, "tool".into(), n.clone()),
                (OpType::Create, "tool".into(), other.into()),
            ]
        );
    }

    #[tokio::test]
    async fn a_daemonset_pod_keeps_running() {
        let mut state = cluster(&["n1", "n2"]);
        apply(&mut state, DAEMONSET).await;
        let plan = plan(&state, "n1").await;
        let ops = ops_of(&plan);
        assert!(ops.is_empty(), "{ops:?}");
        assert!(plan.is_empty());
        assert_eq!(
            plan.lines(false),
            ["= daemonset web/agent keeps its pod on n1"]
        );
    }

    #[tokio::test]
    async fn a_cronjob_moves() {
        let mut state = cluster(&["n1", "n2"]);
        apply(&mut state, CRONJOB).await;
        let n = state.catalogue(None, &[ResourceType::CronJob], None, None)[0].nodes[0]
            .node_name
            .clone();
        let plan = plan(&state, &n).await;
        let ops: Vec<_> = plan
            .ops
            .iter()
            .filter(|p| matches!(p.op.operation, OpType::Delete | OpType::Create))
            .map(|p| {
                (
                    p.op.operation.clone(),
                    p.op.node.as_ref().unwrap().node_name.clone(),
                )
            })
            .collect();
        let other = if n == "n1" { "n2" } else { "n1" };
        assert_eq!(
            ops,
            [(OpType::Delete, n.clone()), (OpType::Create, other.into())]
        );
    }

    #[tokio::test]
    async fn a_recreate_deployment_stops_its_pods_before_starting_any() {
        let mut state = cluster(&["n1", "n2", "n3"]);
        apply(&mut state, &deployment("db", 3, "Recreate")).await;
        let n = node_of(&state, "dpl-db-0");
        let plan = plan(&state, &n).await;
        // the plan groups them, so the executor deletes before it creates (design D7 of
        // planned-parallel-apply)
        let group = Some((
            "Deployment".to_string(),
            "web".to_string(),
            "db".to_string(),
        ));
        assert!(
            plan.ops
                .iter()
                .filter(|p| matches!(p.op.operation, OpType::Delete | OpType::Create))
                .all(|p| p.group == group),
            "{:?}",
            plan.ops.iter().map(|p| &p.group).collect::<Vec<_>>()
        );
        assert_eq!(ops_of(&plan)[0].0, OpType::Delete);
    }

    #[tokio::test]
    async fn a_movable_volume_moves_with_its_pod() {
        let mut state = cluster(&["n1", "n2"]);
        apply(&mut state, &pvc("data", SKATE_MOVABLE_CLASS)).await;
        apply(&mut state, &bare_pod("app", &["data"])).await;
        let n = node_of(&state, "app");
        let plan = plan(&state, &n).await;
        assert!(
            plan.pinned.is_empty() && plan.errors.is_empty(),
            "{:?}",
            plan.lines(false)
        );
        let ops = ops_of(&plan);
        assert_eq!(ops.len(), 1, "{ops:?}");
        assert_eq!(ops[0].0, OpType::Move);
        let lines = plan.lines(false);
        assert!(
            lines.iter().any(|l| l.starts_with(
                "⇄ pod web/app moves: PersistentVolumeClaim web/data (1.0 MiB) from "
            )),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn a_local_volume_pins_its_pod() {
        let mut state = cluster(&["n1", "n2"]);
        apply(&mut state, &pvc("pgdata", SKATE_LOCAL_CLASS)).await;
        apply(&mut state, &bare_pod("pg", &["pgdata"])).await;
        let n = node_of(&state, "pg");
        apply(&mut state, DAEMONSET).await;
        let plan = plan(&state, &n).await;
        assert_eq!(plan.pinned.len(), 1, "{:?}", plan.lines(false));
        assert_eq!(plan.pinned[0].what, "pod web/pg");
        assert!(
            plan.pinned[0].reason.contains("web/pgdata"),
            "{}",
            plan.pinned[0].reason
        );
        assert!(
            plan.pinned[0].reason.contains("is cordoned"),
            "{}",
            plan.pinned[0].reason
        );
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        // the DaemonSet's pod stays too
        assert!(ops_of(&plan).is_empty());
        assert_eq!(plan.kept, ["daemonset web/agent"]);
        let lines = plan.lines(false);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with(&format!("✖ pod web/pg stays on {n}: "))),
            "{lines:?}"
        );
        let forced = plan.lines(true);
        assert!(
            forced
                .iter()
                .any(|l| l.starts_with(&format!("✖ pod web/pg is stopped on {n}: "))),
            "{forced:?}"
        );
    }

    #[tokio::test]
    async fn shared_movable_volumes_pin_their_pods() {
        let mut state = cluster(&["n1", "n2"]);
        apply(&mut state, &pvc("shared", SKATE_MOVABLE_CLASS)).await;
        apply(&mut state, &bare_pod("a", &["shared"])).await;
        apply(&mut state, &bare_pod("b", &["shared"])).await;
        let n = node_of(&state, "a");
        assert_eq!(node_of(&state, "b"), n, "both run beside their volume");
        let plan = plan(&state, &n).await;
        let mut pinned: Vec<_> = plan.pinned.iter().map(|p| p.what.as_str()).collect();
        pinned.sort();
        assert_eq!(
            pinned,
            ["pod web/a", "pod web/b"],
            "{:?}",
            plan.lines(false)
        );
    }

    // --- running (task 1.3) ----------------------------------------------------

    fn conns(names: &[&str]) -> (Vec<MockNodeClient>, NodeClients) {
        let mocks: Vec<_> = names.iter().map(|n| MockNodeClient::new(n)).collect();
        let clients = mocks
            .iter()
            .map(|m| Box::new(m.clone()) as Box<dyn NodeClient>)
            .collect();
        (mocks, NodeClients { clients })
    }

    #[tokio::test]
    async fn drain_cordons_before_moving_anything() {
        let mut state = cluster(&["n1", "n2"]);
        apply(&mut state, &bare_pod("tool", &[])).await;
        let n = node_of(&state, "tool");
        let (mocks, conns) = conns(&["n1", "n2"]);
        let sched = scheduler();
        let plan = plan_drain(&sched, &conns, &state, &n).await.unwrap();
        // planning sends nothing
        assert!(mocks.iter().all(|m| m.calls().is_empty()));
        let outcome = drain(&sched, &conns, plan, false).await.unwrap();
        assert_eq!(outcome, DrainOutcome::default());
        let drained = mocks.iter().find(|m| m.name == n).unwrap().calls();
        assert_eq!(drained[0], ("cordon".to_string(), "true".to_string()));
        assert!(
            drained
                .iter()
                .any(|(op, _)| op == "remove_resource_by_manifest"),
            "{drained:?}"
        );
        let other = mocks.iter().find(|m| m.name != n).unwrap().calls();
        assert!(
            other
                .iter()
                .any(|(op, m)| op == "apply_resource" && m.contains("tool")),
            "{other:?}"
        );
    }

    async fn pinned_state() -> (ClusterState, String) {
        let mut state = cluster(&["n1", "n2"]);
        apply(&mut state, &pvc("pgdata", SKATE_LOCAL_CLASS)).await;
        apply(&mut state, &bare_pod("pg", &["pgdata"])).await;
        let n = node_of(&state, "pg");
        (state, n)
    }

    #[tokio::test]
    async fn pinned_pods_fail_the_drain_after_the_rest_ran() {
        let (mut state, n) = pinned_state().await;
        // replicas spread over both nodes, so some run beside pg
        apply(&mut state, &deployment("api", 4, "RollingUpdate")).await;
        let (mocks, conns) = conns(&["n1", "n2"]);
        let sched = scheduler();
        let plan = plan_drain(&sched, &conns, &state, &n).await.unwrap();
        let outcome = drain(&sched, &conns, plan, false).await.unwrap();
        assert!(outcome.stopped.is_empty());
        assert_eq!(outcome.errors.len(), 1, "{:?}", outcome.errors);
        assert!(
            outcome.errors[0]
                .to_string()
                .starts_with(&format!("pod web/pg stays on {n}: ")),
            "{:?}",
            outcome.errors
        );
        let calls = mocks.iter().find(|m| m.name == n).unwrap().calls();
        // the replicas went; pg didn't
        let removed: Vec<_> = calls
            .iter()
            .filter(|(op, _)| op == "remove_resource_by_manifest")
            .collect();
        assert!(!removed.is_empty(), "{calls:?}");
        assert!(
            removed
                .iter()
                .all(|(_, m)| m.contains("api") && !m.contains("pgdata")),
            "{removed:?}"
        );
    }

    #[tokio::test]
    async fn force_stops_pinned_pods() {
        let (state, n) = pinned_state().await;
        let (mocks, conns) = conns(&["n1", "n2"]);
        let sched = scheduler();
        let plan = plan_drain(&sched, &conns, &state, &n).await.unwrap();
        let outcome = drain(&sched, &conns, plan, true).await.unwrap();
        assert_eq!(outcome.stopped, ["pod web/pg"]);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        let calls = mocks.iter().find(|m| m.name == n).unwrap().calls();
        assert!(
            calls
                .iter()
                .any(|(op, m)| op == "remove_resource_by_manifest" && m.contains("pg")),
            "{calls:?}"
        );
        // pgdata stays: nothing touched it
        assert!(
            !calls
                .iter()
                .any(|(_, m)| m.contains("kind: PersistentVolumeClaim")),
            "{calls:?}"
        );
    }
}
