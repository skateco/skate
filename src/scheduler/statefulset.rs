//! Planning a StatefulSet (openspec change `statefulsets`): one pod per ordinal with a
//! stable name and hostname, PVCs from its claim templates, and the operations ordered by
//! readiness gates (design D2, D4, D5, D7).
use super::{ApplyPlan, DefaultScheduler, OpType, ScheduledOperation};
use crate::node_client::NodeClients;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::InfoScope;
use crate::skatelet::system::podman::{PodmanPodInfo, PodmanPodStatus};
use crate::state::state::ClusterState;
use crate::supported_resources::SupportedResources;
use crate::util::{NamespacedName, SkateLabels, metadata_name};
use anyhow::anyhow;
use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::api::core::v1::{
    PersistentVolumeClaim, PersistentVolumeClaimVolumeSource, Pod, Volume,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;

/// What must happen before an operation starts (design D5): every planned operation of
/// pod `pod` has finished without an error, and, when `ready`, the pod is ready.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Gate {
    pub pod: NamespacedName,
    pub ready: bool,
}

/// How long a gate waits for its pod to be ready (design D6).
pub(crate) const READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
/// How often a gate asks the pod's node (design D6).
pub(crate) const READY_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether a pod is ready (design D6): running, with each of its containers running and
/// healthy, or without a health check.
pub(crate) fn pod_ready(pod: &PodmanPodInfo) -> bool {
    let prefix = format!("{}-", pod.name);
    let containers: Vec<_> = pod
        .containers
        .iter()
        .flatten()
        .filter(|c| !c.is_infra(&prefix))
        .collect();
    pod.status == PodmanPodStatus::Running
        && !containers.is_empty()
        && containers.iter().all(|c| {
            // without the inspected runtime (a failed inspect), its health is unknown
            c.status.eq_ignore_ascii_case("running")
                && c.runtime
                    .as_ref()
                    .is_some_and(|r| r.health.as_deref().is_none_or(|h| h == "healthy"))
        })
}

/// Waits until pod `pod` (its skate name and namespace) on `node` is ready, asking the
/// node every `poll`, for at most `timeout` (design D6). A failed request counts as not
/// ready yet.
pub(crate) async fn wait_ready(
    conns: &NodeClients,
    node: &str,
    pod: &NamespacedName,
    timeout: std::time::Duration,
    poll: std::time::Duration,
) -> Result<(), String> {
    let podman_name = pod.to_string();
    let client = conns
        .find(node)
        .ok_or_else(|| format!("no client for node {}", node))?;
    let scope = InfoScope::one_pod(&podman_name);
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let ready = client
            .get_node_system_info(crate::node_client::SecretValues::Redacted(&scope))
            .await
            .ok()
            .and_then(|h| h.system_info)
            .and_then(|si| si.pods)
            .is_some_and(|pods| pods.iter().any(|p| p.name == podman_name && pod_ready(p)));
        if ready {
            return Ok(());
        }
        if tokio::time::Instant::now() + poll > deadline {
            return Err(format!(
                "pod {} not ready after {}",
                pod.name,
                humantime_secs(timeout)
            ));
        }
        tokio::time::sleep(poll).await;
    }
}

/// `5m`, `30s`: a timeout as the error prints it.
fn humantime_secs(d: std::time::Duration) -> String {
    match d.as_secs() {
        s if s >= 60 && s % 60 == 0 => format!("{}m", s / 60),
        s if s > 0 => format!("{}s", s),
        _ => format!("{}ms", d.as_millis()),
    }
}

/// The skate name of ordinal `n`'s pod of StatefulSet `name`.
pub(crate) fn pod_name(name: &str, n: i32) -> String {
    format!("sts-{}-{}", name, n)
}

/// The PVC of claim template `template` for ordinal `n` of StatefulSet `name`, as in
/// Kubernetes.
pub(crate) fn claim_name(template: &str, name: &str, n: i32) -> String {
    format!("{}-{}-{}", template, name, n)
}

/// The names of `sts`'s claim templates.
fn template_names(sts: &StatefulSet) -> Vec<String> {
    sts.spec
        .iter()
        .flat_map(|s| s.volume_claim_templates.iter().flatten())
        .filter_map(|t| t.metadata.name.clone())
        .collect()
}

/// Whether `sts` orders its pods (`podManagementPolicy` OrderedReady, the default).
fn ordered(sts: &StatefulSet) -> bool {
    sts.spec
        .as_ref()
        .and_then(|s| s.pod_management_policy.as_deref())
        != Some("Parallel")
}

/// How a change to the pod template reaches an ordinal's running pod.
fn replaces(sts: &StatefulSet, n: i32) -> bool {
    let strategy = sts.spec.as_ref().and_then(|s| s.update_strategy.as_ref());
    if strategy.and_then(|u| u.type_.as_deref()) == Some("OnDelete") {
        return false;
    }
    let partition = strategy
        .and_then(|u| u.rolling_update.as_ref())
        .and_then(|r| r.partition)
        .unwrap_or(0);
    n >= partition
}

/// What `plan_pod` planned for one ordinal (design D7).
#[derive(Debug, PartialEq)]
enum Outcome {
    Unchanged,
    Missing,
    /// Its pod is replaced because it's broken: not running, on an unschedulable node, or
    /// with a container whose health check reports `unhealthy`.
    Repaired,
    /// Its running pod is replaced by a changed one.
    Replaced,
    Move,
    Error,
}

/// Whether a running pod is broken (see `Outcome::Repaired`). A container without a
/// health status in the report counts as healthy.
fn broken(pod: &PodmanPodInfo, schedulable: bool) -> bool {
    !schedulable
        || pod.status != PodmanPodStatus::Running
        || pod.containers.iter().flatten().any(|c| {
            c.runtime
                .as_ref()
                .and_then(|r| r.health.as_deref())
                .is_some_and(|h| h == "unhealthy")
        })
}

impl ScheduledOperation {
    /// This operation, gated on `gate`.
    pub(crate) fn gated(mut self, gate: Option<Gate>) -> Self {
        self.gate = gate;
        self
    }
}

impl DefaultScheduler {
    /// The claim groups of `sts`'s pods for the UID-base check and sibling allocation: one
    /// per ordinal, its own template PVCs and the claims its template mounts directly
    /// (design D4).
    pub(super) fn statefulset_claim_groups(sts: &StatefulSet) -> Vec<BTreeSet<String>> {
        let name = sts.metadata.name.clone().unwrap_or_default();
        let direct: BTreeSet<String> = sts
            .spec
            .as_ref()
            .and_then(|s| s.template.spec.as_ref())
            .map(crate::storage::claim_names)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let templates = template_names(sts);
        (0..SupportedResources::statefulset_replicas(sts))
            .map(|n| {
                let mut group = direct.clone();
                group.extend(templates.iter().map(|t| claim_name(t, &name, n)));
                group
            })
            .filter(|g| !g.is_empty())
            .collect()
    }

    /// The PVCs `sts`'s claim templates make that have no record yet, fixed up (design
    /// D4). Existing ones are used as they are.
    pub(super) fn template_pvcs(
        state: &ClusterState,
        sts: &StatefulSet,
    ) -> Result<Vec<PersistentVolumeClaim>, Box<dyn Error>> {
        let me = metadata_name(sts);
        let mut out = vec![];
        for template in sts
            .spec
            .iter()
            .flat_map(|s| s.volume_claim_templates.iter().flatten())
        {
            let t = template.metadata.name.clone().unwrap_or_default();
            for n in 0..SupportedResources::statefulset_replicas(sts) {
                let claim = claim_name(&t, &me.name, n);
                if Self::pvc_record(state, &me.namespace, &claim).is_some() {
                    continue;
                }
                let mut pvc = template.clone();
                pvc.metadata.name = Some(claim.clone());
                pvc.metadata.namespace = Some(me.namespace.clone());
                pvc.metadata
                    .labels
                    .get_or_insert_default()
                    .insert(SkateLabels::Statefulset.to_string(), me.name.clone());
                pvc.status = None;
                let pvc = SupportedResources::PersistentVolumeClaim(pvc).fixup()?;
                crate::validation::validate_resource_names(&pvc)
                    .map_err(|e| anyhow!("PVC {:?} of {}: {}", claim, me, e))?;
                let SupportedResources::PersistentVolumeClaim(pvc) = pvc else {
                    unreachable!()
                };
                out.push(pvc);
            }
        }
        Ok(out)
    }

    /// Ordinal `n`'s pod of `sts` (design D2, D4): named `sts-<name>-<n>`, hostname
    /// `<name>-<n>` (unless on the host network, where the pod has the node's), and its own
    /// PVC for each claim template, with its claims bound.
    fn statefulset_pod(
        state: &ClusterState,
        sts: &StatefulSet,
        template_hash: &str,
        n: i32,
    ) -> Result<Pod, Box<dyn Error>> {
        let me = metadata_name(sts);
        let pod_name = NamespacedName::new(&pod_name(&me.name, n), &me.namespace);
        let mut pod = Self::replica_pod(
            sts.spec.as_ref().map(|s| &s.template),
            &pod_name,
            [
                (SkateLabels::Statefulset.to_string(), me.name.clone()),
                (SkateLabels::Replica.to_string(), n.to_string()),
                (
                    SkateLabels::TemplateHash.to_string(),
                    template_hash.to_string(),
                ),
            ],
        );
        let templates = template_names(sts);
        let own: BTreeSet<String> = templates
            .iter()
            .map(|t| claim_name(t, &me.name, n))
            .collect();
        let spec = pod.spec.get_or_insert_default();
        if !spec.host_network.unwrap_or_default() {
            spec.hostname = Some(format!("{}-{}", me.name, n));
            spec.subdomain = Some(me.name.clone());
        }
        for t in &templates {
            spec.volumes.get_or_insert_default().push(Volume {
                name: t.clone(),
                persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                    claim_name: claim_name(t, &me.name, n),
                    read_only: None,
                }),
                ..Default::default()
            });
        }
        let ordinal = n as u32;
        Self::bind_claims_with(state, &mut pod, &|c| (!own.contains(c)).then_some(ordinal))?;
        Ok(pod)
    }

    /// Plans `sts` (design D7): its record on every node, then scale-down deletes from the
    /// highest ordinal, creates of missing pods from the lowest, and replacements from the
    /// highest, chained by gates unless its pods are managed in parallel.
    pub(super) fn plan_statefulset(
        state: &ClusterState,
        sts: &StatefulSet,
    ) -> Result<ApplyPlan, Box<dyn Error>> {
        let mut sts = sts.clone();
        let me = metadata_name(&sts);
        if me.name.is_empty() {
            return Err(anyhow!("no statefulset name").into());
        }
        let existing = state.catalogue(
            None,
            &[ResourceType::StatefulSet],
            Some(&me.namespace),
            Some(&me.name),
        );
        sts.metadata.generation = Some(Self::next_generation(existing.first()));
        let template_hash =
            Self::stamp_template_hash(&mut sts.metadata, sts.spec.as_ref().map(|s| &s.template));
        let replicas = SupportedResources::statefulset_replicas(&sts);
        let ordered = ordered(&sts);
        let gate = |pod: &str, ready: bool| {
            ordered.then(|| Gate {
                pod: NamespacedName::new(pod, &me.namespace),
                ready,
            })
        };

        let mut ops: Vec<ScheduledOperation> = state
            .nodes
            .iter()
            .map(|n| {
                ScheduledOperation::new(
                    OpType::Create,
                    SupportedResources::StatefulSet(sts.clone()),
                )
                .silent()
                .node(n.clone())
            })
            .collect();

        // scale-down, from the highest ordinal, each after the one above it is gone;
        // `chain` is what the next step waits for
        let mut extra: BTreeMap<i32, Vec<ScheduledOperation>> = BTreeMap::new();
        for (info, node) in state.locate_statefulset_pods(&me.name, &me.namespace) {
            let Some(n) = info
                .labels
                .get(&SkateLabels::Replica.to_string())
                .and_then(|r| r.parse::<i32>().ok())
            else {
                continue;
            };
            if n >= replicas {
                extra.entry(n).or_default().push(
                    ScheduledOperation::new(
                        OpType::Delete,
                        SupportedResources::Pod((&info).into()),
                    )
                    .node(node.clone()),
                );
            }
        }
        let mut chain: Option<Gate> = None;
        for (n, deletes) in extra.into_iter().rev() {
            ops.extend(deletes.into_iter().map(|d| d.gated(chain.clone())));
            chain = gate(&pod_name(&me.name, n), false);
        }

        // what plan_pod plans for each ordinal
        let mut planned: Vec<(i32, Outcome, Vec<ScheduledOperation>)> = vec![];
        for n in 0..replicas {
            let pod = Self::statefulset_pod(state, &sts, &template_hash, n)?;
            let name = metadata_name(&pod);
            let running = state.locate_pods(&name.name, &name.namespace);
            let is_broken = running
                .first()
                .is_some_and(|(info, node)| broken(info, node.schedulable()));
            let mut pod_ops = Self::plan_pod(state, &pod)?;
            let outcome = if pod_ops.iter().any(|o| o.error.is_some()) {
                Outcome::Error
            } else if pod_ops.iter().any(|o| o.operation == OpType::Move) {
                Outcome::Move
            } else if !pod_ops.iter().any(|o| o.operation == OpType::Create) {
                Outcome::Unchanged
            } else if running.is_empty() {
                Outcome::Missing
            } else if is_broken {
                Outcome::Repaired
            } else {
                Outcome::Replaced
            };
            // OnDelete and ordinals below the partition keep a changed pod that still
            // runs; deletes of its duplicates on other nodes stay
            let outcome = match (outcome, running.first()) {
                (Outcome::Replaced, Some((_, node))) if !replaces(&sts, n) => {
                    let keep = node.node_name.clone();
                    pod_ops.retain(|o| {
                        o.operation == OpType::Delete
                            && o.node.as_ref().is_some_and(|d| d.node_name != keep)
                    });
                    pod_ops.push(
                        ScheduledOperation::new(OpType::Unchanged, SupportedResources::Pod(pod))
                            .node((*node).clone()),
                    );
                    Outcome::Unchanged
                }
                (o, _) => o,
            };
            planned.push((n, outcome, pod_ops));
        }

        // missing and broken pods come up from the lowest ordinal, each after the one
        // below it is ready (also an unchanged one), the first after the scale-down
        let mut rest = vec![];
        let mut replaced = vec![];
        for (n, outcome, pod_ops) in planned {
            match outcome {
                Outcome::Missing | Outcome::Repaired => {
                    let g = match n {
                        0 => chain.clone(),
                        _ => gate(&pod_name(&me.name, n - 1), true),
                    };
                    ops.extend(pod_ops.into_iter().map(|o| o.gated(g.clone())));
                    chain = gate(&pod_name(&me.name, n), true);
                }
                Outcome::Replaced => replaced.push((n, pod_ops)),
                // before the pod above it, so that pod's gate sees the failure
                Outcome::Error => ops.extend(pod_ops),
                Outcome::Unchanged | Outcome::Move => rest.extend(pod_ops),
            }
        }
        // changed pods are replaced from the highest ordinal down, each after the step
        // before it
        for (n, pod_ops) in replaced.into_iter().rev() {
            let own = pod_name(&me.name, n);
            let g = chain.clone().filter(|c| c.pod.name != own);
            ops.extend(pod_ops.into_iter().map(|o| o.gated(g.clone())));
            chain = gate(&own, true);
        }
        ops.extend(rest);

        Ok(ApplyPlan {
            actions: HashMap::from([(me, ops)]),
        })
    }
}
