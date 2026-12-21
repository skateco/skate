pub(crate) mod cluster_ips;
mod filter;
mod least_pods;
mod node_name;
pub(crate) mod node_ports;
mod node_resources_fit;
mod plugins;
mod pod_scheduler;
mod priority_sort;
mod resource_allocation;
mod statefulset;
mod unschedulable;
pub(crate) mod volume_locality;
pub(crate) use node_ports::NODE_PORTS_FEATURE;

use crate::admin_session::{AdminSession, ClusterAdmin};
use crate::gateway_session::NODE_CONCURRENCY;
use crate::node_client::{NodeClient, NodeClients};
use crate::scheduler::pod_scheduler::PodScheduler;
pub(crate) use crate::scheduler::statefulset::{Gate, pod_ready};
use crate::scheduler::volume_locality::{DEFAULT_VOLUME_SIZE, VolumeLocality};
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::system::podman::PodmanPodStatus;
use crate::spec::cert::ClusterIssuer;
use crate::state::state::{CatalogueItem, ClusterState, ConflictReason, NodeState};
use crate::storage::{
    HOME_NODE_ANNOTATION, IMPLICIT_LABEL, MOVABLE_PROVISIONER, MoveParams, SKATE_LOCAL_CLASS,
    SKATE_MOVABLE_CLASS, UID_BASE_ANNOTATION, UID_BASE_LABEL, UID_OWNER_ANNOTATION,
    allocate_uid_base, claim_key, claim_names, class_move_params, parse_volume_name, pvc_class,
    pvc_home_node, pvc_move_rate, pvc_size_bytes, pvc_uid_base, pvc_uid_owner, resolve_class,
    set_annotation, uid_base_clash, volume_name,
};
use crate::supported_resources::SupportedResources;
use crate::util::{
    CROSS_EMOJI, NamespacedName, SkateLabels, hash_k8s_resource, metadata_name, pod_template_hash,
    set_template_hash_label,
};
use crate::volume_move::{NodeTransfer, SizeSource, Stop, VolumeMove, VolumeTransfer, run_move};
use anyhow::{Context, anyhow};
use async_trait::async_trait;
use colored::Colorize;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use itertools::Itertools;
use k8s_openapi::Metadata;
use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, RollingUpdateDeployment};
use k8s_openapi::api::batch::v1::CronJob;
use k8s_openapi::api::core::v1::{
    ConfigMap, PersistentVolumeClaim, PersistentVolumeClaimSpec, Pod, PodSpec, PodTemplateSpec,
    Secret, Service,
};
use k8s_openapi::api::networking::v1::Ingress;
use k8s_openapi::api::storage::v1::StorageClass;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::sync::Arc;

#[derive(Debug)]
pub struct ScheduleResult {
    pub placements: Vec<ScheduledOperation>,
}

impl ScheduleResult {
    /// The operations that failed: rejected by a node, unreachable, or unschedulable.
    pub fn failures(&self) -> Vec<&ScheduledOperation> {
        self.placements
            .iter()
            .filter(|p| p.error.is_some())
            .collect()
    }

    /// `Err` naming each failed operation if any failed. Each failure has already been
    /// printed as it happened, so this is only the summary that sets the exit code.
    pub fn check(&self) -> Result<(), Box<dyn Error>> {
        let failures = self.failures();
        if failures.is_empty() {
            return Ok(());
        }
        let failures: Vec<_> = failures
            .iter()
            .map(|op| crate::report::Failure {
                what: format!("{} {}", op.resource, op.resource.name()),
                node: op.node.as_ref().map(|n| n.node_name.clone()),
                reason: op.error.clone().unwrap_or_default(),
            })
            .collect();
        Err(anyhow!(
            "{} operation(s) failed:\n{}",
            failures.len(),
            crate::report::summary(&failures).join("\n")
        )
        .into())
    }
}

#[async_trait(? Send)]
pub trait Scheduler {
    async fn schedule(
        &self,
        conns: &NodeClients,
        state: &mut ClusterState,
        objects: Vec<SupportedResources>,
        dry_run: bool,
    ) -> Result<ScheduleResult, Box<dyn Error>>;
}

pub struct DefaultScheduler {
    pod_scheduler: PodScheduler,
    /// Credentials for admin-path operations (`needs_admin_path`). The password is only
    /// prompted when one is first needed.
    admin: Arc<AdminSession>,
    /// Copies volumes between nodes for planned moves.
    transfer: Arc<dyn VolumeTransfer>,
    /// Moves up-to-date Deployment replicas to spread them evenly over the nodes
    /// (`cluster reschedule --rebalance`); see `rebalance_replicas`.
    rebalance: bool,
    lease: crate::write_lease::LeaseWatch,
    /// Plans against the whole cluster but keeps only this node's operations.
    only_on: Option<String>,
    /// How long, and how often, a readiness gate asks for its pod (statefulsets D6).
    ready_wait: (std::time::Duration, std::time::Duration),
}

#[derive(Debug, Clone, PartialEq)]
pub enum OpType {
    Info,
    Create,
    Clobber,
    Delete,
    Unchanged,
    /// Move a pod and its `skate-movable` volumes to another node. The operation's
    /// resource is the pod, its node the target, and `volume_move` the details.
    Move,
}

impl OpType {
    pub fn symbol(&self) -> String {
        match self {
            OpType::Clobber => "~".green().bold(),
            OpType::Info => "[i]".blue().bold(),
            OpType::Create => "+".green().bold(),
            OpType::Delete => "-".red().bold(),
            OpType::Unchanged => "".blue().bold(),
            OpType::Move => "⇄".yellow().bold(),
        }
        .to_string()
    }

    /// What applying the operation did, for log lines: a clobber replaces an existing
    /// resource, so it's an update, not a creation.
    pub fn applied(&self) -> &'static str {
        match self {
            OpType::Clobber => "updated",
            OpType::Move => "moved",
            _ => "created",
        }
    }
}

#[derive(Debug, PartialEq, Clone)]
pub struct ScheduledOperation {
    pub resource: SupportedResources,
    pub node: Option<NodeState>,
    pub operation: OpType,
    pub error: Option<String>,
    pub silent: bool,
    /// Set on `OpType::Move` operations.
    pub volume_move: Option<Box<VolumeMove>>,
    /// Set in planning on a pod (or CronJob) create: the PVC records it makes its node the
    /// home of, written to every node once the create succeeds (design D7).
    pub(crate) home_records: Vec<SupportedResources>,
    /// What must happen before the operation starts (statefulsets design D5).
    pub(crate) gate: Option<Gate>,
}

impl ScheduledOperation {
    pub fn new(op: OpType, resource: SupportedResources) -> Self {
        ScheduledOperation {
            resource,
            node: None,
            operation: op,
            error: None,
            silent: false,
            volume_move: None,
            home_records: vec![],
            gate: None,
        }
    }
    pub fn silent(mut self) -> Self {
        self.silent = true;
        self
    }
    pub fn node(mut self, n: NodeState) -> Self {
        self.node = Some(n);
        self
    }
    pub fn error(mut self, err: String) -> Self {
        self.error = Some(err);
        self
    }
}

#[derive(Debug, PartialEq)]
pub struct ApplyPlan {
    pub actions: HashMap<NamespacedName, Vec<ScheduledOperation>>,
}

#[derive(Debug)]
pub struct RejectedNode {
    pub node_name: String,
    pub reason: String,
}

/// Where [`DefaultScheduler::pvc_placement`] puts a pod.
#[derive(Debug)]
enum Placement {
    /// No PVC of the pod has a home node: score every node.
    Free,
    Home(NodeState),
    Move(Box<VolumeMove>, NodeState),
}

pub struct NodeSelection {
    pub selected: Option<NodeState>,
    pub rejected: Vec<RejectedNode>,
}

// 3 types of planning:
// 1 per node (service, ingress, secret)
// maybe > 0 per node (daemonset)
// distributed (pod, cron)
/// Whether a resource touches a namespace the gateway reserves for admin operations
/// (`skate`: coredns, ingress, the ClusterIssuer), so it must go through the admin path.
/// The rule is the gateway's own, so the two can't drift.
pub(crate) fn needs_admin_path(resource: &SupportedResources) -> bool {
    crate::skatelet::gateway::resource_namespaces(resource)
        .iter()
        .any(|ns| crate::skatelet::gateway::RESERVED_NAMESPACES.contains(&ns.as_str()))
}

/// Applies a serialized resource on a node, through the gateway unless it targets an
/// admin-only namespace, in which case it elevates with `admin`.
pub(crate) async fn apply_on_node(
    client: &dyn NodeClient,
    admin: ClusterAdmin<'_>,
    resource: &SupportedResources,
    manifest: &str,
) -> Result<(String, String), Box<dyn Error>> {
    if needs_admin_path(resource) {
        client.apply_resource_admin(admin, manifest).await
    } else {
        client.apply_resource(manifest).await
    }
}

/// Removes a serialized resource from a node, through the gateway unless it targets an
/// admin-only namespace, in which case it elevates with `admin`.
pub(crate) async fn remove_on_node(
    client: &dyn NodeClient,
    admin: ClusterAdmin<'_>,
    resource: &SupportedResources,
    manifest: &str,
) -> Result<(String, String), Box<dyn Error>> {
    if needs_admin_path(resource) {
        client
            .remove_resource_by_manifest_admin(admin, manifest)
            .await
    } else {
        client.remove_resource_by_manifest(manifest).await
    }
}

/// The label marking a pod as mounting PVC `claim`, so the client can tell which pods
/// use a PVC from node state alone.
pub(crate) fn pvc_label(claim: &str) -> String {
    format!("pvc.skate.io/{}", claim)
}

/// The PVCs a pod mounts, from its [`pvc_label`]s.
pub(crate) fn pod_claims(pod: &Pod) -> Vec<String> {
    labels_claims(
        pod.metadata
            .labels
            .iter()
            .flatten()
            .map(|(k, _)| k.as_str()),
    )
}

pub(crate) fn labels_claims<'a>(keys: impl Iterator<Item = &'a str>) -> Vec<String> {
    keys.filter_map(|k| k.strip_prefix("pvc.skate.io/"))
        .map(str::to_string)
        .collect()
}

/// Only skatelets with the Wave 2 renderer understand the image-owned TLS
/// settings. Feature negotiation works for prerelease and locally built binaries.
pub(crate) const INGRESS_TRANSPORT_FEATURE: &str = "ingress-transport-v1";

pub(crate) const LEGACY_INGRESS_IMAGE: &str = "ghcr.io/skateco/nginx-ingress@sha256:ce379a407db13c4789f00d260371556dee7aa186ee0f3b94396fee01ee6dfff1";

fn is_legacy_ingress_image(image: &str) -> bool {
    match image.split_once('@') {
        None => image == "ghcr.io/skateco/nginx-ingress:1.0.6",
        Some(("ghcr.io/skateco/nginx-ingress" | "ghcr.io/skateco/nginx-ingress:1.0.6", digest)) => {
            LEGACY_INGRESS_IMAGE
                .split_once('@')
                .is_some_and(|(_, expected)| digest == expected)
        }
        _ => false,
    }
}

pub(crate) fn check_ingress_compatibility(state: &ClusterState) -> anyhow::Result<()> {
    let mut incompatible = Vec::new();
    for node in &state.nodes {
        match node.system_info() {
            None => incompatible.push(format!("{}: reconnect the node and retry", node.node_name)),
            Some(info)
                if ![INGRESS_TRANSPORT_FEATURE, crate::ingress_access::FEATURE]
                    .iter()
                    .all(|feature| info.features.iter().any(|f| f == feature)) =>
            {
                incompatible.push(format!(
                    "{}: outdated skatelet. Run `skate upgrade node {}` with the matching CLI",
                    node.node_name, node.node_name
                ))
            }
            _ => {}
        }
    }
    anyhow::ensure!(
        incompatible.is_empty(),
        "Cannot replace ingress. Check these nodes:\n{}",
        incompatible.join("\n")
    );
    Ok(())
}

impl DefaultScheduler {
    /// A scheduler with its own admin session, which asks for the sudo password (see
    /// `AdminSession::for_cli`) if an admin-path resource is scheduled.
    pub fn new() -> Self {
        Self::with_admin_session(Arc::new(AdminSession::for_cli()))
    }

    /// A scheduler sharing `admin` with the rest of the command, so the sudo password is
    /// prompted at most once.
    pub fn with_admin_session(admin: Arc<AdminSession>) -> Self {
        DefaultScheduler {
            pod_scheduler: PodScheduler::new(),
            admin,
            transfer: Arc::new(NodeTransfer),
            rebalance: false,
            lease: Default::default(),
            only_on: None,
            ready_wait: (statefulset::READY_TIMEOUT, statefulset::READY_POLL),
        }
    }

    pub fn watching(mut self, lease: Option<crate::write_lease::LeaseWatch>) -> Self {
        self.lease = lease.unwrap_or_default();
        self
    }

    /// A scheduler like this one that plans against the whole cluster state but runs
    /// only the operations on `node` (`skate create node`), so the new node gets what the
    /// other nodes have.
    pub(crate) fn only_on(&self, node: &str) -> Self {
        DefaultScheduler {
            pod_scheduler: PodScheduler::new(),
            admin: self.admin.clone(),
            transfer: self.transfer.clone(),
            rebalance: self.rebalance,
            lease: self.lease.clone(),
            only_on: Some(node.to_string()),
            ready_wait: self.ready_wait,
        }
    }

    /// Spreads each Deployment's replicas evenly over the nodes as it plans them.
    pub fn rebalancing(mut self, rebalance: bool) -> Self {
        self.rebalance = rebalance;
        self
    }

    /// Waits at most `timeout` for a gated pod to be ready, asking every `poll`.
    #[cfg(test)]
    pub(crate) fn with_ready_wait(
        mut self,
        timeout: std::time::Duration,
        poll: std::time::Duration,
    ) -> Self {
        self.ready_wait = (timeout, poll);
        self
    }

    /// Uses `transfer` to copy volumes for planned moves.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn with_volume_transfer(mut self, transfer: Arc<dyn VolumeTransfer>) -> Self {
        self.transfer = transfer;
        self
    }
    fn next_generation(existing: Option<&CatalogueItem>) -> i64 {
        if let Some(existing_gen) = existing.and_then(|m| Some(m.object.generation.clone())) {
            if existing_gen > 0 {
                return existing_gen + 1;
            } else {
                return 1;
            }
        };
        1
    }

    /// The generation for a record hashed as `new_hash`: the latest copy's when its content
    /// is the same, one past it when it changed. Without a copy, `incoming` (the generation
    /// the manifest already has, eg one copied to a new node) or 1. Records are written only to
    /// nodes whose copy differs, so bumping on every apply would leave identical copies on
    /// the other nodes looking a generation behind.
    fn generation_for(
        existing: Option<&CatalogueItem>,
        new_hash: &str,
        incoming: Option<i64>,
    ) -> i64 {
        let held_at_latest = |e: &CatalogueItem| {
            e.object.manifest_hash == new_hash
                || e.conflict.iter().any(|c| {
                    c.reason == ConflictReason::Diverged && c.object.manifest_hash == new_hash
                })
        };
        match existing.map(|e| (e.object.generation, held_at_latest(e))) {
            Some((generation, true)) if generation > 0 => generation,
            Some((generation, _)) if generation > 0 => generation + 1,
            Some(_) => 1,
            None => incoming.filter(|g| *g > 0).unwrap_or(1),
        }
    }

    /// Hashes a workload's Pod template once and stores it as the workload's
    /// `skate.io/template-hash` annotation; generated Pods carry it as a label.
    fn stamp_template_hash(meta: &mut ObjectMeta, template: Option<&PodTemplateSpec>) -> String {
        // a CronJob's stored template carries the label (its runs are played from it); a
        // record applied again (eg from `get -o yaml`) must hash as it did without it
        let mut template = template.cloned().unwrap_or_default();
        if let Some(labels) = template.metadata.as_mut().and_then(|m| m.labels.as_mut()) {
            labels.remove(&SkateLabels::TemplateHash.to_string());
        }
        let hash = pod_template_hash(&template);
        meta.annotations
            .get_or_insert_with(Default::default)
            .insert(SkateLabels::TemplateHash.to_string(), hash.clone());
        hash
    }

    /// A warning for each claim `ds` mounts: DaemonSet claims aren't PVCs, so each node's
    /// pod mounts a plain podman volume named after the claim (cronjob-pvcs D5).
    fn daemonset_claim_warnings(ds: &DaemonSet) -> Vec<String> {
        let name = metadata_name(ds);
        ds.spec
            .as_ref()
            .and_then(|s| s.template.spec.as_ref())
            .map(claim_names)
            .unwrap_or_default()
            .into_iter()
            .unique()
            .map(|claim| {
                format!(
                    "warning: DaemonSet {}/{} mounts claim {} as a plain podman volume on each node; DaemonSet claims aren't PersistentVolumeClaims, so the volume is shared with other namespaces using that name and gets no stable owner",
                    name.namespace, name.name, claim
                )
            })
            .collect()
    }

    /// How many characters of a node's machine id name its DaemonSet pods.
    const DAEMONSET_POD_SUFFIX_LEN: usize = 8;

    /// Each node's DaemonSet pod suffix: the start of its machine id, which stays the same
    /// when the node is renamed. Fails if a node reports none, or two share one (eg VMs
    /// cloned with their `/etc/machine-id`), since their pods would then share a name.
    fn daemonset_pod_suffixes(
        state: &ClusterState,
    ) -> Result<HashMap<String, String>, Box<dyn Error>> {
        let mut suffixes: HashMap<String, String> = HashMap::new();
        for node in state.nodes.iter().filter(|n| n.runs_daemonsets()) {
            let id = node
                .host_info
                .as_ref()
                .map(|h| h.machine_id.as_str())
                .unwrap_or_default();
            let suffix: String = id.chars().take(Self::DAEMONSET_POD_SUFFIX_LEN).collect();
            if suffix.len() < Self::DAEMONSET_POD_SUFFIX_LEN {
                return Err(anyhow!(
                    "node {} reports no machine id (/etc/machine-id), which names its DaemonSet pods",
                    node.node_name
                )
                .into());
            }
            if let Some((other, _)) = suffixes.iter().find(|(_, s)| **s == suffix) {
                return Err(anyhow!(
                    "nodes {} and {} have machine ids starting {}, so their DaemonSet pods would share a name; give one a new /etc/machine-id",
                    other,
                    node.node_name,
                    suffix
                )
                .into());
            }
            suffixes.insert(node.node_name.clone(), suffix);
        }
        Ok(suffixes)
    }

    fn plan_daemonset(state: &ClusterState, ds: &DaemonSet) -> Result<ApplyPlan, Box<dyn Error>> {
        let mut ds = ds.clone();
        let daemonset_name = ds
            .metadata
            .name
            .clone()
            .ok_or(anyhow!("no daemonset name"))?;

        let ns = ds.metadata.namespace.clone().unwrap_or("".to_string());
        if ns == "skate" && daemonset_name == "nginx-ingress" {
            // Keep the legacy image available as a rollback target.
            let legacy = ds
                .spec
                .as_ref()
                .and_then(|spec| spec.template.spec.as_ref())
                .and_then(|pod| pod.containers.iter().find(|c| c.name == "nginx"))
                .and_then(|c| c.image.as_deref())
                .is_some_and(is_legacy_ingress_image);
            if !legacy {
                check_ingress_compatibility(state)?;
            }
        }
        let existing_daemonset = state.catalogue(
            None,
            &[ResourceType::DaemonSet],
            Some(&ns),
            Some(&daemonset_name),
        );
        ds.metadata.generation = Some(Self::next_generation(existing_daemonset.first()));
        for warning in Self::daemonset_claim_warnings(&ds) {
            eprintln!("{}", warning);
        }
        let template_hash =
            Self::stamp_template_hash(&mut ds.metadata, ds.spec.as_ref().map(|s| &s.template));

        let default_ops: Vec<_> = state
            .nodes
            .iter()
            .map(|n| {
                ScheduledOperation::new(OpType::Create, SupportedResources::DaemonSet(ds.clone()))
                    .silent()
                    .node(n.clone())
            })
            .collect();

        let mut actions = HashMap::from([(metadata_name(&ds), default_ops)]);

        let schedulable_nodes = state.nodes.iter().filter(|n| n.runs_daemonsets());
        let unschedulable_nodes = state.nodes.iter().filter(|n| !n.runs_daemonsets());

        for node in unschedulable_nodes {
            let existing_pods = node.filter_pods(&|p| {
                let Some(ds_name) = p.labels.get(&SkateLabels::Daemonset.to_string()) else {
                    return false;
                };

                let Some(ns_name) = p.labels.get(&SkateLabels::Namespace.to_string()) else {
                    return false;
                };

                ds_name == &daemonset_name && ns_name == &ns
            });
            for pod_info in existing_pods {
                let pod: Pod = (&pod_info).into();
                let name =
                    NamespacedName::from(pod.metadata.name.clone().unwrap_or_default().as_str());
                let op = ScheduledOperation::new(OpType::Delete, SupportedResources::Pod(pod))
                    .node(node.clone());
                match actions.get_mut(&name) {
                    Some(ops) => ops.push(op),
                    None => {
                        actions.insert(name, vec![op]);
                    }
                };
            }
        }

        let pod_suffixes = Self::daemonset_pod_suffixes(state)?;
        for node in schedulable_nodes {
            let node_name = node.node_name.clone();
            let mut pod_spec = ds
                .spec
                .clone()
                .map(|s| s.template)
                .and_then(|t| t.spec)
                .unwrap_or_default();

            // inherit daemonset labels
            let mut meta = ds
                .spec
                .as_ref()
                .and_then(|s| s.template.metadata.clone())
                .unwrap_or_default();

            let name = format!("dms-{}-{}", daemonset_name, pod_suffixes[&node_name]);

            let ns_name = NamespacedName {
                name: name.clone(),
                namespace: ns.clone(),
            };

            meta.name = Some(ns_name.to_string());
            meta.namespace = Some(ns.clone());

            let mut labels = meta.labels.clone().unwrap_or_default();
            labels.insert(SkateLabels::Name.to_string(), name.clone());
            labels.insert(SkateLabels::Daemonset.to_string(), daemonset_name.clone());
            labels.insert(SkateLabels::TemplateHash.to_string(), template_hash.clone());
            meta.labels = Some(labels);

            // bind to specific node
            pod_spec.node_selector = Some({
                let mut selector = pod_spec.node_selector.unwrap_or_default();
                selector.insert(SkateLabels::Nodename.to_string(), node_name.clone());
                selector
            });

            let pod = Pod {
                metadata: meta,
                spec: Some(pod_spec),
                status: None,
            };

            // its pods here under any other name (eg named after the node, as before, or
            // after another node) go first
            let stale: Vec<_> = node
                .filter_pods(&|p| {
                    p.labels.get(&SkateLabels::Daemonset.to_string()) == Some(&daemonset_name)
                        && p.labels.get(&SkateLabels::Namespace.to_string()) == Some(&ns)
                        && NamespacedName::from(p.name.as_str()) != ns_name
                })
                .iter()
                .map(|p| {
                    ScheduledOperation::new(OpType::Delete, SupportedResources::Pod(p.into()))
                        .node(node.clone())
                })
                .collect();
            let result = Self::plan_pod(state, &pod)?;
            actions.insert(ns_name, [stale, result].concat());
        }

        Ok(ApplyPlan { actions })
    }

    fn plan_deployment(state: &ClusterState, d: &Deployment) -> Result<ApplyPlan, Box<dyn Error>> {
        Self::plan_deployment_with(state, d, false)
    }

    /// Plans `d` by its strategy, spreading its replicas evenly first if `rebalance`.
    fn plan_deployment_with(
        state: &ClusterState,
        d: &Deployment,
        rebalance: bool,
    ) -> Result<ApplyPlan, Box<dyn Error>> {
        // check if  there are more pods than replicas running
        // cull them if so
        let strategy = d
            .spec
            .clone()
            .unwrap_or_default()
            .strategy
            .unwrap_or_default();

        let is_rolling = match strategy.type_.clone().unwrap_or_default().as_str() {
            "RollingUpdate" => true,
            "" | "Recreate" => false,
            _ => {
                return Err(anyhow!(
                    "unrecognised strategy {}",
                    strategy.type_.unwrap_or_default()
                )
                .into());
            }
        };

        if is_rolling {
            return Self::plan_deployment_rolling_update(
                state,
                d,
                strategy.rolling_update.unwrap_or_default(),
                rebalance,
            );
        }
        Self::plan_deployment_recreate(state, d, rebalance)
    }

    fn plan_deployment_rolling_update(
        state: &ClusterState,
        d: &Deployment,
        _: RollingUpdateDeployment,
        rebalance: bool,
    ) -> Result<ApplyPlan, Box<dyn Error>> {
        let actions = Self::plan_deployment_generic(state, d, rebalance)?;

        // max unavailable = 25% == 75% must be available
        // max surge = 25% == max 125% number of pods
        // deploy
        // deploy to max surge
        // delete to max unavail
        // deploy to max surge
        // etc

        // TODO - respect max surge and max unavailable
        // will require parallelism.
        // And an OpType::Parallel

        Ok(actions)

        //
    }

    fn plan_deployment_recreate(
        state: &ClusterState,
        d: &Deployment,
        rebalance: bool,
    ) -> Result<ApplyPlan, Box<dyn Error>> {
        let plan = Self::plan_deployment_generic(state, d, rebalance)?;

        // have one top level key, with all the actions, sorted by delete, create, unchanged

        let mut new_actions = vec![];

        for (_, v) in plan.actions {
            new_actions.extend(v)
        }

        new_actions = new_actions
            .into_iter()
            .sorted_by(|a, _| match a.operation {
                OpType::Delete => Ordering::Less,
                OpType::Create => Ordering::Greater,
                _ => Ordering::Equal,
            })
            .collect();

        Ok(ApplyPlan {
            actions: HashMap::from([(metadata_name(d), new_actions)]),
        })
    }

    fn plan_deployment_generic(
        state: &ClusterState,
        d: &Deployment,
        rebalance: bool,
    ) -> Result<ApplyPlan, Box<dyn Error>> {
        let mut d = d.clone();

        let deployment_name = d.metadata.name.clone().unwrap_or("".to_string());
        let ns = d.metadata.namespace.clone().unwrap_or("".to_string());

        let existing_deployment = state.catalogue(
            None,
            &[ResourceType::Deployment],
            Some(&ns),
            Some(&deployment_name),
        );
        d.metadata.generation = Some(Self::next_generation(existing_deployment.first()));
        let template_hash =
            Self::stamp_template_hash(&mut d.metadata, d.spec.as_ref().map(|s| &s.template));

        let replicas = d.spec.as_ref().and_then(|s| s.replicas).unwrap_or(0);

        if deployment_name.is_empty() {
            return Err(anyhow!("no deployment name").into());
        }

        let default_ops: Vec<_> = state
            .nodes
            .iter()
            .map(|n| {
                ScheduledOperation::new(OpType::Create, SupportedResources::Deployment(d.clone()))
                    .silent()
                    .node(n.clone())
            })
            .collect();

        let mut actions: HashMap<_, Vec<_>> = HashMap::from([(metadata_name(&d), default_ops)]);

        // regardless what happens, overwrite the deployment manifest to reflect the current one

        let existing_pods = state.locate_deployment_pods(&deployment_name, &ns);

        let existing_pods: Vec<_> = existing_pods
            .into_iter()
            .map(|(dp, node)| {
                let replica = dp
                    .labels
                    .get(&SkateLabels::Replica.to_string())
                    .unwrap_or(&"0".to_string())
                    .clone();
                let replica = replica.parse::<u32>().unwrap_or(0);
                (dp, node, replica)
            })
            .sorted_by_key(|(_, _, replica)| *replica)
            .rev()
            .collect();

        if existing_pods.len() > replicas as usize {
            // cull the extra pods
            for (pod_info, node, replica) in existing_pods {
                if replica >= replicas as u32 {
                    let pod: Pod = (&pod_info).into();
                    let name = NamespacedName::from(
                        pod.metadata.name.clone().unwrap_or_default().as_str(),
                    );
                    let op = ScheduledOperation::new(OpType::Delete, SupportedResources::Pod(pod))
                        .node(node.clone());
                    match actions.get_mut(&name) {
                        Some(ops) => ops.push(op),
                        None => {
                            actions.insert(name, vec![op]);
                        }
                    };
                }
            }
        }

        for i in 0..replicas {
            // name format needs to be <type>.<fqn>.<replica>
            let name = format!("dpl-{}-{}", deployment_name, i);
            let ns_name = NamespacedName {
                name: name.clone(),
                namespace: ns.clone(),
            };
            let mut pod = Self::replica_pod(
                d.spec.as_ref().map(|s| &s.template),
                &ns_name,
                [
                    (SkateLabels::Deployment.to_string(), deployment_name.clone()),
                    (SkateLabels::Replica.to_string(), i.to_string()),
                    (SkateLabels::TemplateHash.to_string(), template_hash.clone()),
                ],
            );
            // each replica gets its own volume per claim (design D5)
            Self::bind_claims(state, &mut pod, Some(i as u32))?;

            let result = Self::plan_pod(state, &pod)?;

            match actions.get_mut(&ns_name) {
                Some(ops) => ops.extend(result),
                None => {
                    actions.insert(ns_name, result);
                }
            };
        }

        if rebalance {
            Self::rebalance_replicas(state, &ns, &deployment_name, replicas, &mut actions);
        }

        Ok(ApplyPlan { actions })
    }

    /// A workload's pod built from its `template`: named `<name>.<ns>` (the name kube play
    /// gives the podman pod), with the template's labels plus `skate.io/name` and `labels`.
    fn replica_pod(
        template: Option<&PodTemplateSpec>,
        name: &NamespacedName,
        labels: impl IntoIterator<Item = (String, String)>,
    ) -> Pod {
        let mut meta = template
            .and_then(|t| t.metadata.clone())
            .unwrap_or_default();
        meta.name = Some(name.to_string());
        meta.namespace = Some(name.namespace.clone());
        let mut all = meta.labels.unwrap_or_default();
        all.insert(SkateLabels::Name.to_string(), name.name.clone());
        all.extend(labels);
        meta.labels = Some(all);
        Pod {
            metadata: meta,
            spec: Some(template.and_then(|t| t.spec.clone()).unwrap_or_default()),
            status: None,
        }
    }

    /// Spreads a Deployment's replicas: a node may run at most `ceil(replicas / nodes)` of
    /// them, over the schedulable nodes. An up-to-date replica on a node over that moves
    /// (deleted there, created on the node the pod scheduler picks among those under it),
    /// so replicas left on few nodes by a cordon or drain spread out again on the next
    /// apply or reschedule. A replica mounting PVCs stays with its volumes, and one with
    /// nowhere to go stays.
    fn rebalance_replicas(
        state: &ClusterState,
        ns: &str,
        deployment: &str,
        replicas: i32,
        actions: &mut HashMap<NamespacedName, Vec<ScheduledOperation>>,
    ) {
        let nodes: Vec<&NodeState> = state.nodes.iter().filter(|n| n.schedulable()).collect();
        if nodes.len() < 2 || replicas < 2 {
            return;
        }
        let cap = (replicas as usize).div_ceil(nodes.len());
        let mut counts: BTreeMap<String, usize> =
            nodes.iter().map(|n| (n.node_name.clone(), 0)).collect();
        // (replica, its node), for the up-to-date replicas that may move
        let mut movable = vec![];
        for i in 0..replicas {
            let name = NamespacedName {
                name: format!("dpl-{}-{}", deployment, i),
                namespace: ns.to_string(),
            };
            let Some(ops) = actions.get(&name) else {
                continue;
            };
            // where it ends up; a create without a node is placed later
            let Some(op) = ops.iter().rev().find(|op| {
                matches!(
                    op.operation,
                    OpType::Unchanged | OpType::Create | OpType::Clobber | OpType::Move
                )
            }) else {
                continue;
            };
            let Some(node) = op.node.as_ref() else {
                continue;
            };
            if let Some(c) = counts.get_mut(&node.node_name) {
                *c += 1;
            }
            let free =
                matches!(&op.resource, SupportedResources::Pod(p) if pod_claims(p).is_empty());
            if ops.len() == 1 && op.operation == OpType::Unchanged && free {
                movable.push((name, node.node_name.clone()));
            }
        }

        let scheduler = PodScheduler::new();
        // the highest replicas move first
        for (name, source) in movable.into_iter().rev() {
            if counts.get(&source).copied().unwrap_or(0) <= cap {
                continue;
            }
            let Some(ops) = actions.get_mut(&name) else {
                continue;
            };
            let SupportedResources::Pod(pod) = ops[0].resource.clone() else {
                continue;
            };
            let under: Vec<NodeState> = nodes
                .iter()
                .filter(|n| n.node_name != source && counts[&n.node_name] < cap)
                .map(|n| (*n).clone())
                .collect();
            let Some(target) = scheduler.choose_node(&under, &pod).selected else {
                continue;
            };
            let Some((info, from)) = state
                .locate_pods(&name.name, &name.namespace)
                .into_iter()
                .find(|(_, n)| n.node_name == source)
            else {
                continue;
            };
            *counts.get_mut(&source).unwrap() -= 1;
            *counts.get_mut(&target.node_name).unwrap() += 1;
            *ops = vec![
                ScheduledOperation::new(OpType::Delete, SupportedResources::Pod((&info).into()))
                    .node(from.clone()),
                ScheduledOperation::new(OpType::Create, SupportedResources::Pod(pod)).node(target),
            ];
        }
    }

    fn plan_pod(
        state: &ClusterState,
        object: &Pod,
    ) -> Result<Vec<ScheduledOperation>, Box<dyn Error>> {
        let mut new_pod = object.clone();

        let new_hash = hash_k8s_resource(&mut new_pod);

        let name = metadata_name(object);

        // podman keeps neither node selectors nor requests: smuggle them as labels,
        // after hashing so they don't change the pod's hash
        if let Some(spec) = new_pod.spec.as_ref() {
            let requests = crate::spec::pod_helpers::get_requests(spec)?;
            let request_labels = crate::spec::node_helpers::requests_labels(&requests);
            if !request_labels.is_empty() {
                new_pod
                    .metadata_mut()
                    .labels
                    .get_or_insert_default()
                    .extend(request_labels);
            }
        }
        if let Some(spec) = new_pod.spec.as_ref() {
            if let Some(ns) = &spec.node_selector {
                let selector_labels = ns
                    .iter()
                    .map(|(k, v)| (format!("nodeselector/{}", k), v.clone()));
                let mut labels = new_pod.metadata().labels.clone().unwrap_or_default();
                labels.extend(selector_labels);
                new_pod.metadata_mut().labels = Some(labels)
            }
        }

        let existing_pods = state.locate_pods(&name.name, &name.namespace);

        // existing pods with same name (duplicates if more than 1)
        // sort by replicas descending
        let cull_actions: Vec<_> = match existing_pods.len() {
            0 | 1 => vec![], // none or 1 already, that's ok
            _ => existing_pods.as_slice()[1..]
                .iter()
                .map(|(pod_info, node)| {
                    ScheduledOperation::new(
                        OpType::Delete,
                        SupportedResources::Pod(pod_info.into()),
                    )
                    .node((**node).clone())
                })
                .collect(),
        };

        let existing_pod = &existing_pods.first();

        // A pod mounting a `skate-local` PVC with a home node runs there or nowhere
        // (local design D4); one mounting `skate-movable` PVCs may move with its volumes
        // (movable design D1). When it can't be placed, the existing pod is left running
        // and nothing is created elsewhere.
        let placement = match Self::pvc_placement(state, &new_pod) {
            Ok(p) => p,
            Err(e) => {
                let op = ScheduledOperation::new(OpType::Info, SupportedResources::Pod(new_pod))
                    .error(e);
                return Ok([cull_actions, vec![op]].concat());
            }
        };

        let unchanged = existing_pod.is_some_and(|(pod_info, node)| {
            let previous_hash = pod_info
                .labels
                .get(&SkateLabels::Hash.to_string())
                .cloned()
                .unwrap_or_default();
            previous_hash == new_hash
                && pod_info.status == PodmanPodStatus::Running
                && (node.schedulable()
                    || (crate::scheduler::unschedulable::is_daemonset_pod(&new_pod)
                        && node.runs_daemonsets()))
        });

        let op = |operation: OpType, node: Option<NodeState>| ScheduledOperation {
            resource: SupportedResources::Pod(new_pod.clone()),
            node,
            operation,
            error: None,
            silent: false,
            volume_move: None,
            home_records: vec![],
            gate: None,
        };
        let existing_node = existing_pod.map(|(_, node)| (**node).clone());
        let actions = match (unchanged, placement) {
            (true, _) => vec![op(OpType::Unchanged, existing_node)],
            (false, Placement::Move(mut mv, target)) => {
                // the move stops a pod running on the source itself; one elsewhere goes now
                let mut ops = vec![];
                match existing_pod {
                    Some((pod_info, node)) if node.node_name == mv.source => {
                        mv.stop = Some(Stop::Pod(Box::new(pod_info.into())));
                    }
                    Some(_) => ops.push(op(OpType::Delete, existing_node)),
                    None => {}
                }
                let mut m = op(OpType::Move, Some(target));
                m.volume_move = Some(mv);
                ops.push(m);
                ops
            }
            (false, placement) => {
                let home = match placement {
                    Placement::Home(n) => Some(n),
                    _ => None,
                };
                match existing_node {
                    Some(n) => vec![op(OpType::Delete, Some(n)), op(OpType::Create, home)],
                    None => vec![op(OpType::Create, home)],
                }
            }
        };

        Ok([cull_actions, actions].concat())
    }

    fn plan_cronjob(state: &ClusterState, cron: &CronJob) -> Result<ApplyPlan, Box<dyn Error>> {
        let name = metadata_name(cron);

        let mut new_cron = cron.clone();

        let existing_cron = state.catalogue(
            None,
            &[ResourceType::CronJob],
            Some(&name.namespace),
            Some(&name.name),
        );
        let existing_cron = existing_cron.first();
        // the job's pods are played from the stored template, so the label goes into it
        let template_hash = Self::stamp_template_hash(
            &mut new_cron.metadata,
            new_cron
                .spec
                .as_ref()
                .and_then(|s| s.job_template.spec.as_ref())
                .map(|s| &s.template),
        );
        if let Some(template) = new_cron
            .spec
            .as_mut()
            .and_then(|s| s.job_template.spec.as_mut())
            .map(|s| &mut s.template)
        {
            set_template_hash_label(
                &mut template
                    .metadata
                    .get_or_insert_with(Default::default)
                    .labels,
                &template_hash,
            );
            // the runs mount the claims' PVC volumes (cronjob-pvcs D1)
            Self::bind_template_claims(state, &name.namespace, template)?;
        }

        let new_hash = hash_k8s_resource(&mut new_cron);
        new_cron.metadata.generation = Some(Self::generation_for(
            existing_cron,
            &new_hash,
            cron.metadata.generation,
        ));
        let existing_node = existing_cron
            .and_then(|c| c.nodes.first())
            .map(|n| (*n).clone());

        // placed like a pod mounting the same PVCs (cronjob-pvcs D2); when it can't be
        // placed, the existing CronJob is left in place
        let placement = match Self::cron_run_pod(&new_cron) {
            Some(pod) => match Self::pvc_placement(state, &pod) {
                Ok(p) => p,
                Err(e) => {
                    let op = ScheduledOperation::new(
                        OpType::Info,
                        SupportedResources::CronJob(new_cron),
                    )
                    .error(e);
                    return Ok(ApplyPlan {
                        actions: HashMap::from([(name, vec![op])]),
                    });
                }
            },
            None => Placement::Free,
        };

        let unchanged = existing_cron.is_some_and(|c| {
            let node = c.nodes.first();
            c.object.manifest_hash == new_hash
                && node.is_some_and(|n| n.schedulable())
                && match &placement {
                    Placement::Home(home) => node.is_some_and(|n| n.node_name == home.node_name),
                    Placement::Move(..) => false,
                    Placement::Free => true,
                }
        });

        let op = |operation: OpType, node: Option<NodeState>| {
            let mut op =
                ScheduledOperation::new(operation, SupportedResources::CronJob(new_cron.clone()));
            op.node = node;
            op
        };
        let actions = match (unchanged, placement) {
            (true, _) => vec![op(OpType::Unchanged, existing_node)],
            (false, Placement::Move(mut mv, target)) => {
                // the move suspends and removes a CronJob on the source itself; one
                // elsewhere goes now
                let mut ops = vec![];
                match (existing_cron, &existing_node) {
                    (Some(c), Some(n)) if n.node_name == mv.source => {
                        let stored = c
                            .object
                            .manifest
                            .clone()
                            .and_then(|m| serde_yaml::from_value::<CronJob>(m).ok())
                            .ok_or_else(|| {
                                anyhow!(
                                    "cronjob {} has no stored manifest on {}",
                                    name,
                                    n.node_name
                                )
                            })?;
                        mv.stop = Some(Stop::CronJob(Box::new(stored)));
                    }
                    (_, Some(n)) => ops.push(op(OpType::Delete, Some(n.clone()))),
                    _ => {}
                }
                let mut m = op(OpType::Move, Some(target));
                m.volume_move = Some(mv);
                ops.push(m);
                ops
            }
            (false, placement) => {
                let home = match placement {
                    Placement::Home(n) => Some(n),
                    _ => None,
                };
                match existing_node {
                    Some(n) => vec![op(OpType::Delete, Some(n)), op(OpType::Create, home)],
                    None => vec![op(OpType::Create, home)],
                }
            }
        };

        Ok(ApplyPlan {
            actions: HashMap::from([(name, actions)]),
        })
    }

    /// Binds the claims of a CronJob's pod `template` in namespace `ns` to their PVC
    /// volumes, as [`Self::bind_claims`] does for a pod: the stored template then carries
    /// the volume names and labels each run is played with (cronjob-pvcs D1).
    fn bind_template_claims(
        state: &ClusterState,
        ns: &str,
        template: &mut PodTemplateSpec,
    ) -> Result<(), Box<dyn Error>> {
        let meta = template.metadata.get_or_insert_with(Default::default);
        let mut pod = Pod {
            metadata: ObjectMeta {
                namespace: Some(ns.to_string()),
                labels: meta.labels.take(),
                ..Default::default()
            },
            spec: template.spec.take(),
            status: None,
        };
        let bound = Self::bind_claims(state, &mut pod, None);
        meta.labels = pod.metadata.labels;
        template.spec = pod.spec;
        bound
    }

    /// The pod a run of `cron` starts, as the node builds it, with the template's labels
    /// (so its PVC labels) and named like the run's podman pod, `crn-<name>.<ns>`.
    pub(crate) fn cron_run_pod(cron: &CronJob) -> Option<Pod> {
        let name = metadata_name(cron);
        let template = &cron.spec.as_ref()?.job_template.spec.as_ref()?.template;
        template.spec.as_ref()?;
        let mut pod = crate::admission::cronjob_pod(
            &cron.metadata,
            template,
            &format!("crn-{}.{}", name.name, name.namespace),
        );
        pod.metadata
            .labels
            .get_or_insert_with(Default::default)
            .insert(SkateLabels::Name.to_string(), format!("crn-{}", name.name));
        Some(pod)
    }

    fn plan_secret(state: &ClusterState, secret: &Secret) -> Result<ApplyPlan, Box<dyn Error>> {
        let redacted = secret
            .string_data
            .iter()
            .flatten()
            .any(|(_, v)| v == crate::skatelet::system::REDACTED_SECRET_VALUE);
        if redacted {
            return Err(format!(
                "refusing to apply Secret {}: it holds redacted values ({}), which would overwrite the real ones",
                metadata_name(secret),
                crate::skatelet::system::REDACTED_SECRET_VALUE
            )
            .into());
        }
        let mut new_secret = secret.clone();
        let ns_name = metadata_name(&new_secret);
        let new_hash = hash_k8s_resource(&mut new_secret);
        new_secret.metadata.generation = Some(Self::generation_for(
            state
                .catalogue(
                    None,
                    &[ResourceType::Secret],
                    Some(&ns_name.namespace),
                    Some(&ns_name.name),
                )
                .first(),
            &new_hash,
            secret.metadata.generation,
        ));
        Ok(Self::plan_on_every_node(
            state,
            ResourceType::Secret,
            ns_name,
            &new_hash,
            SupportedResources::Secret(new_secret),
        ))
    }

    /// ConfigMaps are on every schedulable node, like Secrets (openspec add-configmap D3).
    fn plan_configmap(state: &ClusterState, configmap: &ConfigMap) -> ApplyPlan {
        let mut new_configmap = configmap.clone();
        let ns_name = metadata_name(&new_configmap);
        let new_hash = hash_k8s_resource(&mut new_configmap);
        new_configmap.metadata.generation = Some(Self::generation_for(
            state
                .catalogue(
                    None,
                    &[ResourceType::ConfigMap],
                    Some(&ns_name.namespace),
                    Some(&ns_name.name),
                )
                .first(),
            &new_hash,
            configmap.metadata.generation,
        ));
        Self::plan_on_every_node(
            state,
            ResourceType::ConfigMap,
            ns_name,
            &new_hash,
            SupportedResources::ConfigMap(new_configmap),
        )
    }

    /// Plans `object` (already hashed as `new_hash`) onto every schedulable node: created
    /// where missing, unchanged where the hash matches, clobbered where it differs, and
    /// deleted from unschedulable nodes.
    fn plan_on_every_node(
        state: &ClusterState,
        resource_type: ResourceType,
        ns_name: NamespacedName,
        new_hash: &str,
        object: SupportedResources,
    ) -> ApplyPlan {
        let mut actions = vec![];
        for node in state.nodes.iter() {
            let existing = state.catalogue(
                Some(&node.node_name),
                std::slice::from_ref(&resource_type),
                Some(&ns_name.namespace),
                Some(&ns_name.name),
            );
            let op = match existing.first() {
                Some(_) if !node.schedulable() => OpType::Delete,
                Some(e) if e.object.manifest_hash == new_hash => OpType::Unchanged,
                Some(_) => OpType::Clobber,
                None if node.schedulable() => OpType::Create,
                None => continue,
            };
            actions.push(ScheduledOperation::new(op, object.clone()).node(node.clone()));
        }
        ApplyPlan {
            actions: HashMap::from([(ns_name, actions)]),
        }
    }
    fn plan_service(state: &ClusterState, service: &Service) -> Result<ApplyPlan, Box<dyn Error>> {
        let name = metadata_name(service);

        if let Some(spec) = &service.spec {
            if let Some(selector) = &spec.selector {
                if selector.is_empty() {
                    return Err(anyhow!("service selector can not be empty").into());
                }
            }
        }

        node_ports::validate(service)?;

        let mut new_service = service.clone();
        // before hashing, so a re-apply that keeps the stored ports and IP is unchanged
        node_ports::assign(state, &mut new_service)?;
        cluster_ips::assign(state, &mut new_service)?;
        for warning in node_ports::old_skatelet_warnings(state, &new_service) {
            eprintln!("{}", warning);
        }

        let existing_service = state.catalogue(
            None,
            &[ResourceType::Service],
            Some(&name.namespace),
            Some(&name.name),
        );
        let new_hash = hash_k8s_resource(&mut new_service);
        new_service.metadata.generation = Some(Self::generation_for(
            existing_service.first(),
            &new_hash,
            service.metadata.generation,
        ));

        // replaced, not deleted and created again, so each node keeps the Service's IP
        Ok(Self::plan_on_every_node(
            state,
            ResourceType::Service,
            name,
            &new_hash,
            SupportedResources::Service(new_service),
        ))
    }

    fn plan_ingress(state: &ClusterState, ingress: &Ingress) -> Result<ApplyPlan, Box<dyn Error>> {
        check_ingress_compatibility(state)?;
        let class = crate::ingress_access::selected(ingress);
        let mut expected = None;
        for node in &state.nodes {
            let row = node
                .system_info()
                .and_then(|info| {
                    info.resources.iter().find(|r| {
                        r.resource_type == ResourceType::IngressClass
                            && r.name.name == class
                            && r.name.namespace == "skate"
                            && !class.is_empty()
                            && !r.manifest_hash.is_empty()
                    })
                })
                .ok_or_else(|| {
                    anyhow!(
                        "missing or invalid IngressClass {class:?} on {}",
                        node.node_name
                    )
                })?;
            let version = (row.generation, row.manifest_hash.as_str());
            if let Some((peer, first)) = expected {
                if first != version {
                    return Err(anyhow!(
                        "IngressClass {class:?} differs on {peer} and {}. Reapply the intended class before deploying this Ingress.",
                        node.node_name
                    ).into());
                }
            } else {
                expected = Some((&node.node_name, version));
            }
        }
        let mut actions = vec![];

        let mut new_ingress = ingress.clone();

        let new_hash = hash_k8s_resource(&mut new_ingress);

        let name = metadata_name(ingress);

        let existing_ingress = state.catalogue(
            None,
            &[ResourceType::Ingress],
            Some(&name.namespace),
            Some(&name.name),
        );

        new_ingress.metadata.generation = Some(Self::generation_for(
            existing_ingress.first(),
            &new_hash,
            ingress.metadata.generation,
        ));

        for node in state.nodes.iter() {
            let existing_ingress = state.catalogue(
                Some(&node.node_name),
                &[ResourceType::Ingress],
                Some(&name.namespace),
                Some(&name.name),
            );
            let existing_ingress = existing_ingress.first();

            let op_types = match existing_ingress {
                Some(existing_ingress) => {
                    if !node.schedulable() {
                        vec![OpType::Delete]
                    } else if existing_ingress.object.manifest_hash == new_hash {
                        vec![OpType::Unchanged]
                    } else {
                        vec![OpType::Clobber]
                    }
                }
                None => {
                    if node.schedulable() {
                        vec![OpType::Create]
                    } else {
                        vec![]
                    }
                }
            };
            op_types.into_iter().for_each(|op_type| {
                actions.push(
                    ScheduledOperation::new(
                        op_type,
                        SupportedResources::Ingress(new_ingress.clone()),
                    )
                    .node(node.clone()),
                )
            });
        }

        Ok(ApplyPlan {
            actions: HashMap::from([(name, actions)]),
        })
    }

    fn plan_cluster_issuer(
        state: &mut ClusterState,
        cluster_issuer: &ClusterIssuer,
    ) -> Result<ApplyPlan, Box<dyn Error>> {
        let ns_name = metadata_name(cluster_issuer);

        let mut actions = vec![];

        let mut new_cluster_issuer = cluster_issuer.clone();

        let existing_cluster_issuer = state.catalogue(
            None,
            &[ResourceType::ClusterIssuer],
            Some("skate"),
            Some(&ns_name.name),
        );

        let new_hash = hash_k8s_resource(&mut new_cluster_issuer);
        new_cluster_issuer.metadata.generation = Some(Self::generation_for(
            existing_cluster_issuer.first(),
            &new_hash,
            cluster_issuer.metadata.generation,
        ));

        for node in state.nodes.iter() {
            let existing = state.catalogue(
                Some(&node.node_name),
                &[ResourceType::ClusterIssuer],
                Some("skate"),
                Some(&ns_name.name),
            );

            let op_types = match existing.first() {
                Some(existing) => {
                    if !node.schedulable() {
                        vec![OpType::Delete]
                    } else if existing.object.manifest_hash == new_hash {
                        vec![OpType::Unchanged]
                    } else {
                        vec![OpType::Delete, OpType::Create]
                    }
                }
                None => {
                    if node.schedulable() {
                        vec![OpType::Create]
                    } else {
                        vec![]
                    }
                }
            };
            op_types.into_iter().for_each(|op_type| {
                actions.push(
                    ScheduledOperation::new(
                        op_type,
                        SupportedResources::ClusterIssuer(new_cluster_issuer.clone()),
                    )
                    .node(node.clone()),
                )
            });
        }

        Ok(ApplyPlan {
            actions: HashMap::from([(ns_name, actions)]),
        })
    }
    // returns tuple of (Option(prev node), Option(new node))
    fn plan(
        state: &mut ClusterState,
        object: &SupportedResources,
        rebalance: bool,
    ) -> Result<ApplyPlan, Box<dyn Error>> {
        let mut plan = Self::plan_kind(state, object, rebalance)?;
        Self::lift_above_tombstone(state, object, &mut plan);
        Ok(plan)
    }

    fn lift_above_tombstone(
        state: &ClusterState,
        object: &SupportedResources,
        plan: &mut ApplyPlan,
    ) {
        let kind: ResourceType = object.into();
        let name = object.name();
        let floor = state.tombstone_floor(&kind, &name.namespace, &name.name);
        if floor == 0 {
            return;
        }
        for op in plan.actions.values_mut().flatten() {
            let op_kind: ResourceType = (&op.resource).into();
            if op_kind != kind || op.resource.name() != name {
                continue;
            }
            let meta = op.resource.metadata_mut();
            if meta.generation.unwrap_or_default() <= floor {
                meta.generation = Some(floor + 1);
                if op.operation == OpType::Unchanged {
                    op.operation = OpType::Clobber;
                }
            }
        }
    }

    fn plan_kind(
        state: &mut ClusterState,
        object: &SupportedResources,
        rebalance: bool,
    ) -> Result<ApplyPlan, Box<dyn Error>> {
        match object {
            SupportedResources::Pod(pod) => {
                let ns_name = NamespacedName {
                    name: pod.metadata.name.clone().unwrap_or_default(),
                    namespace: pod.metadata.namespace.clone().unwrap_or_default(),
                };
                let mut pod = pod.clone();
                Self::bind_claims(state, &mut pod, None)?;
                let ops = Self::plan_pod(state, &pod)?;
                Ok(ApplyPlan {
                    actions: HashMap::from([(ns_name, ops)]),
                })
            }
            SupportedResources::Deployment(deployment) => {
                Self::plan_deployment_with(state, deployment, rebalance)
            }
            SupportedResources::DaemonSet(ds) => Self::plan_daemonset(state, ds),
            SupportedResources::StatefulSet(sts) => Self::plan_statefulset(state, sts),
            SupportedResources::Ingress(ingress) => Self::plan_ingress(state, ingress),
            SupportedResources::CronJob(cron) => Self::plan_cronjob(state, cron),
            SupportedResources::Secret(secret) => Self::plan_secret(state, secret),
            SupportedResources::ConfigMap(configmap) => Ok(Self::plan_configmap(state, configmap)),
            SupportedResources::Service(service) => Self::plan_service(state, service),
            SupportedResources::ClusterIssuer(issuer) => Self::plan_cluster_issuer(state, issuer),
            SupportedResources::Namespace(_) => {
                Err(anyhow!("Namespaces require the cluster Namespace preparation stage").into())
            }
            SupportedResources::PersistentVolumeClaim(pvc) => {
                Self::plan_pvc(state, pvc, &BTreeSet::new())
            }
            SupportedResources::IngressClass(class) => {
                check_ingress_compatibility(state)?;
                crate::ingress_access::ranges(class)?;
                let name = metadata_name(class);
                let mut class = class.clone();
                let existing = state.catalogue(
                    None,
                    &[ResourceType::IngressClass],
                    Some("skate"),
                    Some(&name.name),
                );
                let hash = hash_k8s_resource(&mut class);
                class.metadata.generation = Some(Self::generation_for(
                    existing.first(),
                    &hash,
                    class.metadata.generation,
                ));
                Ok(Self::plan_record(
                    state,
                    ResourceType::IngressClass,
                    name,
                    SupportedResources::IngressClass(class),
                    &hash,
                ))
            }
            SupportedResources::StorageClass(class) => Self::plan_storage_class(state, class),
        }
    }

    /// Plans a record kept on every reachable node, cordoned or not, so any node can
    /// answer for it while others are down (design D3). Unreachable nodes are skipped.
    fn plan_record(
        state: &ClusterState,
        resource_type: ResourceType,
        ns_name: NamespacedName,
        resource: SupportedResources,
        hash: &str,
    ) -> ApplyPlan {
        let actions = state
            .nodes
            .iter()
            .filter(|n| n.host_info.is_some())
            .map(|node| {
                let existing = state.catalogue(
                    Some(&node.node_name),
                    std::slice::from_ref(&resource_type),
                    Some(&ns_name.namespace),
                    Some(&ns_name.name),
                );
                let op = match existing.first() {
                    // A stored class hash does not prove activation. Reapply to verify workers.
                    Some(e)
                        if resource_type != ResourceType::IngressClass
                            && e.object.manifest_hash == hash =>
                    {
                        OpType::Unchanged
                    }
                    Some(_) => OpType::Clobber,
                    None => OpType::Create,
                };
                ScheduledOperation::new(op, resource.clone()).node(node.clone())
            })
            .collect();
        ApplyPlan {
            actions: HashMap::from([(ns_name, actions)]),
        }
    }

    fn plan_storage_class(
        state: &ClusterState,
        class: &StorageClass,
    ) -> Result<ApplyPlan, Box<dyn Error>> {
        let ns_name = metadata_name(class);
        if ns_name.name == SKATE_LOCAL_CLASS || ns_name.name == SKATE_MOVABLE_CLASS {
            return Err(anyhow!("StorageClass {} is built in", ns_name.name).into());
        }
        if class.provisioner == MOVABLE_PROVISIONER {
            MoveParams::from_class(class).map_err(|e| anyhow!(e))?;
        }
        let mut class = class.clone();
        let existing = state.catalogue(
            None,
            &[ResourceType::StorageClass],
            Some(&ns_name.namespace),
            Some(&ns_name.name),
        );
        let incoming = class.metadata.generation;
        let hash = hash_k8s_resource(&mut class);
        class.metadata.generation = Some(Self::generation_for(existing.first(), &hash, incoming));
        Ok(Self::plan_record(
            state,
            ResourceType::StorageClass,
            ns_name,
            SupportedResources::StorageClass(class),
            &hash,
        ))
    }

    /// Plans a PVC record onto every reachable node. A new PVC gets its class and a UID
    /// base; an existing one keeps its class, UID base and home node (design D1, D3, D4).
    /// `siblings` are the other claims a pod mounts together with this one: a new PVC
    /// takes their UID base, since a pod runs in one UID range (design D1).
    fn plan_pvc(
        state: &ClusterState,
        pvc: &PersistentVolumeClaim,
        siblings: &BTreeSet<String>,
    ) -> Result<ApplyPlan, Box<dyn Error>> {
        let ns_name = metadata_name(pvc);
        let existing_items = state.catalogue(
            None,
            &[ResourceType::PersistentVolumeClaim],
            Some(&ns_name.namespace),
            Some(&ns_name.name),
        );
        let existing = Self::pvc_record(state, &ns_name.namespace, &ns_name.name);

        let mut new_pvc = pvc.clone();
        let requested = pvc_class(pvc);
        let class = match &existing {
            Some(e) => {
                let class = pvc_class(e).unwrap_or(SKATE_LOCAL_CLASS).to_string();
                if let Some(r) = requested
                    && r != class
                {
                    return Err(anyhow!(
                        "PersistentVolumeClaim {}/{} has class {}, it can't change to {}",
                        ns_name.namespace,
                        ns_name.name,
                        class,
                        r
                    )
                    .into());
                }
                class
            }
            None => {
                resolve_class(requested, &Self::storage_classes(state)).map_err(|e| anyhow!(e))?
            }
        };
        new_pvc
            .spec
            .get_or_insert_with(Default::default)
            .storage_class_name = Some(class);

        let shared = Self::shared_uid_base(state, &ns_name.namespace, &ns_name.name, siblings)
            .map_err(|e| anyhow!(e))?;
        let records = Self::pvc_records(state);
        let me = format!("{}/{}", ns_name.namespace, ns_name.name);
        let fresh = || -> Result<u64, Box<dyn Error>> {
            let region = state.pinned_region.ok_or_else(|| {
                anyhow!(
                    "cluster {} has no pinned ID region for PVCs: run `skate upgrade node` on each node first",
                    state.cluster_name
                )
            })?;
            Ok(
                allocate_uid_base(&region, records.iter().filter_map(pvc_uid_base))
                    .map_err(|e| anyhow!(e))?,
            )
        };
        let (uid_base, owner) = match (
            existing.as_ref().and_then(|e| Some((e, pvc_uid_base(e)?))),
            shared,
        ) {
            (Some((e, b)), _) => {
                // keep the block and its owner, unless a concurrent apply also took it
                // (design D3): an unused PVC then moves to a fresh block
                let owner = pvc_uid_owner(e)
                    .map(str::to_string)
                    .unwrap_or_else(|| Self::block_owner(&records, b, &me));
                let mut kept = e.clone();
                set_annotation(&mut kept, UID_OWNER_ANNOTATION, owner.clone());
                match uid_base_clash(&kept, &records) {
                    None => (b, owner),
                    Some(_) if pvc_home_node(e).is_none() => (fresh()?, me.clone()),
                    Some(other) => {
                        return Err(anyhow!(
                            "PersistentVolumeClaims {} and {} both have UID base {} and volumes; recreate one of them",
                            me,
                            claim_key(other),
                            b
                        )
                        .into());
                    }
                }
            }
            (None, Some(b)) => (b, Self::block_owner(&records, b, &me)),
            (None, None) => (fresh()?, me.clone()),
        };
        set_annotation(&mut new_pvc, UID_BASE_ANNOTATION, uid_base.to_string());
        set_annotation(&mut new_pvc, UID_OWNER_ANNOTATION, owner);
        if let Some(home) = existing.as_ref().and_then(pvc_home_node) {
            set_annotation(&mut new_pvc, HOME_NODE_ANNOTATION, home.to_string());
        }

        let hash = hash_k8s_resource(&mut new_pvc);
        new_pvc.metadata.generation = Some(Self::generation_for(
            existing_items.first(),
            &hash,
            pvc.metadata.generation,
        ));
        Ok(Self::plan_record(
            state,
            ResourceType::PersistentVolumeClaim,
            ns_name,
            SupportedResources::PersistentVolumeClaim(new_pvc),
            &hash,
        ))
    }

    fn storage_classes(state: &ClusterState) -> Vec<StorageClass> {
        state
            .catalogue(
                None,
                &[ResourceType::StorageClass],
                Some(crate::supported_resources::STORAGE_CLASS_NAMESPACE),
                None,
            )
            .into_iter()
            .filter_map(|i| i.object.manifest.clone())
            .filter_map(|m| serde_yaml::from_value(m).ok())
            .collect()
    }

    /// The newest record of PVC `namespace/name` on any node.
    pub(crate) fn pvc_record(
        state: &ClusterState,
        namespace: &str,
        name: &str,
    ) -> Option<PersistentVolumeClaim> {
        state
            .catalogue(
                None,
                &[ResourceType::PersistentVolumeClaim],
                Some(namespace),
                Some(name),
            )
            .first()
            .and_then(|i| i.object.manifest.clone())
            .and_then(|m| serde_yaml::from_value(m).ok())
    }

    /// The UID base a new PVC `namespace/claim` must take because a pod mounts it
    /// together with `siblings` that already have one. Refused if those siblings have
    /// different bases, since no single UID range can serve them all.
    fn shared_uid_base(
        state: &ClusterState,
        namespace: &str,
        claim: &str,
        siblings: &BTreeSet<String>,
    ) -> Result<Option<u64>, String> {
        let bases =
            Self::claim_uid_bases(state, namespace, siblings.iter().filter(|s| *s != claim))?;
        match bases.len() {
            0 => Ok(None),
            1 => Ok(bases.into_keys().next()),
            _ => Err(format!(
                "PersistentVolumeClaim {}/{} is mounted by a pod together with PersistentVolumeClaims that have different UID bases ({}); a pod runs in one UID range, so the PVCs it mounts must share one",
                namespace,
                claim,
                Self::describe_bases(&bases)
            )),
        }
    }

    /// The UID bases of the recorded PVCs among `claims`, with the claims holding each.
    /// Claims without a record yet are skipped.
    fn claim_uid_bases<'a>(
        state: &ClusterState,
        namespace: &str,
        claims: impl Iterator<Item = &'a String>,
    ) -> Result<BTreeMap<u64, Vec<String>>, String> {
        let mut bases: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        for claim in claims {
            let Some(record) = Self::pvc_record(state, namespace, claim) else {
                continue;
            };
            let base = pvc_uid_base(&record).ok_or_else(|| {
                format!(
                    "PersistentVolumeClaim {}/{} has no UID base",
                    namespace, claim
                )
            })?;
            bases.entry(base).or_default().push(claim.clone());
        }
        Ok(bases)
    }

    fn describe_bases(bases: &BTreeMap<u64, Vec<String>>) -> String {
        bases
            .iter()
            .flat_map(|(base, claims)| claims.iter().map(move |c| format!("{} has {}", c, base)))
            .join(", ")
    }

    /// The namespace and claims of the pods `object` creates, if it creates any.
    fn mounted_claims(object: &SupportedResources) -> Option<(String, BTreeSet<String>)> {
        let (ns, spec): (String, Option<&PodSpec>) = match object {
            SupportedResources::Pod(p) => (metadata_name(p).namespace, p.spec.as_ref()),
            SupportedResources::Deployment(d) => (
                metadata_name(d).namespace,
                d.spec.as_ref().and_then(|s| s.template.spec.as_ref()),
            ),
            SupportedResources::CronJob(c) => (
                metadata_name(c).namespace,
                c.spec
                    .as_ref()
                    .and_then(|s| s.job_template.spec.as_ref())
                    .and_then(|s| s.template.spec.as_ref()),
            ),
            // the claims its template mounts directly; its own PVCs come from its claim
            // templates (statefulsets design D4)
            SupportedResources::StatefulSet(s) => (
                metadata_name(s).namespace,
                s.spec.as_ref().and_then(|s| s.template.spec.as_ref()),
            ),
            _ => return None,
        };
        Some((ns, claim_names(spec?).into_iter().collect()))
    }

    /// The claims each pod of `object` mounts together, by namespace: one group per
    /// StatefulSet ordinal (statefulsets design D4), else `mounted_claims`' one group.
    fn claim_groups(object: &SupportedResources) -> Vec<(String, BTreeSet<String>)> {
        match object {
            SupportedResources::StatefulSet(sts) => {
                let ns = metadata_name(sts).namespace;
                Self::statefulset_claim_groups(sts)
                    .into_iter()
                    .map(|g| (ns.clone(), g))
                    .collect()
            }
            _ => Self::mounted_claims(object).into_iter().collect(),
        }
    }

    /// For each claim the applied `objects` mount, the other claims mounted with it by
    /// the same pod, keyed by namespace and claim.
    fn claim_siblings(
        objects: &[SupportedResources],
    ) -> BTreeMap<(String, String), BTreeSet<String>> {
        let mut out: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
        for (ns, claims) in objects.iter().flat_map(Self::claim_groups) {
            for c in &claims {
                out.entry((ns.clone(), c.clone()))
                    .or_default()
                    .extend(claims.iter().filter(|o| *o != c).cloned());
            }
        }
        out
    }

    /// Every UID base a PVC record on any node holds, so a new PVC never shares one
    /// unless a pod mounts it with PVCs that hold that base.
    /// Every PVC record on every node, so a PVC recorded on some nodes only still counts.
    fn pvc_records(state: &ClusterState) -> Vec<PersistentVolumeClaim> {
        state
            .nodes
            .iter()
            .filter_map(|n| n.system_info())
            .flat_map(|si| si.resources.iter())
            .filter(|r| r.resource_type == ResourceType::PersistentVolumeClaim)
            .filter_map(|r| r.manifest.clone())
            .filter_map(|m| serde_yaml::from_value::<PersistentVolumeClaim>(m).ok())
            .collect()
    }

    /// The owner of UID block `base`: the owner a record holding it names, else (records
    /// older than owners) the first claim holding it, else `fallback`.
    fn block_owner(records: &[PersistentVolumeClaim], base: u64, fallback: &str) -> String {
        let holders = records.iter().filter(|r| pvc_uid_base(r) == Some(base));
        holders
            .clone()
            .find_map(|r| pvc_uid_owner(r).map(str::to_string))
            .or_else(|| holders.map(claim_key).min())
            .unwrap_or_else(|| fallback.to_string())
    }

    /// Implicit PVCs for the claims `object`'s pods mount that have no PVC in the cluster
    /// state. PVCs applied in the same set are scheduled first, so they're in the state
    /// by now (design D5).
    fn implicit_pvcs(
        state: &ClusterState,
        object: &SupportedResources,
    ) -> Result<Vec<SupportedResources>, Box<dyn Error>> {
        let Some((ns, claims)) = Self::mounted_claims(object) else {
            return Ok(vec![]);
        };
        let mut out = vec![];
        for claim in claims {
            if Self::pvc_record(state, &ns, &claim).is_some() {
                continue;
            }
            let pvc = PersistentVolumeClaim {
                metadata: ObjectMeta {
                    name: Some(claim.clone()),
                    namespace: Some(ns.clone()),
                    labels: Some(BTreeMap::from([(
                        IMPLICIT_LABEL.to_string(),
                        "true".to_string(),
                    )])),
                    ..Default::default()
                },
                spec: Some(PersistentVolumeClaimSpec {
                    access_modes: Some(vec!["ReadWriteOnce".to_string()]),
                    ..Default::default()
                }),
                status: None,
            };
            let pvc = SupportedResources::PersistentVolumeClaim(pvc).fixup()?;
            crate::validation::validate_resource_names(&pvc).map_err(|e| {
                anyhow!("claim {:?} can't be a PersistentVolumeClaim: {}", claim, e)
            })?;
            out.push(pvc);
        }
        Ok(out)
    }

    /// Points each `claimName` of `pod` at its PVC's podman volume, `ordinal`'s own for a
    /// Deployment replica, and labels the pod with the PVCs it mounts and their UID base
    /// (design D1, D5). Every claim must have a PVC record by now.
    fn bind_claims(
        state: &ClusterState,
        pod: &mut Pod,
        ordinal: Option<u32>,
    ) -> Result<(), Box<dyn Error>> {
        Self::bind_claims_with(state, pod, &|_| ordinal)
    }

    /// `bind_claims` with the ordinal of each claim's volume given by `ordinal_of`: a
    /// StatefulSet pod's own PVCs (from its claim templates) have none, the claims its
    /// template mounts directly have the pod's (statefulsets design D4).
    fn bind_claims_with(
        state: &ClusterState,
        pod: &mut Pod,
        ordinal_of: &dyn Fn(&str) -> Option<u32>,
    ) -> Result<(), Box<dyn Error>> {
        let ns = pod
            .metadata
            .namespace
            .clone()
            .unwrap_or_else(|| metadata_name(pod).namespace);
        let Some(spec) = pod.spec.as_mut() else {
            return Ok(());
        };
        let mut bases: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        for c in spec
            .volumes
            .iter_mut()
            .flatten()
            .filter_map(|v| v.persistent_volume_claim.as_mut())
        {
            let claim = c.claim_name.clone();
            let record = Self::pvc_record(state, &ns, &claim)
                .ok_or_else(|| anyhow!("PersistentVolumeClaim {}/{} not found", ns, claim))?;
            let base = pvc_uid_base(&record)
                .ok_or_else(|| anyhow!("PersistentVolumeClaim {}/{} has no UID base", ns, claim))?;
            bases.entry(base).or_default().push(claim.clone());
            c.claim_name = volume_name(&ns, &claim, ordinal_of(&claim));
        }
        if bases.is_empty() {
            return Ok(());
        }
        if bases.len() > 1 {
            return Err(anyhow!(
                "pod {} mounts PersistentVolumeClaims with different UID bases ({}); a pod runs in one UID range, so it can mount only PVCs that share one",
                metadata_name(pod),
                Self::describe_bases(&bases)
            )
            .into());
        }
        let (base, claims) = bases.into_iter().next().unwrap();
        let labels = pod.metadata.labels.get_or_insert_with(Default::default);
        labels.insert(UID_BASE_LABEL.to_string(), base.to_string());
        for claim in claims {
            labels.insert(pvc_label(&claim), "true".to_string());
        }
        Ok(())
    }

    /// Where a pod that mounts PVCs must run: `Ok(None)` if none of them has a home node
    /// yet, the home node if it can take the pod, or an error naming the PVC and node
    /// (design D4).
    fn pvc_home(state: &ClusterState, pod: &Pod) -> Result<Option<NodeState>, String> {
        let ns = metadata_name(pod).namespace;
        let mut homes: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for claim in pod_claims(pod) {
            if let Some(home) = Self::pvc_record(state, &ns, &claim)
                .as_ref()
                .and_then(pvc_home_node)
            {
                homes.entry(home.to_string()).or_default().push(claim);
            }
        }
        if homes.len() > 1 {
            return Err(format!(
                "can't place pod {}: its PersistentVolumeClaims live on different nodes ({})",
                metadata_name(pod),
                homes
                    .iter()
                    .map(|(node, claims)| format!("{} on {}", claims.join(", "), node))
                    .join("; ")
            ));
        }
        let Some((home, claims)) = homes.into_iter().next() else {
            return Ok(None);
        };
        let why = |problem: &str| {
            format!(
                "can't place pod {}: its PersistentVolumeClaim {}/{} lives on node {}, which {}",
                metadata_name(pod),
                ns,
                claims.join(", "),
                home,
                problem
            )
        };
        match state.nodes.iter().find(|n| n.node_name == home) {
            None => Err(why("is not in the cluster")),
            Some(n) if n.host_info.is_none() => Err(why("is unreachable")),
            // a refresh also marks a cordoned node unhealthy, so this comes first
            Some(n) if n.system_info().is_some_and(|si| si.cordoned) => Err(why("is cordoned")),
            Some(n) if !n.schedulable() => Err(why("is not healthy")),
            Some(n) => Ok(Some(n.clone())),
        }
    }

    /// Where a pod that mounts PVCs goes (local design D4, movable design D1, D4):
    /// anywhere if none has a home node yet; the home node for `skate-local` PVCs, or for
    /// `skate-movable` ones unless another node beats it by more than the class's
    /// `moveMargin` or it can't take the pod; a move to the best node otherwise. Fails,
    /// naming the PVC and node, when the home node is unreachable or not in the cluster,
    /// or when a `skate-local` home node can't take the pod.
    fn pvc_placement(state: &ClusterState, pod: &Pod) -> Result<Placement, String> {
        let ns = metadata_name(pod).namespace;
        let homed: Vec<(String, PersistentVolumeClaim)> = pod_claims(pod)
            .into_iter()
            .filter_map(|c| Some(c.clone()).zip(Self::pvc_record(state, &ns, &c)))
            .filter(|(_, r)| pvc_home_node(r).is_some())
            .collect();
        let params = Self::move_params(state, &homed)?;
        let Some(params) = params.filter(|p| p.allow_move) else {
            return Ok(match Self::pvc_home(state, pod)? {
                Some(n) => Placement::Home(n),
                None => Placement::Free,
            });
        };
        // every claim is movable and they share one home (pvc_home checks the latter)
        let home = pvc_home_node(&homed[0].1).unwrap_or_default().to_string();
        let claims: Vec<String> = homed.iter().map(|(c, _)| c.clone()).collect();
        let why = |problem: &str| {
            format!(
                "can't place pod {}: its PersistentVolumeClaim {}/{} lives on node {}, which {}",
                metadata_name(pod),
                ns,
                claims.join(", "),
                home,
                problem
            )
        };
        if let Some(e) = homed
            .iter()
            .filter_map(|(_, r)| pvc_home_node(r))
            .find(|h| *h != home)
        {
            return Err(format!(
                "can't place pod {}: its PersistentVolumeClaims live on different nodes ({} and {})",
                metadata_name(pod),
                home,
                e
            ));
        }
        let home_node = match state.nodes.iter().find(|n| n.node_name == home) {
            None => return Err(why("is not in the cluster")),
            Some(n) if n.host_info.is_none() => return Err(why("is unreachable")),
            Some(n) => n.clone(),
        };

        let size_known = homed.iter().all(|(_, r)| pvc_size_bytes(r).is_some());
        let size = homed
            .iter()
            .map(|(_, r)| pvc_size_bytes(r).unwrap_or(DEFAULT_VOLUME_SIZE))
            .sum();
        // per target: the slowest rate a move of these claims measured, else the
        // slower of the two nodes' probed rates (design D1)
        let rates = state
            .nodes
            .iter()
            .filter_map(|n| {
                let moved = homed
                    .iter()
                    .map(|(_, r)| pvc_move_rate(r, &home, &n.node_name))
                    .collect::<Option<Vec<u64>>>()
                    .and_then(|r| r.into_iter().min());
                let rate = moved.or_else(|| state.probed_rate(&home, &n.node_name))?;
                Some((n.node_name.clone(), rate))
            })
            .collect();
        let locality = VolumeLocality {
            home: home.clone(),
            size,
            rates,
        };

        // the pod being replaced doesn't count against the node it runs on
        let pod_name = format!("{}.{}", metadata_name(pod).name, ns);
        let nodes: Vec<NodeState> = state
            .nodes
            .iter()
            .cloned()
            .map(|mut n| {
                if let Some(pods) = n
                    .host_info
                    .as_mut()
                    .and_then(|h| h.system_info.as_mut())
                    .and_then(|si| si.pods.as_mut())
                {
                    pods.retain(|p| p.name != pod_name);
                }
                n
            })
            .collect();
        let (selection, totals) = PodScheduler::new().choose_node_scored(&nodes, pod, &[&locality]);
        let home_total = totals.get(&home).copied();
        let Some(best) = selection.selected else {
            return Err(why(&format!(
                "can't take it, and no other node can either:{}",
                crate::report::node_reasons(&selection.rejected)
            )));
        };
        let best_total = totals.get(&best.node_name).copied().unwrap_or_default();
        if let Some(home_total) = home_total
            && (best.node_name == home || best_total <= home_total + params.move_margin)
        {
            return Ok(Placement::Home(home_node));
        }

        // A PVC's volumes all live on its home node, so a pod can move only if no other
        // pod mounts its PVCs (eg the other replicas of a Deployment).
        // A CronJob's runs and the CronJob itself count too, except the CronJob being
        // placed and its own active run (cronjob-pvcs D6).
        let cronjob_label = SkateLabels::Cronjob.to_string();
        let own_cronjob = pod
            .metadata
            .labels
            .as_ref()
            .and_then(|l| l.get(&cronjob_label))
            .cloned();
        let mut shared: Vec<String> = state
            .nodes
            .iter()
            .flat_map(|n| n.filter_pods(&|p| p.namespace() == ns && p.name != pod_name))
            .filter(|p| {
                own_cronjob.is_none() || p.labels.get(&cronjob_label) != own_cronjob.as_ref()
            })
            .filter(|p| {
                labels_claims(p.labels.keys().map(String::as_str))
                    .iter()
                    .any(|c| claims.contains(c))
            })
            .map(|p| format!("pod {}", p.name))
            .collect();
        shared.extend(
            state
                .catalogue(None, &[ResourceType::CronJob], Some(&ns), None)
                .into_iter()
                .filter(|c| own_cronjob.as_deref() != Some(c.object.name.name.as_str()))
                .filter_map(|c| {
                    let cron: CronJob = serde_yaml::from_value(c.object.manifest.clone()?).ok()?;
                    let run = Self::cron_run_pod(&cron)?;
                    pod_claims(&run)
                        .iter()
                        .any(|c| claims.contains(c))
                        .then(|| format!("cronjob {}", c.object.name))
                }),
        );
        if !shared.is_empty() {
            return match home_total {
                Some(_) => Ok(Placement::Home(home_node)),
                None => Err(why(&format!(
                    "can't take it, and its volumes can't move because {} also mount them",
                    shared.join(", ")
                ))),
            };
        }

        let volumes = pod
            .spec
            .as_ref()
            .map(claim_names)
            .unwrap_or_default()
            .into_iter()
            .filter(|v| parse_volume_name(v).is_some_and(|(_, c, _)| claims.contains(&c)))
            .collect();
        Ok(Placement::Move(
            Box::new(VolumeMove {
                namespace: ns.clone(),
                claims: claims.clone(),
                volumes,
                source: home.clone(),
                target: best.node_name.clone(),
                size,
                size_source: if size_known {
                    SizeSource::Requested
                } else {
                    SizeSource::Assumed
                },
                rate: locality.rate_to(&best.node_name),
                estimate_secs: locality.estimate_to(&best.node_name),
                compression: params.compression,
                stop: None,
            }),
            best,
        ))
    }

    /// The move parameters shared by `claims`: `Some` only if every one of them is in a
    /// `skate-movable` class, with the largest margin among them. A pod with any
    /// `skate-local` PVC stays with it.
    fn move_params(
        state: &ClusterState,
        claims: &[(String, PersistentVolumeClaim)],
    ) -> Result<Option<MoveParams>, String> {
        if claims.is_empty() {
            return Ok(None);
        }
        let classes = Self::storage_classes(state);
        let mut out: Option<MoveParams> = None;
        for (_, record) in claims {
            let class = pvc_class(record).unwrap_or(SKATE_LOCAL_CLASS);
            let Some(p) = class_move_params(class, &classes)? else {
                return Ok(None);
            };
            out = Some(match out {
                None => p,
                Some(o) => MoveParams {
                    move_margin: o.move_margin.max(p.move_margin),
                    allow_move: o.allow_move && p.allow_move,
                    compression: o.compression,
                },
            });
        }
        Ok(out)
    }

    async fn remove_existing(
        conns: &NodeClients,
        admin: ClusterAdmin<'_>,
        resource: ScheduledOperation,
    ) -> Result<(String, String), Box<dyn Error>> {
        let node = resource
            .node
            .as_ref()
            .ok_or(anyhow!("no node in scheduled operation"))?;

        let hook_result = resource.resource.pre_remove_hook(node, conns).await;

        let conn = conns
            .find(&node.node_name)
            .ok_or("failed to find connection to host")?;

        let manifest =
            serde_yaml::to_string(&resource.resource).context("failed to serialize manifest")?;
        let remove_result =
            remove_on_node(conn.as_ref(), admin, &resource.resource, &manifest).await;

        if let Err(hook_err) = hook_result {
            return Err(hook_err);
        }

        remove_result
    }

    /// Plays `plan` into `state` without calling a node, as `--dry-run` and planning
    /// (`plan_all`) do, printing each operation unless `quiet`; `execute_plan` runs it.
    async fn apply(
        &self,
        plan: ApplyPlan,
        conns: &NodeClients,
        state: &mut ClusterState,
        quiet: bool,
    ) -> Result<Vec<ScheduledOperation>, Box<dyn Error>> {
        let mut result: Vec<ScheduledOperation> = vec![];
        let cluster_name = state.cluster_name.clone();
        let admin = self.admin.cluster(&cluster_name);

        for (_name, mut ops) in plan.actions {
            if let Some(only) = &self.only_on {
                ops.retain(|op| op.node.as_ref().is_none_or(|n| &n.node_name == only));
            }
            for mut op in ops {
                if let Some(err) = &op.error {
                    if !quiet {
                        println!(
                            "{} {} {}: {}",
                            CROSS_EMOJI,
                            op.resource,
                            op.resource.name(),
                            crate::report::hang(&err.to_string(), "  ")
                        );
                    }
                    result.push(op.clone());
                    continue;
                }
                match op.operation {
                    OpType::Delete => {
                        let node = op.node.clone().ok_or("Node not found")?;
                        let node_name = node.node_name;
                        let _ = state.reconcile_object_deletion(&op.resource, &node_name)?;
                        result.push(op.clone());
                        if !op.silent && !quiet {
                            println!(
                                "{} {} {} deleted on node {} ",
                                op.operation.symbol(),
                                op.resource,
                                op.resource.name(),
                                node_name
                            );
                        }
                    }
                    OpType::Create | OpType::Clobber => {
                        let selection = match op.node.clone() {
                            // some things like ingress have the node already set
                            Some(n) => NodeSelection {
                                selected: Some(n),
                                rejected: vec![],
                            },
                            // anything else and things with node selectors go here
                            None => {
                                match op.resource {
                                    // An earlier operation of this apply (another replica)
                                    // may have given the pod's PVC a home node.
                                    SupportedResources::Pod(ref pod) => {
                                        match Self::pvc_home(state, pod) {
                                            Ok(Some(home)) => NodeSelection {
                                                selected: Some(home),
                                                rejected: vec![],
                                            },
                                            Ok(None) => {
                                                self.pod_scheduler.choose_node(&state.nodes, pod)
                                            }
                                            Err(e) => {
                                                if !quiet {
                                                    println!(
                                                        "{} {} {}: {}",
                                                        CROSS_EMOJI,
                                                        op.resource,
                                                        op.resource.name(),
                                                        crate::report::hang(&e.to_string(), "  ")
                                                    );
                                                }
                                                op.error = Some(e);
                                                result.push(op.clone());
                                                continue;
                                            }
                                        }
                                    }
                                    // scheduled as the pod its runs start; an earlier
                                    // operation may have given its PVCs a home node too
                                    SupportedResources::CronJob(ref cron) => {
                                        let Some(pod) = Self::cron_run_pod(cron) else {
                                            return Err(anyhow!(
                                                "failed to find pod spec in cron job {}",
                                                cron.metadata.name.clone().unwrap_or_default()
                                            )
                                            .into());
                                        };
                                        match Self::pvc_home(state, &pod) {
                                            Ok(Some(home)) => NodeSelection {
                                                selected: Some(home),
                                                rejected: vec![],
                                            },
                                            Ok(None) => {
                                                self.pod_scheduler.choose_node(&state.nodes, &pod)
                                            }
                                            Err(e) => {
                                                if !quiet {
                                                    println!(
                                                        "{} {} {}: {}",
                                                        CROSS_EMOJI,
                                                        op.resource,
                                                        op.resource.name(),
                                                        crate::report::hang(&e.to_string(), "  ")
                                                    );
                                                }
                                                op.error = Some(e);
                                                result.push(op.clone());
                                                continue;
                                            }
                                        }
                                    }
                                    _ => {
                                        // we should not get here
                                        return Err(anyhow!(
                                            "internal scheduler error: found non pod resource {}:{} without a pre allocated node",
                                            op.resource,
                                            op.resource.name()
                                        ).into());
                                    }
                                }
                            }
                        };

                        let Some(selected) = selection.selected else {
                            return Err(anyhow!(
                                "no node can take it:{}",
                                crate::report::node_reasons(&selection.rejected)
                            )
                            .into());
                        };

                        let node_name = selected.node_name.clone();
                        op.node = Some(selected);

                        let _ = state.reconcile_object_creation(&op.resource, &node_name)?;
                        let mounting = Self::mounting_pod(&op.resource);
                        if quiet && let Some(pod) = &mounting {
                            // planning: the executor writes them after the create
                            op.home_records = Self::home_records(state, pod, &node_name);
                        }
                        result.push(op.clone());
                        if !op.silent && !quiet {
                            println!(
                                "{} {} {} {} on node {}",
                                op.operation.symbol(),
                                &op.resource,
                                &op.resource.name(),
                                op.operation.applied(),
                                node_name
                            );
                        }
                        if let Some(pod) = mounting {
                            result.extend(
                                Self::record_home_node_quietly(
                                    conns, admin, state, &pod, &node_name, true, quiet,
                                )
                                .await?,
                            );
                        }
                    }
                    OpType::Move => {
                        let Some(mv) = op.volume_move.clone() else {
                            return Err(
                                anyhow!("internal scheduler error: move without details").into()
                            );
                        };
                        // planning (`quiet`) leaves it to `run_move`, which starts from the
                        // state before the move
                        if !quiet {
                            if let Some(stop) = &mv.stop {
                                let _ =
                                    state.reconcile_object_deletion(&stop.resource(), &mv.source);
                            }
                            let _ = state.reconcile_object_creation(&op.resource, &mv.target)?;
                            println!(
                                "{} {} {} would move: {}",
                                op.operation.symbol(),
                                op.resource.to_string().to_lowercase(),
                                op.resource.name(),
                                mv.describe()
                            );
                        }
                        // run by `schedule` after every other operation (design D3)
                        result.push(op.clone());
                    }
                    OpType::Info => {
                        let node_name = op.node.clone().map(|n| n.node_name).unwrap_or_default();

                        if !op.silent && !quiet {
                            println!(
                                "{} {} on {}",
                                op.operation.symbol(),
                                op.resource.name(),
                                node_name
                            );
                        }
                        result.push(op.clone());
                    }
                    OpType::Unchanged => {
                        let node_name = op.node.clone().map(|n| n.node_name).unwrap_or_default();

                        if !op.silent && !quiet {
                            println!(
                                "{} {} {} unchanged on {}",
                                op.operation.symbol(),
                                op.resource,
                                op.resource.name(),
                                node_name
                            );
                        }
                        if quiet {
                            // planning: the executor prints it
                            result.push(op.clone());
                        }
                    }
                }
            }
        }
        Ok(result)
    }

    /// The pod whose PVCs `resource` mounts: a pod itself, or the pod a CronJob's runs
    /// start.
    fn mounting_pod(resource: &SupportedResources) -> Option<Pod> {
        match resource {
            SupportedResources::Pod(p) => Some(p.clone()),
            SupportedResources::CronJob(c) => Self::cron_run_pod(c),
            _ => None,
        }
    }

    /// Gives every PVC `pod` mounts that has no home node yet `node_name` as its home,
    /// on every reachable node (design D4). Returns the record updates that failed.
    pub(crate) async fn record_home_node(
        conns: &NodeClients,
        admin: ClusterAdmin<'_>,
        state: &mut ClusterState,
        pod: &Pod,
        node_name: &str,
        dry_run: bool,
    ) -> Result<Vec<ScheduledOperation>, Box<dyn Error>> {
        Self::record_home_node_quietly(conns, admin, state, pod, node_name, dry_run, false).await
    }

    /// `record_home_node`, printing nothing when `quiet` (planning).
    async fn record_home_node_quietly(
        conns: &NodeClients,
        admin: ClusterAdmin<'_>,
        state: &mut ClusterState,
        pod: &Pod,
        node_name: &str,
        dry_run: bool,
        quiet: bool,
    ) -> Result<Vec<ScheduledOperation>, Box<dyn Error>> {
        let records = Self::home_records(state, pod, node_name);
        let (failed, written) =
            Self::write_home_records(conns, admin, state, &records, node_name, dry_run, quiet)
                .await?;
        for (record, node) in written {
            state.reconcile_object_creation(&record, &node)?;
        }
        Ok(failed)
    }

    /// The PVC records that make `node_name` the home node of each PVC `pod` mounts that
    /// has none yet.
    fn home_records(state: &ClusterState, pod: &Pod, node_name: &str) -> Vec<SupportedResources> {
        let ns = metadata_name(pod).namespace;
        pod_claims(pod)
            .into_iter()
            .filter_map(|claim| {
                let mut record = Self::pvc_record(state, &ns, &claim)?;
                if pvc_home_node(&record).is_some() {
                    return None;
                }
                set_annotation(&mut record, HOME_NODE_ANNOTATION, node_name.to_string());
                record.metadata.generation =
                    Some(record.metadata.generation.unwrap_or_default() + 1);
                hash_k8s_resource(&mut record);
                Some(SupportedResources::PersistentVolumeClaim(record))
            })
            .collect()
    }

    /// Writes PVC home `records` (see `home_records`) to every reachable node, or only
    /// pretends to when `dry_run`, reporting failures and each PVC's home unless `quiet`.
    /// Returns the failed writes, and each record with a node that took it.
    async fn write_home_records(
        conns: &NodeClients,
        admin: ClusterAdmin<'_>,
        state: &ClusterState,
        records: &[SupportedResources],
        node_name: &str,
        dry_run: bool,
        quiet: bool,
    ) -> Result<(Vec<ScheduledOperation>, Vec<(SupportedResources, String)>), Box<dyn Error>> {
        let mut failed = vec![];
        let mut written = vec![];
        let nodes: Vec<String> = state
            .nodes
            .iter()
            .filter(|n| n.host_info.is_some())
            .map(|n| n.node_name.clone())
            .collect();
        for resource in records {
            let NamespacedName {
                name: claim,
                namespace: ns,
            } = resource.name();
            let manifest = serde_yaml::to_string(resource).context("failed to serialize object")?;
            for node in &nodes {
                let applied = match (dry_run, conns.find(node)) {
                    (true, _) => Ok(()),
                    (false, Some(client)) => {
                        apply_on_node(client.as_ref(), admin, resource, &manifest)
                            .await
                            .map(|_| ())
                    }
                    (false, None) => Err(anyhow!("no client for node {}", node).into()),
                };
                match applied {
                    Ok(()) => written.push((resource.clone(), node.clone())),
                    Err(e) => {
                        let err = format!("failed to record home node {}: {}", node_name, e);
                        if !quiet {
                            println!(
                                "{} PersistentVolumeClaim {}/{} on node {}: {}",
                                CROSS_EMOJI, ns, claim, node, err
                            );
                        }
                        let node_state = state.nodes.iter().find(|n| &n.node_name == node);
                        let mut op =
                            ScheduledOperation::new(OpType::Clobber, resource.clone()).error(err);
                        op.node = node_state.cloned();
                        failed.push(op);
                    }
                }
            }
            if quiet {
                continue;
            }
            println!(
                "{} PersistentVolumeClaim {}/{} lives on node {}",
                OpType::Info.symbol(),
                ns,
                claim,
                node_name
            );
        }
        Ok((failed, written))
    }

    /// Applies `records` as they are, without planning, to node `node_name`: copies PVC
    /// records and StorageClasses to a node joining the cluster.
    pub(crate) async fn copy_records(
        &self,
        conns: &NodeClients,
        cluster_name: &str,
        node_name: &str,
        records: &[SupportedResources],
    ) -> Result<(), Box<dyn Error>> {
        let client = conns
            .find(node_name)
            .ok_or_else(|| anyhow!("no client for node {}", node_name))?;
        let admin = self.admin.cluster(cluster_name);
        for record in records {
            let manifest = serde_yaml::to_string(record).context("failed to serialize object")?;
            apply_on_node(client.as_ref(), admin, record, &manifest)
                .await
                .map_err(|e| {
                    anyhow!("{} {} on node {}: {}", record, record.name(), node_name, e)
                })?;
        }
        Ok(())
    }

    async fn schedule_one(
        &self,
        conns: &NodeClients,
        state: &mut ClusterState,
        object: SupportedResources,
        siblings: &BTreeMap<(String, String), BTreeSet<String>>,
        quiet: bool,
    ) -> Result<Vec<ScheduledOperation>, Box<dyn Error>> {
        let mut result = vec![];
        let none = BTreeSet::new();
        let siblings_of = |ns: &str, claim: &str| {
            siblings
                .get(&(ns.to_string(), claim.to_string()))
                .unwrap_or(&none)
        };
        // existing PVCs a pod mounts must already share a UID base: new ones can't fix that
        for (ns, claims) in Self::claim_groups(&object) {
            let bases = Self::claim_uid_bases(state, &ns, claims.iter()).map_err(|e| anyhow!(e))?;
            if bases.len() > 1 {
                return Err(anyhow!(
                    "{} {} mounts PersistentVolumeClaims with different UID bases ({}); a pod runs in one UID range, so it can mount only PVCs that share one",
                    object,
                    object.name(),
                    Self::describe_bases(&bases)
                )
                .into());
            }
        }
        for pvc in Self::implicit_pvcs(state, &object)? {
            let SupportedResources::PersistentVolumeClaim(p) = &pvc else {
                unreachable!()
            };
            let name = metadata_name(p);
            let plan = Self::plan_pvc(state, p, siblings_of(&name.namespace, &name.name))?;
            result.extend(self.apply(plan, conns, state, quiet).await?);
        }
        // after the implicit ones, so a claim the template mounts directly holds a UID
        // base each ordinal's own PVCs can take (statefulsets design D4)
        if let SupportedResources::StatefulSet(sts) = &object {
            for p in Self::template_pvcs(state, sts)? {
                let name = metadata_name(&p);
                let plan = Self::plan_pvc(state, &p, siblings_of(&name.namespace, &name.name))?;
                result.extend(self.apply(plan, conns, state, quiet).await?);
            }
        }

        let plan = match &object {
            SupportedResources::PersistentVolumeClaim(p) => {
                let name = metadata_name(p);
                Self::plan_pvc(state, p, siblings_of(&name.namespace, &name.name))?
            }
            _ => Self::plan(state, &object, self.rebalance)?,
        };
        if plan.actions.is_empty() {
            return Err(anyhow!("failed to schedule resources, no planned actions").into());
        }

        result.extend(self.apply(plan, conns, state, quiet).await?);
        Ok(result)
    }
}

/// Stable-sorts objects by `SupportedResources::apply_rank`. Classes go before the PVCs
/// that use them, and PVCs before the pods that mount them, so a PVC in the applied set
/// is never mistaken for an implicit claim. Secrets go before workloads because admission
/// only checks a Secret ref's form, not that the Secret exists on the node.
fn apply_order(objects: Vec<SupportedResources>) -> Vec<SupportedResources> {
    objects
        .into_iter()
        .sorted_by_key(SupportedResources::apply_rank)
        .collect()
}

/// One operation of an apply's plan (design D1): run in ascending `stage`, and after every
/// earlier (`seq`) operation with the same `key` (design D7).
#[derive(Debug, Clone)]
pub(crate) struct PlannedOp {
    pub op: ScheduledOperation,
    /// `SupportedResources::apply_rank` of the operation's own resource.
    pub stage: u8,
    /// (kind, namespace, name) of the operation's resource.
    pub key: (String, String, String),
    /// Position in the plan.
    pub seq: usize,
    /// Set on the operations of a Recreate Deployment or a DaemonSet, to its key: a create
    /// in the group waits for every earlier delete in it, on any node for a Deployment
    /// (design D7), on the same node for a DaemonSet (an old-named pod goes before its
    /// replacement starts).
    pub group: Option<(String, String, String)>,
    /// PVC records a pod create makes its node the home of, written to every node once
    /// the create succeeds (`record_home_node`).
    pub home_records: Vec<SupportedResources>,
    pub expect: Option<crate::skatelet::protocol::Expected>,
    /// What must happen before the operation starts (statefulsets design D5).
    pub gate: Option<PlannedGate>,
}

/// A `Gate` resolved against the plan (statefulsets design D5): the operation waits for
/// the operations `after` (the gate pod's earlier ones) to finish without an error, then,
/// when `ready`, for the pod to be ready on `node`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlannedGate {
    pub pod: NamespacedName,
    pub ready: bool,
    pub after: Vec<usize>,
    pub node: Option<String>,
}

/// What a running step of `execute_plan` finished with.
enum Finished {
    /// An operation ran: its `seq`, step, whether it took the admin path, and outcomes.
    Op(usize, ObjectStep, bool, Vec<ScheduledOperation>),
    /// A readiness gate finished waiting for an operation's gate pod.
    Gate(Box<PlannedOp>, ObjectStep, Result<(), String>),
}

/// What a planned operation does to its object, for ordering operations on one object
/// (design D7).
#[derive(Debug, Clone, PartialEq)]
struct ObjectStep {
    key: (String, String, String),
    node: String,
    delete: bool,
    group: Option<(String, String, String)>,
}

impl ObjectStep {
    fn of(p: &PlannedOp) -> Self {
        ObjectStep {
            key: p.key.clone(),
            node: p
                .op
                .node
                .as_ref()
                .map(|n| n.node_name.clone())
                .unwrap_or_default(),
            delete: p.op.operation == OpType::Delete,
            group: p.group.clone(),
        }
    }

    /// Whether `later` must wait for this step: both touch the same object on the same
    /// node, or one removes the object and the other applies it (a delete on one node then
    /// a create on another). Applying one object (a Secret, Service, ...) to several nodes
    /// runs at once. In a group (a Recreate Deployment), a create also waits for every
    /// delete, so every old pod is gone before a new one starts.
    fn conflicts(&self, later: &ObjectStep) -> bool {
        let same_object =
            self.key == later.key && (self.node == later.node || self.delete != later.delete);
        // a DaemonSet's group (see `ordering_group`) orders each node on its own
        let per_node = self
            .group
            .as_ref()
            .is_some_and(|(kind, _, _)| kind == "DaemonSet");
        let group_order = self.group.is_some()
            && self.group == later.group
            && self.delete
            && !later.delete
            && (!per_node || self.node == later.node);
        same_object || group_order
    }
}

impl DefaultScheduler {
    /// Plans every object of an apply without calling a node, the way `--dry-run` does
    /// but printing nothing, and leaves `state` as it will be if every operation
    /// succeeds. Returns the planned operations in order, and the objects that couldn't
    /// be planned as failed `Info` operations, already reported; none of a failed
    /// object's operations is planned, and `state` is as if it had never been planned.
    pub(crate) async fn plan_all(
        &self,
        conns: &NodeClients,
        state: &mut ClusterState,
        objects: Vec<SupportedResources>,
    ) -> (Vec<PlannedOp>, Vec<ScheduledOperation>) {
        let siblings = Self::claim_siblings(&objects);
        let fetched: Vec<ResourceType> = objects.iter().map(Into::into).collect();
        let mut touched: HashSet<(String, String, String, String)> = HashSet::new();
        let mut planned = vec![];
        let mut failed = vec![];
        for object in apply_order(objects) {
            // a failed object's ops are dropped, so what it planned into `state` is too
            let before = state.clone();
            let group = Self::ordering_group(&object);
            match self
                .schedule_one(conns, state, object.clone(), &siblings, true)
                .await
            {
                Ok(ops) => {
                    for mut op in ops {
                        let name = op.resource.name();
                        let key = (op.resource.to_string(), name.namespace, name.name);
                        let expect =
                            Self::expected_copy(&before, &op, &fetched, &key, &mut touched);
                        let gate = op
                            .gate
                            .take()
                            .map(|g| Self::resolve_gate(&before, &planned, g));
                        planned.push(PlannedOp {
                            stage: op.resource.apply_rank(),
                            key,
                            seq: planned.len(),
                            group: group.clone(),
                            home_records: std::mem::take(&mut op.home_records),
                            expect,
                            gate,
                            op,
                        });
                    }
                }
                Err(err) => {
                    *state = before;
                    println!(
                        "{} failed to schedule {} {}: {}",
                        CROSS_EMOJI,
                        object,
                        object.name(),
                        crate::report::hang(&err.to_string(), "  ")
                    );
                    failed
                        .push(ScheduledOperation::new(OpType::Info, object).error(err.to_string()));
                }
            }
        }
        (planned, failed)
    }

    /// `gate` against the operations planned so far (statefulsets design D5): it waits
    /// for every earlier operation on its pod, and the pod is where the last of them
    /// creates it, or else where it runs now.
    fn resolve_gate(before: &ClusterState, planned: &[PlannedOp], gate: Gate) -> PlannedGate {
        let key = (
            "Pod".to_string(),
            gate.pod.namespace.clone(),
            gate.pod.name.clone(),
        );
        let earlier: Vec<&PlannedOp> = planned.iter().filter(|p| p.key == key).collect();
        let node = earlier
            .iter()
            .rev()
            .find(|p| p.op.operation != OpType::Delete)
            .and_then(|p| p.op.node.as_ref().map(|n| n.node_name.clone()))
            .or_else(|| {
                before
                    .locate_pods(&gate.pod.name, &gate.pod.namespace)
                    .first()
                    .map(|(_, n)| n.node_name.clone())
            });
        PlannedGate {
            after: earlier.iter().map(|p| p.seq).collect(),
            pod: gate.pod,
            ready: gate.ready,
            node,
        }
    }

    fn expected_copy(
        before: &ClusterState,
        op: &ScheduledOperation,
        fetched: &[ResourceType],
        key: &(String, String, String),
        touched: &mut HashSet<(String, String, String, String)>,
    ) -> Option<crate::skatelet::protocol::Expected> {
        use crate::skatelet::protocol::Expected;
        let node = op.node.as_ref()?.node_name.clone();
        let first = touched.insert((key.0.clone(), key.1.clone(), key.2.clone(), node.clone()));
        let kind: ResourceType = (&op.resource).into();
        let writes = matches!(op.operation, OpType::Create | OpType::Clobber);
        if !first || !writes || !fetched.contains(&kind) || needs_admin_path(&op.resource) {
            return None;
        }
        let copy = before
            .catalogue(Some(&node), &[kind], Some(&key.1), Some(&key.2))
            .first()
            .map(|c| Expected::Copy {
                generation: c.object.generation,
                hash: c.object.manifest_hash.clone(),
            });
        Some(copy.unwrap_or(Expected::Absent {}))
    }

    /// The ordering group of a Recreate Deployment's or a DaemonSet's operations: its key.
    fn ordering_group(object: &SupportedResources) -> Option<(String, String, String)> {
        let name = object.name();
        let d = match object {
            SupportedResources::Deployment(d) => d,
            SupportedResources::DaemonSet(_) => {
                return Some((object.to_string(), name.namespace, name.name));
            }
            _ => return None,
        };
        let strategy = d.spec.as_ref().and_then(|s| s.strategy.as_ref());
        match strategy
            .and_then(|s| s.type_.as_deref())
            .unwrap_or_default()
        {
            "" | "Recreate" => Some((object.to_string(), name.namespace, name.name)),
            _ => None,
        }
    }

    /// Runs a plan from `plan_all` (design D2, D3, D7): stage by stage, each finishing on
    /// every node before the next starts; within a stage, nodes run at once, up to
    /// `NODE_CONCURRENCY` operations each, an operation starting only once every earlier
    /// one on the same object has finished, on any node, and admin-path operations one
    /// at a time. Each outcome is printed as it completes; a failure doesn't stop the
    /// rest. `state` is already the planned state, so it's left as it is. Returns the
    /// outcomes (with any failed PVC home record writes after their pod) in plan order;
    /// moves are returned unrun, for `run_moves`.
    pub(crate) async fn execute_plan(
        &self,
        conns: &NodeClients,
        state: &mut ClusterState,
        plan: Vec<PlannedOp>,
    ) -> Vec<ScheduledOperation> {
        let state: &ClusterState = state;
        let cluster_name = state.cluster_name.clone();
        let admin = self.admin.cluster(&cluster_name);
        let mut outcomes: BTreeMap<usize, Vec<ScheduledOperation>> = BTreeMap::new();
        let mut stages: BTreeMap<u8, Vec<PlannedOp>> = BTreeMap::new();
        for p in plan.into_iter().sorted_by_key(|p| p.seq) {
            stages.entry(p.stage).or_default().push(p);
        }

        for (_, mut pending) in stages {
            // Class writes can fail after planning. Never activate a dependent
            // route against a previous, potentially wider policy.
            pending.retain(|p| {
                let SupportedResources::Ingress(site) = &p.op.resource else {
                    return true;
                };
                let class = crate::ingress_access::selected(site);
                let failed = outcomes.values().flatten().any(|o| {
                    o.error.is_some() && matches!(&o.resource,
                        SupportedResources::IngressClass(c) if c.metadata.name.as_deref() == Some(class))
                });
                if failed {
                    let blocked = p.op.clone().error(format!("IngressClass {class} failed to apply"));
                    outcomes.insert(p.seq, Self::report_unrun(blocked));
                }
                !failed
            });
            if let Err(lost) = self.lease.check() {
                for p in pending {
                    outcomes.insert(p.seq, Self::report_unrun(p.op.error(lost.clone())));
                }
                continue;
            }
            let mut running: FuturesUnordered<
                std::pin::Pin<Box<dyn std::future::Future<Output = Finished> + '_>>,
            > = FuturesUnordered::new();
            let mut on_node: HashMap<String, usize> = HashMap::new();
            let mut busy: Vec<ObjectStep> = vec![];
            let mut admin_running = false;
            let (ready_timeout, ready_poll) = self.ready_wait;
            // what each gate pod's readiness wait found, for the pod's later operations
            let mut readiness: HashMap<NamespacedName, Result<(), String>> = HashMap::new();
            loop {
                // start every pending op that may start, in plan order
                let mut waiting: Vec<ObjectStep> = vec![];
                let mut i = 0;
                while i < pending.len() {
                    let p = &pending[i];
                    if !Self::calls_a_node(&p.op) {
                        let p = pending.remove(i);
                        outcomes.insert(p.seq, Self::report_unrun(p.op));
                        continue;
                    }
                    let step = ObjectStep::of(p);
                    let conflicts = waiting.iter().chain(&busy).any(|s| s.conflicts(&step));
                    // a gate first waits for its pod's earlier operations (statefulsets D5)
                    if let Some(gate) = p.gate.clone() {
                        if conflicts || !gate.after.iter().all(|s| outcomes.contains_key(s)) {
                            waiting.push(step);
                            i += 1;
                            continue;
                        }
                        let failed = gate
                            .after
                            .iter()
                            .flat_map(|s| &outcomes[s])
                            .any(|o| o.error.is_some());
                        if failed {
                            let p = pending.remove(i);
                            let err = format!("waits for pod {}, which failed", gate.pod.name);
                            outcomes.insert(p.seq, Self::report_unrun(p.op.error(err)));
                            continue;
                        }
                        match (gate.ready, readiness.get(&gate.pod)) {
                            (false, _) | (true, Some(Ok(()))) => {
                                // passed: start it as an ungated op, on this same pass
                                pending[i].gate = None;
                                continue;
                            }
                            (true, Some(Err(err))) => {
                                let p = pending.remove(i);
                                outcomes.insert(p.seq, Self::report_unrun(p.op.error(err.clone())));
                                continue;
                            }
                            (true, None) => {}
                        }
                        {
                            // holds its object, but no node slot, while it waits
                            let p = pending.remove(i);
                            busy.push(step.clone());
                            running.push(Box::pin(async move {
                                let ready = match &gate.node {
                                    Some(node) => {
                                        statefulset::wait_ready(
                                            conns,
                                            node,
                                            &gate.pod,
                                            ready_timeout,
                                            ready_poll,
                                        )
                                        .await
                                    }
                                    None => Err(format!("pod {} not found", gate.pod.name)),
                                };
                                Finished::Gate(Box::new(p), step, ready)
                            }));
                            continue;
                        }
                    }
                    let needs_admin = needs_admin_path(&p.op.resource);
                    let startable = !conflicts
                        && on_node.get(&step.node).copied().unwrap_or(0) < NODE_CONCURRENCY
                        && !(needs_admin && admin_running);
                    if !startable {
                        waiting.push(step);
                        i += 1;
                        continue;
                    }
                    let p = pending.remove(i);
                    *on_node.entry(step.node.clone()).or_default() += 1;
                    busy.push(step.clone());
                    admin_running |= needs_admin;
                    running.push(Box::pin(async move {
                        let seq = p.seq;
                        let ops = Self::run_planned(conns, admin, state, p).await;
                        Finished::Op(seq, step, needs_admin, ops)
                    }));
                }
                let Some(finished) = running.next().await else {
                    // nothing running, so nothing pending can start any more
                    for p in pending.drain(..) {
                        let err = "internal scheduler error: waits for an operation that never ran";
                        outcomes.insert(p.seq, Self::report_unrun(p.op.error(err.to_string())));
                    }
                    break;
                };
                match finished {
                    Finished::Op(seq, step, was_admin, ops) => {
                        *on_node.entry(step.node.clone()).or_default() -= 1;
                        if let Some(i) = busy.iter().position(|s| *s == step) {
                            busy.remove(i);
                        }
                        admin_running &= !was_admin;
                        outcomes.insert(seq, ops);
                    }
                    Finished::Gate(p, step, ready) => {
                        if let Some(i) = busy.iter().position(|s| *s == step) {
                            busy.remove(i);
                        }
                        let mut p = *p;
                        if let Some(gate) = &p.gate {
                            readiness.insert(gate.pod.clone(), ready.clone());
                        }
                        // a wait can take minutes: the lease may be gone by now
                        let ready = ready.and(self.lease.check());
                        match ready {
                            Ok(()) => {
                                p.gate = None;
                                let at = pending.partition_point(|q| q.seq < p.seq);
                                pending.insert(at, p);
                            }
                            Err(err) => {
                                outcomes.insert(p.seq, Self::report_unrun(p.op.error(err)));
                            }
                        }
                    }
                }
            }
        }
        outcomes.into_values().flatten().collect()
    }

    /// Whether running `op` calls a node: deletes and creates do; anything that failed in
    /// planning, moves (run later by `run_moves`), and informational ops don't.
    fn calls_a_node(op: &ScheduledOperation) -> bool {
        op.error.is_none()
            && matches!(
                op.operation,
                OpType::Delete | OpType::Create | OpType::Clobber
            )
    }

    /// Reports an op that calls no node (see `calls_a_node`) as `apply` does, and returns
    /// what goes into the results for it.
    fn report_unrun(op: ScheduledOperation) -> Vec<ScheduledOperation> {
        let node_name = op.node.clone().map(|n| n.node_name).unwrap_or_default();
        if let Some(err) = &op.error {
            println!(
                "{} {} {}: {}",
                CROSS_EMOJI,
                op.resource,
                op.resource.name(),
                crate::report::hang(&err.to_string(), "  ")
            );
            return vec![op];
        }
        match op.operation {
            OpType::Info => {
                if !op.silent {
                    println!(
                        "{} {} on {}",
                        op.operation.symbol(),
                        op.resource.name(),
                        node_name
                    );
                }
                vec![op]
            }
            OpType::Unchanged => {
                if !op.silent {
                    println!(
                        "{} {} {} unchanged on {}",
                        op.operation.symbol(),
                        op.resource,
                        op.resource.name(),
                        node_name
                    );
                }
                vec![]
            }
            // run by `run_moves` after every stage
            _ => vec![op],
        }
    }

    /// Runs one delete or create of a plan on its node, as `apply` does for a real apply,
    /// and prints its outcome. A pod create then writes its PVC home records.
    async fn run_planned(
        conns: &NodeClients,
        admin: ClusterAdmin<'_>,
        state: &ClusterState,
        planned: PlannedOp,
    ) -> Vec<ScheduledOperation> {
        let mut op = planned.op;
        let node_name = op
            .node
            .as_ref()
            .map(|n| n.node_name.clone())
            .unwrap_or_default();
        if op.operation == OpType::Delete {
            match Self::remove_existing(conns, admin, op.clone()).await {
                Ok((_, stderr)) => {
                    if !op.silent || !stderr.trim().is_empty() {
                        let line = format!(
                            "{} {} {} deleted on node {}",
                            op.operation.symbol(),
                            op.resource,
                            op.resource.name(),
                            node_name
                        );
                        println!("{}", crate::report::with_warnings(line, &stderr));
                    }
                }
                Err(err) => {
                    println!(
                        "{} {} {} deletion failed on node {}: {}",
                        CROSS_EMOJI,
                        op.resource,
                        op.resource.name(),
                        node_name,
                        crate::report::hang(&err.to_string(), "  ")
                    );
                    op.error = Some(err.to_string());
                }
            }
            return vec![op];
        }

        let applied = async {
            if op.node.is_none() {
                return Err(anyhow!("internal scheduler error: no node planned").into());
            }
            let client = conns
                .find(&node_name)
                .ok_or_else(|| anyhow!("no client for node {}", node_name))?;
            let serialized =
                serde_yaml::to_string(&op.resource).context("failed to serialize object")?;
            match planned.expect.clone() {
                Some(expect) => client.apply_resource_expecting(&serialized, expect).await,
                None => apply_on_node(client.as_ref(), admin, &op.resource, &serialized).await,
            }
        }
        .await;
        match applied {
            Ok((_, stderr)) => {
                if !op.silent || !stderr.trim().is_empty() {
                    let line = format!(
                        "{} {} {} {} on node {}",
                        op.operation.symbol(),
                        op.resource,
                        &op.resource.name(),
                        op.operation.applied(),
                        node_name
                    );
                    println!("{}", crate::report::with_warnings(line, &stderr));
                }
                let mut ops = vec![op];
                // `state` already holds the records: only the nodes need them
                match Self::write_home_records(
                    conns,
                    admin,
                    state,
                    &planned.home_records,
                    &node_name,
                    false,
                    false,
                )
                .await
                {
                    Ok((failed, _)) => ops.extend(failed),
                    Err(err) => {
                        println!(
                            "{} failed to record home node {}: {}",
                            CROSS_EMOJI, node_name, err
                        );
                        ops.extend(planned.home_records.into_iter().map(|r| {
                            ScheduledOperation::new(OpType::Clobber, r).error(err.to_string())
                        }));
                    }
                }
                ops
            }
            Err(err) => {
                println!(
                    "{} {} {} creation failed on node {}: {}",
                    CROSS_EMOJI,
                    op.resource,
                    op.resource.name(),
                    node_name,
                    crate::report::hang(&err.to_string(), "  ")
                );
                op.error = Some(err.to_string());
                vec![op]
            }
        }
    }
}

#[async_trait(? Send)]
impl Scheduler for DefaultScheduler {
    async fn schedule(
        &self,
        conns: &NodeClients,
        state: &mut ClusterState,
        objects: Vec<SupportedResources>,
        dry_run: bool,
    ) -> Result<ScheduleResult, Box<dyn Error>> {
        let mut results = ScheduleResult { placements: vec![] };
        if !dry_run {
            let (plan, failed) = self.plan_all(conns, state, objects).await;
            let mut results = self.run_plan(conns, state, plan).await;
            results.placements.extend(failed);
            return Ok(results);
        }
        let siblings = Self::claim_siblings(&objects);
        let objects = apply_order(objects);
        for object in objects {
            match self
                .schedule_one(conns, state, object.clone(), &siblings, false)
                .await
            {
                Ok(placements) => {
                    // moved, not copied: each placement carries its node's whole state,
                    // so copying the list per object grew with objects × cluster size
                    results.placements.extend(placements);
                }
                Err(err) => {
                    println!(
                        "{} failed to schedule {} {}: {}",
                        CROSS_EMOJI,
                        object,
                        object.name(),
                        crate::report::hang(&err.to_string(), "  ")
                    );
                    results.placements.push(
                        ScheduledOperation::new(OpType::Info, object.clone())
                            .error(err.to_string()),
                    );
                }
            }
        }
        Ok(results)
    }
}

impl DefaultScheduler {
    /// Runs a plan from `plan_all`: `execute_plan`, then its volume moves.
    pub(crate) async fn run_plan(
        &self,
        conns: &NodeClients,
        state: &mut ClusterState,
        plan: Vec<PlannedOp>,
    ) -> ScheduleResult {
        let mut results = ScheduleResult {
            placements: self.execute_plan(conns, state, plan).await,
        };
        self.run_moves(conns, state, &mut results).await;
        results
    }

    /// Runs the planned moves in `results` one after another, after every other
    /// operation, replacing each with its outcome. A failed move doesn't stop the others
    /// (design D3).
    async fn run_moves(
        &self,
        conns: &NodeClients,
        state: &mut ClusterState,
        results: &mut ScheduleResult,
    ) {
        let (moves, mut rest): (Vec<_>, Vec<_>) = std::mem::take(&mut results.placements)
            .into_iter()
            .partition(|op| op.operation == OpType::Move && op.error.is_none());
        if !moves.is_empty() {
            println!(
                "{} running {} planned volume move(s), one at a time",
                OpType::Info.symbol(),
                moves.len()
            );
        }
        let cluster_name = state.cluster_name.clone();
        let admin = self.admin.cluster(&cluster_name);
        for op in moves {
            if let Err(lost) = self.lease.check() {
                rest.extend(Self::report_unrun(op.error(lost)));
                continue;
            }
            rest.push(run_move(self.transfer.as_ref(), conns, admin, state, op).await);
        }
        results.placements = rest;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::state::NodeStatus;
    use crate::test_helpers;
    use crate::test_helpers::objects::WithPod;
    use k8s_openapi::api::apps::v1::{DeploymentSpec, DeploymentStrategy};
    use k8s_openapi::api::core::v1::{Container, PodSpec, PodTemplateSpec, Secret};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
    use std::cmp::max;
    use std::collections::BTreeMap;

    /// A scoped refresh plans what a full one does (openspec change `scoped-refresh`, D5).
    mod scoped_refresh {
        use super::*;
        use crate::skatelet::protocol::InfoScope;
        use crate::test_helpers::objects::{node_state, stored_record};
        use k8s_openapi::api::core::v1::Pod;

        const STORED: [&str; 8] = [
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: api, namespace: web}\nspec:\n  replicas: 2\n  selector: {matchLabels: {app: api}}\n  template:\n    metadata: {labels: {app: api}}\n    spec:\n      containers: [{name: app, image: nginx:1}]\n",
            "apiVersion: v1\nkind: Service\nmetadata: {name: api, namespace: web}\nspec:\n  selector: {app: api}\n  ports: [{port: 80}]\n",
            "apiVersion: networking.k8s.io/v1\nkind: Ingress\nmetadata: {name: api, namespace: web}\nspec:\n  rules: [{host: example.com, http: {paths: [{path: /, pathType: Prefix, backend: {service: {name: api, port: {number: 80}}}}]}}]\n",
            "apiVersion: v1\nkind: Secret\nmetadata: {name: db, namespace: web}\nstringData: {password: one}\n",
            "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: cfg, namespace: web}\ndata: {LEVEL: info}\n",
            "apiVersion: batch/v1\nkind: CronJob\nmetadata: {name: backup, namespace: web}\nspec:\n  schedule: '0 * * * *'\n  jobTemplate:\n    spec:\n      template:\n        spec:\n          containers: [{name: job, image: busybox}]\n          restartPolicy: OnFailure\n",
            "apiVersion: storage.k8s.io/v1\nkind: StorageClass\nmetadata: {name: skate-local}\nprovisioner: skate.io/local\n",
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {name: data, namespace: web}\nspec:\n  storageClassName: skate-local\n  accessModes: [ReadWriteOnce]\n  resources: {requests: {storage: 1Gi}}\n",
        ];

        /// Two nodes of different sizes holding every kind, with one of `api`'s pods on
        /// each and an unrelated pod on the bigger one.
        fn cluster() -> ClusterState {
            let pod = |name: &str, app: &str| {
                let mut meta: ObjectMeta =
                    NamespacedName::from(format!("{name}.web").as_str()).into();
                let labels = meta.labels.get_or_insert_default();
                labels.insert(SkateLabels::Deployment.to_string(), app.to_string());
                labels.insert("app".to_string(), app.to_string());
                Pod {
                    metadata: meta,
                    ..Default::default()
                }
            };
            let node = |name: &str, cpus: usize, mib: u64| {
                let mut n = node_state(name);
                let si = n.host_info.as_mut().unwrap().system_info.as_mut().unwrap();
                si.num_cpus = cpus;
                si.total_memory_mib = mib;
                si.used_memory_mib = mib / 4;
                si.resources = STORED.iter().map(|y| stored_record(y, |_| {})).collect();
                n
            };
            ClusterState {
                cluster_name: "test".to_string(),
                pinned_region: None,
                node_rates: Default::default(),
                nodes: vec![
                    node("n1", 8, 16384)
                        .with_pod(&pod("dpl-api-0", "api"))
                        .with_pod(&pod("dpl-other-0", "other")),
                    node("n2", 2, 4096).with_pod(&pod("dpl-api-1", "api")),
                ],
            }
        }

        /// What applying each object plans: changes to what's stored, and new objects.
        const APPLIED: [&str; 9] = [
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: api, namespace: web}\nspec:\n  replicas: 3\n  selector: {matchLabels: {app: api}}\n  template:\n    metadata: {labels: {app: api}}\n    spec:\n      containers: [{name: app, image: nginx:2}]\n      volumes: [{name: data, persistentVolumeClaim: {claimName: data}}]\n",
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: web, namespace: web}\nspec:\n  replicas: 2\n  selector: {matchLabels: {app: web}}\n  template:\n    metadata: {labels: {app: web}}\n    spec:\n      containers: [{name: app, image: nginx:1}]\n",
            "apiVersion: apps/v1\nkind: DaemonSet\nmetadata: {name: agent, namespace: web}\nspec:\n  selector: {matchLabels: {app: agent}}\n  template:\n    metadata: {labels: {app: agent}}\n    spec:\n      containers: [{name: app, image: busybox}]\n",
            "apiVersion: batch/v1\nkind: CronJob\nmetadata: {name: backup, namespace: web}\nspec:\n  schedule: '30 * * * *'\n  jobTemplate:\n    spec:\n      template:\n        spec:\n          containers: [{name: job, image: busybox}]\n          restartPolicy: OnFailure\n",
            "apiVersion: v1\nkind: Service\nmetadata: {name: api, namespace: web}\nspec:\n  selector: {app: api}\n  ports: [{port: 8080}]\n",
            "apiVersion: networking.k8s.io/v1\nkind: Ingress\nmetadata: {name: api, namespace: web}\nspec:\n  rules: [{host: other.example.com, http: {paths: [{path: /, pathType: Prefix, backend: {service: {name: api, port: {number: 80}}}}]}}]\n",
            "apiVersion: v1\nkind: Secret\nmetadata: {name: db, namespace: web}\nstringData: {password: two}\n",
            "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: cfg, namespace: web}\ndata: {LEVEL: debug}\n",
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {name: logs, namespace: web}\nspec:\n  storageClassName: skate-local\n  accessModes: [ReadWriteOnce]\n  resources: {requests: {storage: 1Gi}}\n",
        ];

        /// A plan, or its error, in a form two runs can be compared by.
        fn plan_of(mut state: ClusterState, object: &SupportedResources) -> String {
            let placing = state.clone();
            // where `schedule_one` would place a pod the plan leaves unplaced
            let placed = |op: &ScheduledOperation| match (&op.node, &op.resource) {
                (None, SupportedResources::Pod(pod)) => {
                    let home =
                        DefaultScheduler::pvc_home(&placing, pod).map(|h| h.map(|n| n.node_name));
                    // every node's score: the choice itself breaks ties at random
                    let (selection, scores) =
                        PodScheduler::new().choose_node_scored(&placing.nodes, pod, &[]);
                    let rejected: Vec<_> = selection
                        .rejected
                        .iter()
                        .map(|r| format!("{} {}", r.node_name, r.reason))
                        .collect();
                    format!(" placed {home:?} {scores:?} {rejected:?}")
                }
                _ => String::new(),
            };
            match DefaultScheduler::plan(&mut state, object, false) {
                Ok(plan) => {
                    // each operation carries its node's whole state, which a scope trims
                    // by design: compare the node by name, and everything else in full
                    let mut actions: Vec<_> = plan
                        .actions
                        .into_iter()
                        .map(|(k, ops)| {
                            // a Recreate plan merges its operations from a HashMap, so
                            // their order varies between any two runs
                            let ops: Vec<String> = ops
                                .into_iter()
                                .map(|op| {
                                    let node = op.node.as_ref().map(|n| n.node_name.clone());
                                    let placed = placed(&op);
                                    let op = ScheduledOperation { node: None, ..op };
                                    format!("{node:?}{placed} {op:?}")
                                })
                                .sorted()
                                .collect();
                            format!("{k}: {ops:?}")
                        })
                        .collect();
                    actions.sort();
                    actions.join("\n")
                }
                Err(e) => format!("error: {e}"),
            }
        }

        #[test]
        fn placing_plans_what_a_full_refresh_plans() {
            let full = cluster();
            for yaml in APPLIED {
                let object = fixed_up(yaml).remove(0);
                let kind: ResourceType = (&object).into();
                let scoped = full.scoped(&InfoScope::placing(std::slice::from_ref(&kind)));
                assert_eq!(
                    plan_of(scoped, &object),
                    plan_of(full.clone(), &object),
                    "{kind}"
                );
            }
        }
    }

    #[tokio::test]
    async fn class_failure_blocks_dependent_ingress_on_every_node() {
        use crate::test_helpers::{
            objects::node_state,
            ssh_mocks::{MockNodeClient, MockTransport},
        };
        let mut state = ClusterState {
            nodes: vec![node_state("one"), node_state("two")],
            ..Default::default()
        };
        let clients = [
            MockNodeClient::new("one"),
            MockNodeClient::new("two").with_admin_transport(MockTransport::default()),
        ];
        let conns = NodeClients {
            clients: clients
                .iter()
                .map(|c| Box::new(c.clone()) as Box<dyn NodeClient>)
                .collect(),
        };
        let scheduler = DefaultScheduler::with_admin_session(Arc::new(
            AdminSession::with_password(Some("test".to_string().into())),
        ));
        let list = serde_yaml::from_str::<serde_yaml::Value>(
            "kind: List
apiVersion: v1
items:
- apiVersion: networking.k8s.io/v1
  kind: Ingress
  metadata: {name: api, namespace: web}
  spec: {ingressClassName: vpn}
- apiVersion: networking.k8s.io/v1
  kind: IngressClass
  metadata:
    name: vpn
    annotations: {skate.io/allow-source-ranges: 10.1.0.0/16}
  spec: {controller: skate.io/ingress}",
        )
        .unwrap();
        let objects = crate::apply::resources_from_document(&list)
            .unwrap()
            .into_iter()
            .map(|r| r.fixup().unwrap())
            .collect();
        let result = scheduler
            .schedule(&conns, &mut state, objects, false)
            .await
            .unwrap();
        assert!(result.check().is_err());
        assert_eq!(
            result
                .placements
                .iter()
                .filter(
                    |o| matches!(o.resource, SupportedResources::Ingress(_)) && o.error.is_some()
                )
                .count(),
            2
        );
        for c in clients {
            assert!(!c.calls().iter().any(|(op, _)| op == "apply_resource"));
        }
    }

    #[test]
    fn ingress_requires_matching_versions_of_its_selected_class_on_every_node() {
        use crate::test_helpers::objects::{class_records, node_state};
        let mut state = ClusterState {
            nodes: vec![node_state("one"), node_state("two")],
            ..Default::default()
        };
        for node in &mut state.nodes {
            node.host_info
                .as_mut()
                .unwrap()
                .system_info
                .as_mut()
                .unwrap()
                .resources = class_records();
        }
        let mut site = Ingress::default();
        site.metadata = crate::util::NamespacedName::new("app", "web").into();
        for change_hash in [false, true] {
            let info = state.nodes[1]
                .host_info
                .as_mut()
                .unwrap()
                .system_info
                .as_mut()
                .unwrap();
            info.resources = class_records();
            if change_hash {
                info.resources[0].manifest_hash.push_str("-stale");
            } else {
                info.resources[0].generation += 1;
            }
            let err = DefaultScheduler::plan_ingress(&state, &site)
                .err()
                .unwrap()
                .to_string();
            assert!(
                err.contains("internal") && err.contains("one and two"),
                "{err}"
            );
        }
        site.spec.get_or_insert_default().ingress_class_name = Some("external".into());
        DefaultScheduler::plan_ingress(&state, &site).unwrap();
    }

    #[tokio::test]
    async fn class_writes_precede_sites_and_identical_reapply_verifies_each_node() {
        use crate::test_helpers::{objects::node_state, ssh_mocks::MockNodeClient};
        let mut state = ClusterState {
            nodes: vec![node_state("one"), node_state("two")],
            ..Default::default()
        };
        let clients = ["one", "two"].map(MockNodeClient::new);
        let conns = NodeClients {
            clients: clients
                .iter()
                .map(|c| Box::new(c.clone()) as Box<dyn NodeClient>)
                .collect(),
        };
        let scheduler = DefaultScheduler::new();
        let site = "apiVersion: networking.k8s.io/v1\nkind: Ingress\nmetadata: {name: api, namespace: web}\nspec: {ingressClassName: vpn}";
        let class = include_str!("../examples/ingress-class.yaml");
        for bad in ["missing", "''"] {
            let result = scheduler
                .schedule(
                    &conns,
                    &mut state,
                    fixed_up(&site.replace("vpn", bad)),
                    false,
                )
                .await
                .unwrap();
            assert!(result.check().is_err());
        }
        let combined = fixed_up(&format!("{site}\n---\n{class}"));
        scheduler
            .schedule(&conns, &mut state, combined, false)
            .await
            .unwrap()
            .check()
            .unwrap();
        for c in &clients {
            let calls = c.calls();
            assert_eq!(calls[0].0, "apply_resource_admin");
            assert!(calls[0].1.contains("IngressClass"));
            assert_eq!(calls.last().unwrap().0, "apply_resource");
        }
        let edited = class.replace("10.13.13.0/24", "10.2.0.0/16");
        for yaml in [&edited, &edited] {
            let result = scheduler
                .schedule(&conns, &mut state, fixed_up(yaml), false)
                .await
                .unwrap();
            result.check().unwrap();
            for node in &state.nodes {
                let rows = &node.system_info().unwrap().resources;
                assert_eq!(
                    rows.iter()
                        .find(|r| r.resource_type == ResourceType::IngressClass)
                        .unwrap()
                        .generation,
                    2
                );
                assert_eq!(
                    rows.iter()
                        .find(|r| r.resource_type == ResourceType::Ingress)
                        .unwrap()
                        .generation,
                    1
                );
            }
        }
        for c in clients {
            assert_eq!(
                c.calls()
                    .iter()
                    .filter(|(op, _)| op == "apply_resource_admin")
                    .count(),
                3
            );
        }
    }

    fn fixed_up(yaml: &str) -> Vec<SupportedResources> {
        serde_yaml::Deserializer::from_str(yaml)
            .filter_map(|doc| {
                let v = <serde_yaml::Value as serde::Deserialize>::deserialize(doc).unwrap();
                if v.is_null() {
                    return None;
                }
                Some(SupportedResources::try_from(&v).unwrap().fixup().unwrap())
            })
            .collect()
    }

    /// Pod ops of a deployment plan as (operation, pod name, template-hash label), and
    /// the deployment's `skate.io/template-hash` annotation.
    fn template_hash_ops(plan: &ApplyPlan) -> (Vec<(OpType, String, String)>, String) {
        let mut annotation = String::new();
        let mut ops = vec![];
        for op in plan.actions.values().flatten() {
            match &op.resource {
                SupportedResources::Deployment(d) => {
                    annotation = d.metadata.annotations.clone().unwrap_or_default()
                        [&SkateLabels::TemplateHash.to_string()]
                        .clone();
                }
                SupportedResources::Pod(p) => {
                    let label = p
                        .metadata
                        .labels
                        .clone()
                        .unwrap_or_default()
                        .get(&SkateLabels::TemplateHash.to_string())
                        .cloned()
                        .unwrap_or_default();
                    ops.push((
                        op.operation.clone(),
                        p.metadata.name.clone().unwrap_or_default(),
                        label,
                    ));
                }
                _ => {}
            }
        }
        ops.sort_by(|a, b| a.1.cmp(&b.1));
        (ops, annotation)
    }

    fn template_hash_deployment(replicas: u32, image: &str) -> Deployment {
        let SupportedResources::Deployment(d) = fixed_up(&format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {{name: api, namespace: web}}\nspec:\n  replicas: {replicas}\n  selector: {{}}\n  template:\n    spec:\n      containers:\n      - {{name: app, image: {image}}}\n"
        ))
        .remove(0) else {
            unreachable!()
        };
        d
    }

    /// Records the created pods as running on their node.
    fn run_created_pods(state: &mut ClusterState, plan: &ApplyPlan) {
        for node in state.nodes.iter_mut() {
            if let Some(si) = node.host_info.as_mut().and_then(|h| h.system_info.as_mut()) {
                si.pods.get_or_insert_with(Vec::new);
            }
        }
        for op in plan.actions.values().flatten() {
            if op.operation != OpType::Create {
                continue;
            }
            if let SupportedResources::Pod(p) = &op.resource {
                let mut info = crate::skatelet::system::podman::PodmanPodInfo::from(p.clone());
                info.status = PodmanPodStatus::Running;
                let node = &mut state.nodes[0];
                let si = node
                    .host_info
                    .as_mut()
                    .unwrap()
                    .system_info
                    .as_mut()
                    .unwrap();
                si.pods.as_mut().unwrap().push(info);
            }
        }
    }

    #[test]
    fn workload_template_hash_is_stamped_once_and_survives_unchanged_applies() {
        let mut state = ClusterState {
            cluster_name: "test".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![test_helpers::objects::node_state("node-1")],
        };
        let plan =
            DefaultScheduler::plan_deployment(&state, &template_hash_deployment(2, "busybox"))
                .unwrap();
        let (ops, annotation) = template_hash_ops(&plan);
        assert!(!annotation.is_empty());
        assert_eq!(ops.len(), 2, "{ops:?}");
        for (op, _, label) in &ops {
            assert_eq!(*op, OpType::Create);
            assert_eq!(*label, annotation);
        }
        run_created_pods(&mut state, &plan);

        // unchanged re-apply: same value, no pod restarts
        let again =
            DefaultScheduler::plan_deployment(&state, &template_hash_deployment(2, "busybox"))
                .unwrap();
        let (ops, same) = template_hash_ops(&again);
        assert_eq!(same, annotation);
        assert!(
            ops.iter().all(|(op, _, _)| *op == OpType::Unchanged),
            "{ops:?}"
        );

        // replica-only change: same value, existing pods untouched
        let scaled =
            DefaultScheduler::plan_deployment(&state, &template_hash_deployment(3, "busybox"))
                .unwrap();
        let (ops, same) = template_hash_ops(&scaled);
        assert_eq!(same, annotation);
        let ops: Vec<_> = ops
            .iter()
            .map(|(op, name, _)| (op.clone(), name.as_str()))
            .collect();
        assert!(
            ops.contains(&(OpType::Unchanged, "dpl-api-0.web")),
            "{ops:?}"
        );
        assert!(
            ops.contains(&(OpType::Unchanged, "dpl-api-1.web")),
            "{ops:?}"
        );
        assert!(ops.contains(&(OpType::Create, "dpl-api-2.web")), "{ops:?}");

        // template change: new value, pods recreated with it
        let changed =
            DefaultScheduler::plan_deployment(&state, &template_hash_deployment(2, "nginx"))
                .unwrap();
        let (ops, new_annotation) = template_hash_ops(&changed);
        assert_ne!(new_annotation, annotation);
        for (op, _, label) in ops.iter().filter(|(op, _, _)| *op == OpType::Create) {
            assert_eq!(*op, OpType::Create);
            assert_eq!(*label, new_annotation);
        }
        assert!(
            ops.iter().any(|(op, _, _)| *op == OpType::Delete),
            "{ops:?}"
        );
    }

    fn agent_daemonset() -> DaemonSet {
        let SupportedResources::DaemonSet(ds) = fixed_up(
            "apiVersion: apps/v1\nkind: DaemonSet\nmetadata: {name: agent, namespace: web}\nspec:\n  selector: {}\n  template:\n    spec:\n      containers:\n      - {name: app, image: busybox}\n",
        )
        .remove(0) else {
            unreachable!()
        };
        ds
    }

    fn cluster_of(nodes: Vec<NodeState>) -> ClusterState {
        ClusterState {
            cluster_name: "test".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes,
        }
    }

    /// The pods a DaemonSet plan creates, as (pod name, node it's bound to).
    fn daemonset_pods(state: &ClusterState) -> Vec<(String, String)> {
        let plan = DefaultScheduler::plan_daemonset(state, &agent_daemonset()).unwrap();
        let mut pods: Vec<_> = plan
            .actions
            .values()
            .flatten()
            .filter_map(|op| match &op.resource {
                SupportedResources::Pod(p) => Some((
                    op.resource.name().name,
                    p.spec.as_ref()?.node_selector.as_ref()?[&SkateLabels::Nodename.to_string()]
                        .clone(),
                )),
                _ => None,
            })
            .collect();
        pods.sort();
        pods
    }

    #[test]
    fn daemonset_pods_are_named_by_machine_id_not_node_name() {
        let renamed = |node: &str, machine: &str| {
            let mut n = test_helpers::objects::node_state(node);
            n.host_info.as_mut().unwrap().machine_id = test_helpers::objects::machine_id(machine);
            n
        };
        let id = |m: &str| test_helpers::objects::machine_id(m)[..8].to_string();
        let before = daemonset_pods(&cluster_of(vec![renamed("a", "m1"), renamed("b", "m2")]));
        let mut expected = vec![
            (format!("dms-agent-{}", id("m1")), "a".to_string()),
            (format!("dms-agent-{}", id("m2")), "b".to_string()),
        ];
        expected.sort();
        assert_eq!(before, expected);
        // the nodes swap names: each machine's pod keeps its name
        let after = daemonset_pods(&cluster_of(vec![renamed("b", "m1"), renamed("a", "m2")]));
        let mut expected = vec![
            (format!("dms-agent-{}", id("m1")), "b".to_string()),
            (format!("dms-agent-{}", id("m2")), "a".to_string()),
        ];
        expected.sort();
        assert_eq!(after, expected);
    }

    fn cordoned(name: &str) -> NodeState {
        let mut n = test_helpers::objects::node_state(name);
        n.host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .cordoned = true;
        n.status = crate::state::state::NodeStatus::Unhealthy;
        n.message = Some(crate::node_client::CORDONED_MESSAGE.into());
        n
    }

    #[test]
    fn daemonset_pods_run_on_cordoned_nodes_but_not_on_unhealthy_ones() {
        // n2's skatelet doesn't answer properly: unhealthy for more than a cordon
        let mut broken = cordoned("n3");
        broken.host_info.as_mut().unwrap().skatelet_version = None;
        let state = cluster_of(vec![
            test_helpers::objects::node_state("n1"),
            cordoned("n2"),
            broken,
        ]);
        let nodes: Vec<_> = daemonset_pods(&state).into_iter().map(|(_, n)| n).collect();
        assert_eq!(nodes, ["n1", "n2"]);
    }

    #[test]
    fn a_daemonset_pod_on_a_cordoned_node_is_unchanged() {
        use test_helpers::objects::WithPod;
        let empty = cluster_of(vec![test_helpers::objects::node_state("n1")]);
        let plan = DefaultScheduler::plan_daemonset(&empty, &agent_daemonset()).unwrap();
        let SupportedResources::Pod(pod) = plan
            .actions
            .values()
            .flatten()
            .find(|op| matches!(op.resource, SupportedResources::Pod(_)))
            .unwrap()
            .resource
            .clone()
        else {
            unreachable!()
        };
        // the node runs the planned pod
        let running = |node: NodeState| {
            let mut node = node.with_pod(&pod);
            let si = node
                .host_info
                .as_mut()
                .unwrap()
                .system_info
                .as_mut()
                .unwrap();
            for p in si.pods.iter_mut().flatten() {
                p.status = PodmanPodStatus::Running;
            }
            node
        };
        let pod_ops = |node: NodeState| -> Vec<OpType> {
            DefaultScheduler::plan_daemonset(&cluster_of(vec![node]), &agent_daemonset())
                .unwrap()
                .actions
                .values()
                .flatten()
                .filter(|op| matches!(op.resource, SupportedResources::Pod(_)))
                .map(|op| op.operation.clone())
                .collect()
        };
        assert_eq!(
            pod_ops(running(test_helpers::objects::node_state("n1"))),
            [OpType::Unchanged]
        );
        assert_eq!(pod_ops(running(cordoned("n1"))), [OpType::Unchanged]);
    }

    #[test]
    fn only_daemonset_pods_pass_the_unschedulable_filter_on_a_cordoned_node() {
        use crate::scheduler::plugins::Filter;
        let filter = unschedulable::UnschedulableFilter {};
        let node = cordoned("n1");
        let labelled = |labels: &[(&str, &str)]| Pod {
            metadata: ObjectMeta {
                labels: Some(
                    labels
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                ),
                ..Default::default()
            },
            ..Default::default()
        };
        let ds_pod = labelled(&[(&SkateLabels::Daemonset.to_string(), "agent")]);
        assert!(filter.filter(&ds_pod, &node).is_ok());
        assert!(filter.filter(&labelled(&[]), &node).is_err());
    }

    #[test]
    fn a_daemonset_needs_each_node_s_machine_id_and_distinct_ones() {
        let mut missing = test_helpers::objects::node_state("n2");
        missing.host_info.as_mut().unwrap().machine_id = String::new();
        let state = cluster_of(vec![test_helpers::objects::node_state("n1"), missing]);
        let err = DefaultScheduler::plan_daemonset(&state, &agent_daemonset())
            .err()
            .unwrap()
            .to_string();
        assert_eq!(
            err,
            "node n2 reports no machine id (/etc/machine-id), which names its DaemonSet pods"
        );

        let mut clone = test_helpers::objects::node_state("n2");
        clone.host_info.as_mut().unwrap().machine_id = test_helpers::objects::machine_id("n1");
        let state = cluster_of(vec![test_helpers::objects::node_state("n1"), clone]);
        let err = DefaultScheduler::plan_daemonset(&state, &agent_daemonset())
            .err()
            .unwrap()
            .to_string();
        assert!(
            err.starts_with("nodes n1 and n2 have machine ids starting "),
            "{err}"
        );
    }

    #[test]
    fn a_daemonset_removes_its_old_named_pod_before_creating_the_new_one() {
        use test_helpers::objects::WithPod;
        let old = Pod {
            metadata: ObjectMeta {
                name: Some("dms-agent-n1.web".into()),
                namespace: Some("web".into()),
                labels: Some(BTreeMap::from([
                    (SkateLabels::Name.to_string(), "dms-agent-n1".into()),
                    (SkateLabels::Namespace.to_string(), "web".into()),
                    (SkateLabels::Daemonset.to_string(), "agent".into()),
                ])),
                ..Default::default()
            },
            ..Default::default()
        };
        let state = cluster_of(vec![test_helpers::objects::node_state("n1").with_pod(&old)]);
        let plan = DefaultScheduler::plan_daemonset(&state, &agent_daemonset()).unwrap();
        let new = format!(
            "dms-agent-{}",
            &test_helpers::objects::machine_id("n1")[..8]
        );
        let ops: Vec<_> = plan.actions[&NamespacedName::new(&new, "web")]
            .iter()
            .map(|op| (op.operation.clone(), op.resource.name().name))
            .collect();
        assert_eq!(
            ops,
            [
                (OpType::Delete, "dms-agent-n1".to_string()),
                (OpType::Create, new)
            ]
        );
    }

    #[test]
    fn a_daemonset_create_waits_only_for_deletes_on_its_node() {
        let step = |node: &str, delete: bool, object: &SupportedResources| ObjectStep {
            key: ("Pod".into(), "web".into(), format!("{node}-{delete}")),
            node: node.into(),
            delete,
            group: DefaultScheduler::ordering_group(object),
        };
        let ds = SupportedResources::DaemonSet(agent_daemonset());
        assert!(step("n1", true, &ds).conflicts(&step("n1", false, &ds)));
        assert!(!step("n1", true, &ds).conflicts(&step("n2", false, &ds)));
        // a Recreate Deployment's create waits for deletes on every node
        let d = fixed_up("apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: api, namespace: web}\nspec:\n  strategy: {type: Recreate}\n  selector: {}\n  template:\n    spec:\n      containers:\n      - {name: app, image: busybox}\n").remove(0);
        assert!(step("n1", true, &d).conflicts(&step("n2", false, &d)));
    }

    #[test]
    fn daemonset_and_cronjob_pods_carry_the_template_hash() {
        let state = ClusterState {
            cluster_name: "test".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![test_helpers::objects::node_state("node-1")],
        };
        let key = SkateLabels::TemplateHash.to_string();
        let SupportedResources::DaemonSet(ds) = fixed_up(
            "apiVersion: apps/v1\nkind: DaemonSet\nmetadata: {name: agent, namespace: web}\nspec:\n  selector: {}\n  template:\n    spec:\n      containers:\n      - {name: app, image: busybox}\n",
        )
        .remove(0) else {
            unreachable!()
        };
        let plan = DefaultScheduler::plan_daemonset(&state, &ds).unwrap();
        let mut annotation = None;
        let mut labels = vec![];
        for op in plan.actions.values().flatten() {
            match &op.resource {
                SupportedResources::DaemonSet(d) => {
                    annotation = d
                        .metadata
                        .annotations
                        .clone()
                        .unwrap_or_default()
                        .get(&key)
                        .cloned()
                }
                SupportedResources::Pod(p) => labels.push(
                    p.metadata
                        .labels
                        .clone()
                        .unwrap_or_default()
                        .get(&key)
                        .cloned(),
                ),
                _ => {}
            }
        }
        assert!(annotation.is_some());
        assert_eq!(labels, vec![annotation.clone()]);

        let SupportedResources::CronJob(cron) = fixed_up(
            "apiVersion: batch/v1\nkind: CronJob\nmetadata: {name: backup, namespace: web}\nspec:\n  schedule: \"0 * * * *\"\n  jobTemplate:\n    spec:\n      template:\n        spec:\n          containers:\n          - {name: app, image: busybox}\n",
        )
        .remove(0) else {
            unreachable!()
        };
        let plan = DefaultScheduler::plan_cronjob(&state, &cron).unwrap();
        let op = plan.actions.values().flatten().next().unwrap();
        let SupportedResources::CronJob(c) = &op.resource else {
            unreachable!()
        };
        let annotation = c
            .metadata
            .annotations
            .clone()
            .unwrap_or_default()
            .get(&key)
            .cloned();
        let label = c
            .spec
            .as_ref()
            .and_then(|s| s.job_template.spec.as_ref())
            .and_then(|s| s.template.metadata.as_ref())
            .and_then(|m| m.labels.as_ref())
            .and_then(|l| l.get(&key).cloned());
        assert!(annotation.is_some());
        assert_eq!(label, annotation);
    }

    fn planned_pods(plan: ApplyPlan) -> Vec<SupportedResources> {
        plan.actions
            .into_values()
            .flatten()
            .filter(|op| op.operation == OpType::Create)
            .map(|op| op.resource)
            .filter(|r| matches!(r, SupportedResources::Pod(_)))
            .collect()
    }

    #[test]
    fn ingress_rollout_requires_every_node_including_cordoned_and_unknown_nodes() {
        let mut current = test_helpers::objects::node_state("current");
        let mut old = test_helpers::objects::node_state("old");
        let info = old
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap();
        info.features.clear();
        info.cordoned = true;
        let mut offline = test_helpers::objects::node_state("offline");
        offline.host_info = None;
        let state = cluster_of(vec![current.clone(), old, offline]);
        let SupportedResources::DaemonSet(mut ds) =
            fixed_up(include_str!("../manifests/ingress.yaml")).remove(0)
        else {
            panic!()
        };
        let err = DefaultScheduler::plan_daemonset(&state, &ds)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("skate upgrade node old") && err.contains("offline: reconnect"),
            "{err}"
        );
        assert!(!err.contains("upgrade node current"));
        assert!(DefaultScheduler::plan_daemonset(&cluster_of(vec![current.clone()]), &ds).is_ok());
        current
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .features
            .clear();
        let state = cluster_of(vec![current]);
        for image in [
            "ghcr.io/skateco/nginx-ingress:1.0.6",
            LEGACY_INGRESS_IMAGE,
            &LEGACY_INGRESS_IMAGE.replace('@', ":1.0.6@"),
        ] {
            ds.spec
                .as_mut()
                .unwrap()
                .template
                .spec
                .as_mut()
                .unwrap()
                .containers[0]
                .image = Some(image.into());
            assert!(
                DefaultScheduler::plan_daemonset(&state, &ds).is_ok(),
                "{image}"
            );
        }
        assert!(!is_legacy_ingress_image(
            "ghcr.io/skateco/nginx-ingress:1.0.6@sha256:bad"
        ));
    }

    // Pods the scheduler builds carry skate's own additions (skate.io/* and nodeselector/*
    // labels, the io.skate annotation, nodeSelector, `.<namespace>` secret names). The
    // node must admit them.
    #[test]
    fn scheduled_infra_pods_are_admitted_under_default_policy() {
        use crate::admission::{Policy, admit_resource};
        let policy = Policy::embedded_default("/etc/skate/policy.yaml");
        let other = Policy::defaults_only("/etc/skate/policy.yaml");
        let state = ClusterState {
            cluster_name: "test".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![
                test_helpers::objects::node_state("node-1"),
                test_helpers::objects::node_state("node-2"),
            ],
        };
        for yaml in [
            include_str!("../manifests/ingress.yaml"),
            include_str!("../manifests/coredns.yaml"),
        ] {
            for r in fixed_up(yaml) {
                let SupportedResources::DaemonSet(ds) = r else {
                    panic!("expected a daemonset")
                };
                let pods = planned_pods(DefaultScheduler::plan_daemonset(&state, &ds).unwrap());
                assert_eq!(pods.len(), 2);
                for pod in pods {
                    let SupportedResources::Pod(p) = &pod else {
                        unreachable!()
                    };
                    let labels = p.metadata.labels.clone().unwrap_or_default();
                    assert!(labels.contains_key("nodeselector/skate.io/nodename"));
                    admit_resource(&policy, &pod).unwrap();
                    // the skate grant is what admits them
                    assert!(admit_resource(&other, &pod).is_err());
                }
            }
        }
    }

    #[test]
    fn scheduled_deployment_pods_are_admitted_without_grants() {
        use crate::admission::{Policy, admit_resource};
        let policy = Policy::defaults_only("/etc/skate/policy.yaml");
        let state = ClusterState {
            cluster_name: "test".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![test_helpers::objects::node_state("node-1")],
        };
        for r in fixed_up(include_str!("../hack/test-deployment.yaml")) {
            let SupportedResources::Deployment(d) = r else {
                panic!("expected a deployment")
            };
            let pods = planned_pods(DefaultScheduler::plan_deployment(&state, &d).unwrap());
            assert_eq!(pods.len(), 3);
            for pod in pods {
                admit_resource(&policy, &pod).unwrap();
            }
        }
    }

    /// A pod spec, indented by `n` spaces, referencing Secret `db` in every supported way.
    fn secret_refs_spec(n: usize) -> String {
        r#"containers:
- name: app
  image: busybox
  env:
  - name: A
    valueFrom:
      secretKeyRef: {name: db, key: k}
  envFrom:
  - secretRef: {name: db}
initContainers:
- name: init
  image: busybox
  env:
  - name: A
    valueFrom:
      secretKeyRef: {name: db, key: k}
  envFrom:
  - secretRef: {name: db}
volumes:
- name: s
  secret: {secretName: db}
"#
        .lines()
        .map(|l| format!("{}{}\n", " ".repeat(n), l))
        .collect()
    }

    #[test]
    fn scheduled_pod_with_secret_refs_is_admitted_without_grants() {
        use crate::admission::{Policy, admit_resource};
        let policy = Policy::defaults_only("/etc/skate/policy.yaml");
        let state = ClusterState {
            cluster_name: "test".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![test_helpers::objects::node_state("node-1")],
        };
        let yaml = format!(
            "apiVersion: v1\nkind: Pod\nmetadata: {{name: app, namespace: web}}\nspec:\n{}",
            secret_refs_spec(2)
        );
        let r = fixed_up(&yaml).remove(0);
        admit_resource(&policy, &r).unwrap();
        let SupportedResources::Pod(p) = &r else {
            panic!("expected a pod")
        };
        let ops = DefaultScheduler::plan_pod(&state, p).unwrap();
        let pods: Vec<_> = ops
            .into_iter()
            .filter(|op| op.operation == OpType::Create)
            .map(|op| op.resource)
            .collect();
        assert_eq!(pods.len(), 1);
        for pod in pods {
            admit_resource(&policy, &pod).unwrap();
        }
    }

    #[test]
    fn scheduled_deployment_pods_with_secret_refs_are_admitted_without_grants() {
        use crate::admission::{Policy, admit_resource};
        let policy = Policy::defaults_only("/etc/skate/policy.yaml");
        let state = ClusterState {
            cluster_name: "test".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![test_helpers::objects::node_state("node-1")],
        };
        let yaml = format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {{name: app, namespace: web}}\nspec:\n  replicas: 2\n  selector: {{}}\n  template:\n    spec:\n{}",
            secret_refs_spec(6)
        );
        let r = fixed_up(&yaml).remove(0);
        admit_resource(&policy, &r).unwrap();
        let SupportedResources::Deployment(d) = r else {
            panic!("expected a deployment")
        };
        let pods = planned_pods(DefaultScheduler::plan_deployment(&state, &d).unwrap());
        assert_eq!(pods.len(), 2);
        for pod in pods {
            admit_resource(&policy, &pod).unwrap();
        }
    }

    #[test]
    fn clobber_is_logged_as_an_update() {
        assert_eq!(OpType::Clobber.applied(), "updated");
        assert_eq!(OpType::Create.applied(), "created");
    }

    #[test]
    fn redacted_secret_is_never_applied() {
        let secret = Secret {
            metadata: ObjectMeta {
                name: Some("credentials".into()),
                namespace: Some("default".into()),
                labels: Some(BTreeMap::from([
                    (SkateLabels::Name.to_string(), "credentials".into()),
                    (SkateLabels::Namespace.to_string(), "default".into()),
                ])),
                ..Default::default()
            },
            string_data: Some(BTreeMap::from([("token".into(), "secret-value".into())])),
            ..Default::default()
        };
        let redacted = crate::skatelet::system::redact_secret_values(secret, false);
        let state = ClusterState {
            cluster_name: "test".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![],
        };
        let err = DefaultScheduler::plan_secret(&state, &redacted).unwrap_err();
        assert!(err.to_string().contains("redacted"), "{err}");
    }

    #[test]
    fn identical_secret_is_unchanged_with_redacted_node_manifest() {
        let mut secret = Secret {
            metadata: ObjectMeta {
                name: Some("credentials".into()),
                namespace: Some("default".into()),
                labels: Some(BTreeMap::from([
                    (SkateLabels::Name.to_string(), "credentials".into()),
                    (SkateLabels::Namespace.to_string(), "default".into()),
                ])),
                ..Default::default()
            },
            string_data: Some(BTreeMap::from([("token".into(), "secret-value".into())])),
            ..Default::default()
        };
        let hash = hash_k8s_resource(&mut secret);
        let redacted = crate::skatelet::system::redact_secret_values(secret.clone(), false);
        assert_eq!(
            redacted.string_data.as_ref().unwrap()["token"],
            crate::skatelet::system::REDACTED_SECRET_VALUE
        );
        let node = NodeState {
            node_name: "node-1".into(),
            status: crate::state::state::NodeStatus::Healthy,
            message: None,
            host_info: Some(crate::node_client::HostInfo {
                node_name: "node-1".into(),
                system_info: Some(crate::skatelet::SystemInfo {
                    resources: vec![crate::object_list_item::ObjectListItem {
                        resource_type: ResourceType::Secret,
                        name: "credentials.default".into(),
                        manifest_hash: hash,
                        manifest: Some(serde_yaml::to_value(redacted).unwrap()),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };
        let state = ClusterState {
            cluster_name: "test".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![node],
        };

        let identical = DefaultScheduler::plan_secret(&state, &secret).unwrap();
        assert_eq!(
            OpType::Unchanged,
            identical.actions.values().next().unwrap()[0].operation
        );

        let mut changed = secret.clone();
        changed.string_data = Some(BTreeMap::from([("token".into(), "new-value".into())]));
        let changed = DefaultScheduler::plan_secret(&state, &changed).unwrap();
        assert_eq!(
            OpType::Clobber,
            changed.actions.values().next().unwrap()[0].operation
        );
    }

    #[test]
    fn test_plan_deployment_clean_slate_recreate() {
        let ns_name = NamespacedName {
            name: "foo".to_string(),
            namespace: "foo-namespace".to_string(),
        };

        let (_, deployment) = create_deployment_fixtures(&ns_name, 2, 0, "Recreate");

        let node1 = test_helpers::objects::node_state("node-1");
        let node2 = test_helpers::objects::node_state("node-2");

        let state = ClusterState {
            cluster_name: "test".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![node1, node2],
        };

        let result = DefaultScheduler::plan_deployment(&state, &deployment);
        assert!(result.is_ok());

        let result = &result.unwrap();
        assert_eq!(1, result.actions.len());

        let ops = result.actions.get(&ns_name);
        assert!(ops.is_some());

        let ops = ops.unwrap();
        assert_eq!(4, ops.len());

        let deployment_ops = ops
            .iter()
            .filter(|o| matches!(o.resource, SupportedResources::Deployment(_)))
            .collect_vec();
        assert_eq!(2, deployment_ops.len());
        assert!(deployment_ops.iter().all(|o| o.operation == OpType::Create
            && o.node.is_some()
            && !o.node.as_ref().unwrap().node_name.is_empty()));

        let pod_ops = ops
            .iter()
            .filter(|o| matches!(o.resource, SupportedResources::Pod(_)))
            .collect_vec();
        assert_eq!(2, pod_ops.len());
        assert!(
            pod_ops
                .iter()
                .all(|o| o.operation == OpType::Create && o.node.is_none())
        );

        println!(
            "{:?}",
            pod_ops.into_iter().map(|p| p.resource.name()).collect_vec()
        )
    }

    fn create_deployment_fixtures(
        ns_name: &NamespacedName,
        requested_replicas: usize,
        existing_replicas: usize,
        strategy: &str,
    ) -> (Vec<Pod>, Deployment) {
        let container = Container {
            args: Some(vec!["arg1".to_string()]),
            command: Some(vec!["cmd".to_string()]),
            name: "container1".to_string(),
            ..Default::default()
        };

        let mut pods = vec![];

        for i in 0..existing_replicas {
            let pod_name = format!("dpl-{}-{}", ns_name.name, i);

            let mut pod_meta = ObjectMeta {
                labels: Some(BTreeMap::from([
                    (SkateLabels::Deployment.to_string(), ns_name.name.clone()),
                    (SkateLabels::Name.to_string(), pod_name.clone()),
                    (
                        SkateLabels::Namespace.to_string(),
                        ns_name.namespace.clone(),
                    ),
                ])),
                ..Default::default()
            };
            pod_meta.name = Some(format!("{}.{}", pod_name, ns_name.namespace));
            let pod_spec = PodSpec {
                containers: vec![container.clone()],
                ..Default::default()
            };

            pods.push(Pod {
                metadata: pod_meta,
                spec: Some(pod_spec),
                status: None,
            })
        }

        let pod_template = PodTemplateSpec {
            metadata: Default::default(),
            spec: Some(PodSpec {
                containers: vec![],
                ..Default::default()
            }),
        };
        let deployment = Deployment {
            metadata: NamespacedName::new("foo", "foo-namespace").into(),
            spec: Some(DeploymentSpec {
                replicas: Some(requested_replicas as i32),
                template: pod_template.clone(),
                strategy: Some(DeploymentStrategy {
                    rolling_update: None,
                    type_: Some(strategy.to_string()),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        let sup_deployment = SupportedResources::Deployment(deployment);
        let sup_deployment = sup_deployment.fixup();
        assert!(sup_deployment.is_ok());
        let sup_deployment = sup_deployment.unwrap();

        let deployment = match sup_deployment {
            SupportedResources::Deployment(deployment) => deployment,
            _ => panic!("wrong type"),
        };

        (pods, deployment)
    }

    #[test]
    fn test_plan_deployment_recreate() {
        let existing_replicas = 2;
        let requested_replicas = 2;
        let ns_name = NamespacedName {
            name: "foo".to_string(),
            namespace: "foo-namespace".to_string(),
        };

        let (pods, deployment) =
            create_deployment_fixtures(&ns_name, requested_replicas, existing_replicas, "Recreate");

        let node1 = test_helpers::objects::node_state("node-1");
        let node2 = test_helpers::objects::node_state("node-2");

        let mut nodes = [node1, node2];

        for (i, pod) in pods.iter().enumerate().take(existing_replicas) {
            let node_index: usize = (i + 1) % 2; // 0 or 1 alternating
            nodes[node_index] = nodes[node_index].clone().with_pod(pod)
        }

        let state = ClusterState {
            cluster_name: "test".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![nodes[0].clone(), nodes[1].clone()],
        };

        let result = DefaultScheduler::plan_deployment(&state, &deployment);
        if result.is_err() {
            panic!("{}", result.err().unwrap())
        }

        let result = &result.unwrap();
        assert_eq!(1, result.actions.len());

        let ops = result.actions.get(&ns_name);
        assert!(ops.is_some());

        let ops = ops.unwrap();
        assert_eq!(2 + existing_replicas + requested_replicas, ops.len());

        let deployment_ops = ops
            .iter()
            .filter(|o| matches!(o.resource, SupportedResources::Deployment(_)))
            .collect_vec();
        assert_eq!(2, deployment_ops.len());
        assert!(deployment_ops.iter().all(|o| o.operation == OpType::Create
            && o.node.is_some()
            && !o.node.as_ref().unwrap().node_name.is_empty()));

        let pod_ops = ops
            .iter()
            .filter(|o| matches!(o.resource, SupportedResources::Pod(_)))
            .collect_vec();
        assert_eq!(4, pod_ops.len());

        assert_eq!(OpType::Delete, pod_ops[0].operation);
        assert_eq!(OpType::Delete, pod_ops[1].operation);
        assert_eq!(OpType::Create, pod_ops[2].operation);
        assert_eq!(OpType::Create, pod_ops[3].operation);
    }

    #[test]
    fn test_plan_deployment_rolling_update() {
        let existing_replicas = 2;
        let requested_replicas = 2;
        let ns_name = NamespacedName {
            name: "foo".to_string(),
            namespace: "foo-namespace".to_string(),
        };

        let (pods, deployment) = create_deployment_fixtures(
            &ns_name,
            requested_replicas,
            existing_replicas,
            "RollingUpdate",
        );

        let node1 = test_helpers::objects::node_state("node-1");
        let node2 = test_helpers::objects::node_state("node-2");

        let mut nodes = [node1, node2];

        for (i, pod) in pods.iter().enumerate().take(existing_replicas) {
            let node_index: usize = (i + 1) % 2; // 0 or 1 alternating
            nodes[node_index] = nodes[node_index].clone().with_pod(pod)
        }

        let state = ClusterState {
            cluster_name: "test".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![nodes[0].clone(), nodes[1].clone()],
        };

        let result = DefaultScheduler::plan_deployment(&state, &deployment);
        if result.is_err() {
            panic!("{}", result.err().unwrap())
        }

        let result = &result.unwrap();

        assert_eq!(
            1 + max(requested_replicas, existing_replicas),
            result.actions.len()
        );

        let deployment_ops = result
            .actions
            .get(&ns_name)
            .unwrap()
            .iter()
            .filter(|o| matches!(o.resource, SupportedResources::Deployment(_)))
            .collect_vec();

        assert_eq!(2, deployment_ops.len());

        assert!(deployment_ops.iter().all(|o| o.operation == OpType::Create
            && o.node.is_some()
            && !o.node.as_ref().unwrap().node_name.is_empty()));

        for pod in pods.iter().take(existing_replicas) {
            let pod_name = metadata_name(pod);
            let pod_ops = result.actions.get(&pod_name);
            assert!(pod_ops.is_some());

            let pod_ops = pod_ops.unwrap();
            assert_eq!(2, pod_ops.len());

            assert_eq!(OpType::Delete, pod_ops[0].operation);
            assert_eq!(OpType::Create, pod_ops[1].operation);
        }
    }

    #[tokio::test]
    async fn skate_namespace_resources_use_the_admin_path() {
        use crate::test_helpers::ssh_mocks::MockNodeClient;
        let issuer = fixed_up(include_str!("../hack/test-cluster-issuer.yaml"));
        let pod = fixed_up(
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: web\n  namespace: apps\nspec:\n  containers: []\n",
        );
        let client = MockNodeClient::new("n1");
        let session = crate::admin_session::testing::ScriptedPrompt::new(&[]).session();
        let admin = session.cluster("c");
        apply_on_node(&client, admin, &issuer[0], "issuer")
            .await
            .unwrap();
        apply_on_node(&client, admin, &pod[0], "pod").await.unwrap();
        remove_on_node(&client, admin, &issuer[0], "issuer")
            .await
            .unwrap();
        remove_on_node(&client, admin, &pod[0], "pod")
            .await
            .unwrap();
        let calls: Vec<_> = client
            .calls()
            .into_iter()
            .map(|(op, arg)| format!("{} {}", op, arg))
            .collect();
        assert_eq!(
            calls,
            vec![
                "apply_resource_admin issuer",
                "apply_resource pod",
                "remove_resource_by_manifest_admin issuer",
                "remove_resource_by_manifest pod",
            ]
        );
    }

    /// `skate apply` of a skate-namespace resource (a ClusterIssuer) on two nodes: the
    /// scheduler elevates through its admin session, prompting once, and sends the
    /// manifest on stdin after the password line.
    #[tokio::test]
    async fn scheduling_a_skate_namespace_resource_uses_the_admin_session() {
        use crate::admin_session::testing::{ScriptedPrompt, sudo_ok};
        use crate::test_helpers::ssh_mocks::{MockNodeClient, MockTransport};
        let issuer = fixed_up(include_str!("../hack/test-cluster-issuer.yaml"));
        let transports: Vec<_> = (0..2)
            .map(|_| {
                let t = MockTransport::default();
                t.push_events(sudo_ok("")); // password check
                t.push_events(sudo_ok("applied\n"));
                t
            })
            .collect();
        let clients: Vec<MockNodeClient> = transports
            .iter()
            .enumerate()
            .map(|(i, t)| {
                MockNodeClient::new(&format!("node-{}", i + 1)).with_admin_transport(t.clone())
            })
            .collect();
        let conns = NodeClients {
            clients: clients
                .iter()
                .map(|c| Box::new(c.clone()) as Box<dyn NodeClient>)
                .collect(),
        };
        let mut state = ClusterState {
            cluster_name: "c".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![
                test_helpers::objects::node_state("node-1"),
                test_helpers::objects::node_state("node-2"),
            ],
        };
        let prompt = ScriptedPrompt::new(&["pw"]);
        let scheduler = DefaultScheduler::with_admin_session(Arc::new(prompt.session()));

        let result = scheduler
            .schedule(&conns, &mut state, issuer, false)
            .await
            .unwrap();

        assert_eq!(result.placements.len(), 2);
        assert!(result.placements.iter().all(|p| p.error.is_none()));
        assert_eq!(
            prompt.prompts(),
            vec!["sudo password for the admin user on cluster c"]
        );
        for (c, t) in clients.iter().zip(&transports) {
            let ops: Vec<_> = c.calls().into_iter().map(|(op, _)| op).collect();
            assert_eq!(ops, vec!["apply_resource_admin"]);
            let calls = t.calls();
            assert_eq!(calls.len(), 2);
            assert!(calls[1].command.starts_with("sudo -k -S -p '' sh -c '"));
            assert!(calls[1].command.ends_with("\nskatelet apply -'"));
            let stdin = String::from_utf8(calls[1].stdin.clone()).unwrap();
            assert!(stdin.starts_with("pw\nSKATE-PAYLOAD-1\n"), "{stdin}");
            assert!(stdin.contains("kind: ClusterIssuer"));
            assert!(calls.iter().all(|c| !c.command.contains("pw\n")));
        }
    }

    /// Three mock nodes whose applies take 50ms and share one overlap counter.
    fn overlapping_nodes(
        reject_on: Option<&str>,
    ) -> (
        NodeClients,
        ClusterState,
        Vec<test_helpers::ssh_mocks::MockNodeClient>,
        test_helpers::ssh_mocks::ApplyOverlap,
    ) {
        use crate::test_helpers::ssh_mocks::{ApplyOverlap, MockNodeClient};
        let overlap = ApplyOverlap::default();
        let names = ["node-1", "node-2", "node-3"];
        let clients: Vec<_> = names
            .iter()
            .map(|n| {
                let c = MockNodeClient::new(n)
                    .with_apply_overlap(std::time::Duration::from_millis(50), overlap.clone());
                match (reject_on, *n) {
                    (Some(needle), "node-2") => c.rejecting_apply(needle),
                    _ => c,
                }
            })
            .collect();
        let conns = NodeClients {
            clients: clients
                .iter()
                .map(|c| Box::new(c.clone()) as Box<dyn NodeClient>)
                .collect(),
        };
        let state = ClusterState {
            cluster_name: "c".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: names
                .iter()
                .map(|n| {
                    let mut node = test_helpers::objects::node_state(n);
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
        };
        (conns, state, clients, overlap)
    }

    const SERVICE: &str = "apiVersion: v1\nkind: Service\nmetadata: {name: web, namespace: apps}\nspec:\n  selector: {app.kubernetes.io/name: web}\n  ports:\n  - {port: 80}\n";

    #[tokio::test]
    async fn a_service_is_applied_to_all_nodes_at_once() {
        let (conns, mut state, clients, overlap) = overlapping_nodes(None);
        let result = dry_run_scheduler()
            .schedule(&conns, &mut state, fixed_up(SERVICE), false)
            .await
            .unwrap();
        assert_eq!(result.placements.len(), 3);
        assert!(result.placements.iter().all(|p| p.error.is_none()));
        assert_eq!(overlap.max_in_flight(), 3);
        for c in &clients {
            assert_eq!(
                c.calls().into_iter().map(|(op, _)| op).collect::<Vec<_>>(),
                vec!["expect", "apply_resource"],
                "{}",
                c.name
            );
            assert_eq!(c.calls()[0].1, "Absent", "{}", c.name);
        }
    }

    #[tokio::test]
    async fn an_update_expects_the_copy_it_was_planned_against() {
        let (conns, mut state, clients, _) = overlapping_nodes(None);
        let cm = fixed_up(CONFIGMAP).remove(0);
        let changed = fixed_up(&CONFIGMAP.replace("{A: b}", "{A: c}")).remove(0);
        state.nodes = ["node-1", "node-2", "node-3"]
            .iter()
            .map(|n| node_with_configmap_at(n, &cm, 3))
            .collect();
        let hash = state.nodes[0]
            .host_info
            .as_ref()
            .unwrap()
            .system_info
            .as_ref()
            .unwrap()
            .resources[0]
            .manifest_hash
            .clone();
        dry_run_scheduler()
            .schedule(&conns, &mut state, vec![changed], false)
            .await
            .unwrap();
        for c in &clients {
            let expect: Vec<_> = c
                .calls()
                .into_iter()
                .filter(|(op, _)| op == "expect")
                .map(|(_, e)| e)
                .collect();
            assert_eq!(
                expect,
                vec![format!("Copy {{ generation: 3, hash: {:?} }}", hash)],
                "{}",
                c.name
            );
        }
    }

    fn op_on(op: OpType, resource: &SupportedResources, node: &str) -> ScheduledOperation {
        ScheduledOperation::new(op, resource.clone()).node(test_helpers::objects::node_state(node))
    }

    fn key_of(resource: &SupportedResources) -> (String, String, String) {
        let name = resource.name();
        (resource.to_string(), name.namespace, name.name)
    }

    #[test]
    fn only_the_first_write_to_an_object_on_a_node_expects_a_copy() {
        use crate::skatelet::protocol::Expected;
        let state = cluster_of(vec![test_helpers::objects::node_state("node-1")]);
        let cm = fixed_up(CONFIGMAP).remove(0);
        let mut touched = HashSet::new();
        let fetched = [ResourceType::ConfigMap];
        let first = DefaultScheduler::expected_copy(
            &state,
            &op_on(OpType::Create, &cm, "node-1"),
            &fetched,
            &key_of(&cm),
            &mut touched,
        );
        assert_eq!(first, Some(Expected::Absent {}));
        let again = DefaultScheduler::expected_copy(
            &state,
            &op_on(OpType::Clobber, &cm, "node-1"),
            &fetched,
            &key_of(&cm),
            &mut touched,
        );
        assert_eq!(again, None);
        let other = DefaultScheduler::expected_copy(
            &state,
            &op_on(OpType::Create, &cm, "node-2"),
            &fetched,
            &key_of(&cm),
            &mut touched,
        );
        assert_eq!(other, Some(Expected::Absent {}));
    }

    #[test]
    fn a_create_after_a_delete_expects_nothing() {
        let state = cluster_of(vec![test_helpers::objects::node_state("node-1")]);
        let cm = fixed_up(CONFIGMAP).remove(0);
        let mut touched = HashSet::new();
        let fetched = [ResourceType::ConfigMap];
        for op in [OpType::Delete, OpType::Create] {
            assert_eq!(
                DefaultScheduler::expected_copy(
                    &state,
                    &op_on(op, &cm, "node-1"),
                    &fetched,
                    &key_of(&cm),
                    &mut touched,
                ),
                None
            );
        }
    }

    #[test]
    fn a_kind_that_was_not_fetched_expects_nothing() {
        let state = cluster_of(vec![test_helpers::objects::node_state("node-1")]);
        let cm = fixed_up(CONFIGMAP).remove(0);
        assert_eq!(
            DefaultScheduler::expected_copy(
                &state,
                &op_on(OpType::Create, &cm, "node-1"),
                &[ResourceType::Deployment],
                &key_of(&cm),
                &mut HashSet::new(),
            ),
            None
        );
    }

    #[tokio::test]
    async fn nothing_runs_after_the_lease_is_lost() {
        let (conns, mut state, clients, _) = overlapping_nodes(None);
        let result = dry_run_scheduler()
            .watching(Some(crate::write_lease::LeaseWatch::lost_on("node-2")))
            .schedule(&conns, &mut state, fixed_up(SERVICE), false)
            .await
            .unwrap();
        assert_eq!(result.placements.len(), 3);
        for p in &result.placements {
            let err = p.error.as_deref().unwrap_or_default();
            assert!(
                err.contains("lost the cluster write lease on node-2"),
                "{err}"
            );
        }
        for c in &clients {
            assert!(c.calls().is_empty(), "{}: {:?}", c.name, c.calls());
        }
    }

    #[tokio::test]
    async fn a_failed_node_is_reported_and_the_others_are_kept() {
        let (conns, mut state, _clients, _) = overlapping_nodes(Some("kind: Service"));
        let result = dry_run_scheduler()
            .schedule(&conns, &mut state, fixed_up(SERVICE), false)
            .await
            .unwrap();
        let failed: Vec<_> = result
            .placements
            .iter()
            .filter(|p| p.error.is_some())
            .map(|p| p.node.as_ref().unwrap().node_name.as_str())
            .collect();
        assert_eq!(failed, ["node-2"]);
        assert_eq!(result.placements.len(), 3);
    }

    /// Three mock nodes whose applies and removes take 50ms and are recorded in one
    /// `CallTimes`; node-2 rejects applies containing `reject_on`.
    fn timed_nodes(
        reject_on: Option<&str>,
    ) -> (
        NodeClients,
        ClusterState,
        test_helpers::ssh_mocks::CallTimes,
    ) {
        use crate::test_helpers::ssh_mocks::CallTimes;
        let times = CallTimes::default();
        let (_, state, clients, _) = overlapping_nodes(None);
        let conns = NodeClients {
            clients: clients
                .into_iter()
                .map(|c| {
                    let name = c.name.clone();
                    let c = test_helpers::ssh_mocks::MockNodeClient::new(&name)
                        .with_call_times(std::time::Duration::from_millis(50), times.clone());
                    let c = match (reject_on, name.as_str()) {
                        (Some(needle), "node-2") => c.rejecting_apply(needle),
                        _ => c,
                    };
                    Box::new(c) as Box<dyn NodeClient>
                })
                .collect(),
        };
        (conns, state, times)
    }

    /// `n` single-pod Deployments `app-01`.., the one named `pinned` pinned to node-2.
    fn single_pod_deployments(n: usize, pinned: Option<&str>) -> Vec<SupportedResources> {
        let yaml = (1..=n)
            .map(|i| {
                let name = format!("app-{:02}", i);
                let node_name = match pinned {
                    Some(p) if p == name => "      nodeName: node-2\n",
                    _ => "",
                };
                format!(
                    "apiVersion: apps/v1\nkind: Deployment\nmetadata: {{name: {name}, namespace: apps}}\nspec:\n  replicas: 1\n  selector: {{matchLabels: {{app.kubernetes.io/name: {name}}}}}\n  template:\n    metadata: {{labels: {{app.kubernetes.io/name: {name}}}}}\n    spec:\n{node_name}      containers: [{{name: c, image: busybox}}]\n"
                )
            })
            .join("---\n");
        fixed_up(&yaml)
    }

    #[tokio::test]
    async fn nodes_run_concurrently_and_at_most_4_per_node() {
        let (conns, mut state, times) = timed_nodes(None);
        let result = dry_run_scheduler()
            .schedule(&conns, &mut state, single_pod_deployments(36, None), false)
            .await
            .unwrap();
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        assert!(times.max_in_flight() > 3, "{}", times.max_in_flight());
        for node in ["node-1", "node-2", "node-3"] {
            assert!(times.max_on_node(node) <= NODE_CONCURRENCY, "{node}");
        }
    }

    #[tokio::test]
    async fn a_secret_reaches_every_node_before_any_pod() {
        let (conns, mut state, times) = timed_nodes(None);
        let mut objects = single_pod_deployments(6, None);
        objects.extend(fixed_up(
            "apiVersion: v1\nkind: Secret\nmetadata: {name: creds, namespace: apps}\nstringData: {password: one}\n",
        ));
        let result = dry_run_scheduler()
            .schedule(&conns, &mut state, objects, false)
            .await
            .unwrap();
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        let calls = times.calls();
        let secrets: Vec<_> = calls
            .iter()
            .filter(|c| c.manifest.contains("kind: Secret"))
            .collect();
        let pods: Vec<_> = calls
            .iter()
            .filter(|c| c.manifest.contains("kind: Pod"))
            .collect();
        assert_eq!(secrets.len(), 3);
        assert_eq!(pods.len(), 6);
        let last_secret = secrets.iter().map(|c| c.end).max().unwrap();
        let first_pod = pods.iter().map(|c| c.start).min().unwrap();
        assert!(last_secret <= first_pod);
    }

    #[tokio::test]
    async fn ops_on_one_object_stay_ordered_across_nodes() {
        let (conns, mut state, times) = timed_nodes(None);
        let pod = fixed_up(
            "apiVersion: v1\nkind: Pod\nmetadata: {name: x, namespace: apps}\nspec:\n  containers: [{name: c, image: busybox}]\n",
        )
        .remove(0);
        let node = |n: &str| state.nodes.iter().find(|s| s.node_name == n).cloned();
        let name = pod.name();
        let planned = |seq: usize, op: OpType, n: &str| PlannedOp {
            op: ScheduledOperation::new(op, pod.clone()).node(node(n).unwrap()),
            stage: pod.apply_rank(),
            key: (pod.to_string(), name.namespace.clone(), name.name.clone()),
            seq,
            group: None,
            home_records: vec![],
            expect: None,
            gate: None,
        };
        let plan = vec![
            planned(0, OpType::Delete, "node-1"),
            planned(1, OpType::Create, "node-2"),
        ];

        let result = dry_run_scheduler()
            .execute_plan(&conns, &mut state, plan)
            .await;

        assert!(result.iter().all(|o| o.error.is_none()), "{:?}", result);
        assert_eq!(
            result
                .iter()
                .map(|o| o.operation.clone())
                .collect::<Vec<_>>(),
            [OpType::Delete, OpType::Create]
        );
        let calls = times.calls();
        let delete = calls.iter().find(|c| c.node == "node-1").unwrap();
        let create = calls.iter().find(|c| c.node == "node-2").unwrap();
        assert_eq!(delete.op, "remove_resource_by_manifest");
        assert_eq!(create.op, "apply_resource");
        assert!(delete.end <= create.start);
    }

    /// Replaces a 2-replica Deployment with `strategy`, its old pods on node-1 (whose
    /// calls take 50ms) and node-2 (150ms), and returns the timed pod deletes and creates.
    async fn replace_two_replicas(
        strategy: &str,
    ) -> (
        Vec<test_helpers::ssh_mocks::TimedCall>,
        Vec<test_helpers::ssh_mocks::TimedCall>,
    ) {
        use crate::test_helpers::ssh_mocks::{CallTimes, MockNodeClient};
        let times = CallTimes::default();
        let ns_name = NamespacedName::new("foo", "foo-namespace");
        let (pods, deployment) = create_deployment_fixtures(&ns_name, 2, 2, strategy);
        let (_, mut state, _, _) = overlapping_nodes(None);
        state.nodes[0] = state.nodes[0].clone().with_pod(&pods[0]);
        state.nodes[1] = state.nodes[1].clone().with_pod(&pods[1]);
        let conns = NodeClients {
            clients: [("node-1", 50), ("node-2", 150), ("node-3", 50)]
                .into_iter()
                .map(|(n, ms)| {
                    Box::new(
                        MockNodeClient::new(n)
                            .with_call_times(std::time::Duration::from_millis(ms), times.clone()),
                    ) as Box<dyn NodeClient>
                })
                .collect(),
        };

        let result = dry_run_scheduler()
            .schedule(
                &conns,
                &mut state,
                vec![SupportedResources::Deployment(deployment)],
                false,
            )
            .await
            .unwrap();

        assert!(result.failures().is_empty(), "{:?}", result.failures());
        let calls = times.calls();
        let deletes: Vec<_> = calls
            .iter()
            .filter(|c| c.op == "remove_resource_by_manifest")
            .cloned()
            .collect();
        let creates: Vec<_> = calls
            .iter()
            .filter(|c| c.op == "apply_resource" && c.manifest.contains("kind: Pod"))
            .cloned()
            .collect();
        assert_eq!(deletes.len(), 2, "{:?}", calls);
        assert_eq!(creates.len(), 2, "{:?}", calls);
        (deletes, creates)
    }

    #[tokio::test]
    async fn recreate_removes_every_old_pod_before_starting_new_ones() {
        let (deletes, creates) = replace_two_replicas("Recreate").await;
        let last_delete = deletes.iter().map(|c| c.end).max().unwrap();
        let first_create = creates.iter().map(|c| c.start).min().unwrap();
        assert!(last_delete <= first_create);
    }

    #[tokio::test]
    async fn rolling_update_starts_a_replica_once_its_old_pod_is_gone() {
        let (deletes, creates) = replace_two_replicas("RollingUpdate").await;
        let last_delete = deletes.iter().map(|c| c.end).max().unwrap();
        let first_create = creates.iter().map(|c| c.start).min().unwrap();
        assert!(first_create < last_delete);
    }

    #[tokio::test]
    async fn a_failed_pod_is_reported_and_the_rest_apply() {
        let (conns, mut state, _times) = timed_nodes(Some("app-07"));
        let result = dry_run_scheduler()
            .schedule(
                &conns,
                &mut state,
                single_pod_deployments(12, Some("app-07")),
                false,
            )
            .await
            .unwrap();
        let pods: Vec<_> = result
            .placements
            .iter()
            .filter(|p| matches!(p.resource, SupportedResources::Pod(_)))
            .collect();
        assert_eq!(pods.len(), 12);
        let failed: Vec<_> = pods.iter().filter(|p| p.error.is_some()).collect();
        assert_eq!(failed.len(), 1, "{:?}", failed);
        assert!(failed[0].resource.name().name.contains("app-07"));
        assert_eq!(failed[0].node.as_ref().unwrap().node_name, "node-2");
        assert!(result.check().is_err());
    }

    #[tokio::test]
    async fn admin_ops_run_one_at_a_time() {
        use crate::admin_session::testing::{ScriptedPrompt, sudo_ok};
        use crate::test_helpers::ssh_mocks::{CallTimes, MockNodeClient, MockTransport};
        let times = CallTimes::default();
        let (_, mut state, _, _) = overlapping_nodes(None);
        let transports: Vec<_> = (0..3)
            .map(|_| {
                let t = MockTransport::default();
                t.push_events(sudo_ok("")); // password check
                t.push_events(sudo_ok("applied\n"));
                t.push_events(sudo_ok("applied\n"));
                t
            })
            .collect();
        let conns = NodeClients {
            clients: transports
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    Box::new(
                        MockNodeClient::new(&format!("node-{}", i + 1))
                            .with_admin_transport(t.clone())
                            .with_call_times(std::time::Duration::from_millis(50), times.clone()),
                    ) as Box<dyn NodeClient>
                })
                .collect(),
        };
        let mut objects = fixed_up(include_str!("../hack/test-cluster-issuer.yaml"));
        objects.extend(fixed_up(
            "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: dns, namespace: skate}\ndata: {k: v}\n",
        ));
        let prompt = ScriptedPrompt::new(&["pw"]);
        let scheduler = DefaultScheduler::with_admin_session(Arc::new(prompt.session()));

        let result = scheduler
            .schedule(&conns, &mut state, objects, false)
            .await
            .unwrap();

        assert!(result.failures().is_empty(), "{:?}", result.failures());
        assert_eq!(result.placements.len(), 6);
        assert_eq!(times.calls().len(), 6);
        assert_eq!(times.max_admin(), 1);
        assert_eq!(
            prompt.prompts(),
            vec!["sudo password for the admin user on cluster c"]
        );
    }

    #[tokio::test]
    async fn planning_calls_no_node_and_orders_stages() {
        let (conns, mut state, clients, _) = overlapping_nodes(None);
        // the Deployment comes first: planning still puts the Secret before its pods
        let objects = fixed_up(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: web, namespace: apps}\nspec:\n  replicas: 2\n  selector: {matchLabels: {app.kubernetes.io/name: web}}\n  template:\n    metadata: {labels: {app.kubernetes.io/name: web}}\n    spec:\n      containers: [{name: c, image: busybox}]\n---\napiVersion: v1\nkind: Secret\nmetadata: {name: creds, namespace: apps}\nstringData: {password: one}\n",
        );
        let secret_rank = objects[1].apply_rank();
        let deployment_rank = objects[0].apply_rank();
        assert!(secret_rank < deployment_rank);

        let (ops, failed) = dry_run_scheduler()
            .plan_all(&conns, &mut state, objects)
            .await;

        assert!(failed.is_empty(), "{:?}", failed);
        for c in &clients {
            assert!(c.calls().is_empty(), "{} was called", c.name);
        }
        let secrets: Vec<_> = ops
            .iter()
            .filter(|p| matches!(p.op.resource, SupportedResources::Secret(_)))
            .collect();
        let pods: Vec<_> = ops
            .iter()
            .filter(|p| matches!(p.op.resource, SupportedResources::Pod(_)))
            .collect();
        assert_eq!(secrets.len(), 3, "one Secret op per node");
        assert_eq!(pods.len(), 2, "one op per replica");
        assert!(secrets.iter().all(|p| p.stage == secret_rank));
        assert!(pods.iter().all(|p| p.stage == deployment_rank));
        assert!(pods.iter().all(|p| p.op.node.is_some()));
        assert!(
            secrets.iter().map(|p| p.seq).max() < pods.iter().map(|p| p.seq).min(),
            "Secret ops come before the pods"
        );
        assert_eq!(
            secrets[0].key,
            (
                "Secret".to_string(),
                "apps".to_string(),
                "creds".to_string()
            )
        );
        assert!(ops.windows(2).all(|w| w[0].seq < w[1].seq));
    }

    #[tokio::test]
    async fn an_object_that_cant_be_planned_runs_none_of_its_ops() {
        let (conns, mut state, clients, _) = overlapping_nodes(None);
        let objects = fixed_up(
            "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: a, namespace: apps}\ndata: {k: v}\n---\napiVersion: v1\nkind: Pod\nmetadata: {name: huge, namespace: apps}\nspec:\n  containers:\n  - name: c\n    image: busybox\n    resources: {requests: {cpu: \"1000\"}}\n---\napiVersion: v1\nkind: ConfigMap\nmetadata: {name: b, namespace: apps}\ndata: {k: v}\n",
        );

        let (ops, failed) = dry_run_scheduler()
            .plan_all(&conns, &mut state, objects)
            .await;

        assert_eq!(failed.len(), 1, "{:?}", failed);
        assert!(matches!(failed[0].resource, SupportedResources::Pod(_)));
        assert_eq!(failed[0].operation, OpType::Info);
        assert!(failed[0].error.is_some());
        assert!(
            !ops.iter()
                .any(|p| matches!(p.op.resource, SupportedResources::Pod(_))),
            "no op of the failed pod is planned"
        );
        let configmaps: BTreeSet<_> = ops
            .iter()
            .filter(|p| matches!(p.op.resource, SupportedResources::ConfigMap(_)))
            .map(|p| p.key.2.clone())
            .collect();
        assert_eq!(
            configmaps,
            BTreeSet::from(["a".to_string(), "b".to_string()])
        );
        for c in &clients {
            assert!(c.calls().is_empty(), "{} was called", c.name);
        }
    }

    #[tokio::test]
    async fn a_failed_object_leaves_no_trace_in_the_planned_state() {
        let conns = NodeClients { clients: vec![] };
        let nodes = ["node-1", "node-2", "node-3"];
        let mut state = pvc_state(&nodes);
        // "huge" records the implicit PVC "data" in state, then finds no node
        let objects = fixed_up(
            "apiVersion: v1\nkind: Pod\nmetadata: {name: huge, namespace: apps}\nspec:\n  containers:\n  - name: c\n    image: busybox\n    resources: {requests: {cpu: \"1000\"}}\n  volumes:\n  - {name: data, persistentVolumeClaim: {claimName: data}}\n---\napiVersion: v1\nkind: Pod\nmetadata: {name: small, namespace: apps}\nspec:\n  containers:\n  - {name: c, image: busybox}\n  volumes:\n  - {name: data, persistentVolumeClaim: {claimName: data}}\n",
        );
        let alone = {
            let mut state = pvc_state(&nodes);
            let (ops, _) = dry_run_scheduler()
                .plan_all(&conns, &mut state, objects[1..].to_vec())
                .await;
            ops
        };

        let (ops, failed) = dry_run_scheduler()
            .plan_all(&conns, &mut state, objects)
            .await;

        assert_eq!(failed.len(), 1, "{:?}", failed);
        let summary = |ops: &[PlannedOp]| {
            ops.iter()
                .map(|p| {
                    (
                        p.key.clone(),
                        p.op.operation.clone(),
                        // ties between equal nodes are broken at random: pods only
                        // need a node
                        match p.op.resource {
                            SupportedResources::Pod(_) => p.op.node.as_ref().map(|_| "any".into()),
                            _ => p.op.node.as_ref().map(|n| n.node_name.clone()),
                        },
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(summary(&ops), summary(&alone));
        assert!(
            ops.iter()
                .any(|p| matches!(p.op.resource, SupportedResources::PersistentVolumeClaim(_))),
            "the PVC is still planned for the pod that fits"
        );
    }

    #[test]
    fn planned_pods_record_their_requests_and_read_back_counting_them() {
        let mut state = ClusterState {
            cluster_name: "c".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![test_helpers::objects::node_state("node-1")],
        };
        let deployment = fixed_up(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: web, namespace: apps}\nspec:\n  replicas: 1\n  selector: {matchLabels: {app.kubernetes.io/name: web}}\n  template:\n    metadata: {labels: {app.kubernetes.io/name: web}}\n    spec:\n      containers:\n      - name: c\n        image: busybox\n        resources: {requests: {cpu: 5m, memory: 8Mi}}\n",
        );
        let SupportedResources::Deployment(d) = &deployment[0] else {
            unreachable!()
        };
        let pods = planned_pods(DefaultScheduler::plan_deployment(&state, d).unwrap());
        let SupportedResources::Pod(pod) = &pods[0] else {
            unreachable!()
        };
        let labels = pod.metadata.labels.clone().unwrap();
        assert_eq!(labels["requests/cpu-millis"], "5");
        assert_eq!(labels["requests/memory-bytes"], "8388608");

        // the pod as a refresh reads it back from podman: the labels are gone from
        // its manifest, but the node counts its requests, not the 100m default
        let running = crate::skatelet::system::podman::PodmanPodInfo::from(pod.clone());
        let read_back: Pod = (&running).into();
        assert!(
            !read_back
                .metadata
                .labels
                .unwrap()
                .keys()
                .any(|k| k.starts_with("requests/"))
        );
        state.nodes[0]
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .pods = Some(vec![running]);
        assert_eq!(
            crate::spec::node_helpers::get_node_requests(&state.nodes[0], Some((100, 1))).unwrap(),
            (5, 8388608)
        );
    }

    #[tokio::test]
    async fn placements_of_every_object_are_kept_in_apply_order() {
        let mut state = ClusterState {
            cluster_name: "c".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![
                test_helpers::objects::node_state("node-1"),
                test_helpers::objects::node_state("node-2"),
            ],
        };
        let mut objects = vec![];
        for i in 0..3 {
            objects.extend(fixed_up(&format!(
                "apiVersion: v1\nkind: ConfigMap\nmetadata: {{name: c{i}, namespace: apps}}\ndata: {{k: v}}\n"
            )));
        }
        // one that fails to schedule: no node has the capacity
        objects.extend(fixed_up(
            "apiVersion: v1\nkind: Pod\nmetadata: {name: big, namespace: apps}\nspec:\n  containers:\n  - name: c\n    image: busybox\n    resources: {requests: {cpu: \"1000\"}}\n",
        ));
        let result = dry_run_scheduler()
            .schedule(&NodeClients { clients: vec![] }, &mut state, objects, true)
            .await
            .unwrap();
        let names: Vec<_> = result
            .placements
            .iter()
            .map(|p| (p.resource.name().name, p.error.is_some()))
            .collect();
        assert_eq!(
            names,
            [
                ("c0".to_string(), false),
                ("c0".to_string(), false),
                ("c1".to_string(), false),
                ("c1".to_string(), false),
                ("c2".to_string(), false),
                ("c2".to_string(), false),
                ("big".to_string(), true),
            ]
        );
    }

    // --- persistent volumes (openspec add-local-storage-class) ---------------------

    const BASE: u64 = 102_400_000;

    fn pvc_state(nodes: &[&str]) -> ClusterState {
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
                    let mut node = test_helpers::objects::node_state(n);
                    // so pods created by a dry run are seen by the next plan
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

    /// Cordons `node` as a refresh would report it: flagged, and so unhealthy.
    fn cordon(state: &mut ClusterState, node: &str) {
        let n = state
            .nodes
            .iter_mut()
            .find(|n| n.node_name == node)
            .unwrap();
        n.status = NodeStatus::Unhealthy;
        n.message = Some("Node is cordoned".into());
        n.host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .cordoned = true;
    }

    /// A PVC record as nodes report it.
    fn pvc_record_item(
        name: &str,
        ns: &str,
        base: u64,
        home: Option<&str>,
    ) -> crate::object_list_item::ObjectListItem {
        owned_record_item(name, ns, base, home, None)
    }

    fn owned_record_item(
        name: &str,
        ns: &str,
        base: u64,
        home: Option<&str>,
        owner: Option<&str>,
    ) -> crate::object_list_item::ObjectListItem {
        let mut r = fixed_up(&format!(
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {{name: {name}, namespace: {ns}}}\nspec: {{storageClassName: skate-local}}\n"
        ))
        .remove(0);
        let SupportedResources::PersistentVolumeClaim(p) = &mut r else {
            unreachable!()
        };
        set_annotation(p, UID_BASE_ANNOTATION, base.to_string());
        if let Some(h) = home {
            set_annotation(p, HOME_NODE_ANNOTATION, h.to_string());
        }
        if let Some(o) = owner {
            set_annotation(p, UID_OWNER_ANNOTATION, o.to_string());
        }
        p.metadata.generation = Some(1);
        hash_k8s_resource(p);
        crate::object_list_item::ObjectListItem::try_from(&r).unwrap()
    }

    fn with_record(
        state: &mut ClusterState,
        node: &str,
        item: crate::object_list_item::ObjectListItem,
    ) {
        let n = state
            .nodes
            .iter_mut()
            .find(|n| n.node_name == node)
            .unwrap();
        n.host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources
            .push(item);
    }

    fn records(state: &ClusterState, node: &str) -> Vec<PersistentVolumeClaim> {
        state
            .nodes
            .iter()
            .find(|n| n.node_name == node)
            .unwrap()
            .system_info()
            .unwrap()
            .resources
            .iter()
            .filter(|r| r.resource_type == ResourceType::PersistentVolumeClaim)
            .map(|r| serde_yaml::from_value(r.manifest.clone().unwrap()).unwrap())
            .collect()
    }

    fn dry_run_scheduler() -> DefaultScheduler {
        let session = crate::admin_session::testing::ScriptedPrompt::new(&[]).session();
        DefaultScheduler::with_admin_session(Arc::new(session))
    }

    fn uncordon(state: &mut ClusterState, node: &str) {
        let n = state
            .nodes
            .iter_mut()
            .find(|n| n.node_name == node)
            .unwrap();
        n.status = NodeStatus::Healthy;
        n.message = None;
        n.host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .cordoned = false;
    }

    /// (operation, pod, node) of each pod operation that changes something.
    fn pod_changes(result: &ScheduleResult) -> Vec<(OpType, String, String)> {
        result
            .placements
            .iter()
            .filter(|op| matches!(op.resource, SupportedResources::Pod(_)))
            .filter(|op| op.operation != OpType::Unchanged)
            .map(|op| {
                (
                    op.operation.clone(),
                    op.resource.name().name,
                    op.node
                        .as_ref()
                        .map(|n| n.node_name.clone())
                        .unwrap_or_default(),
                )
            })
            .sorted_by_key(|(op, pod, node)| (format!("{op:?}"), pod.clone(), node.clone()))
            .collect()
    }

    #[tokio::test]
    async fn rebalance_spreads_replicas_left_on_one_node() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: api, namespace: web}\nspec:\n  replicas: 4\n  strategy: {type: RollingUpdate}\n  selector: {}\n  template:\n    spec:\n      containers:\n      - {name: app, image: busybox}\n";
        let mut state = pvc_state(&["node-1", "node-2"]);
        cordon(&mut state, "node-2");
        let first = dry_apply(&mut state, yaml).await;
        assert!(first.failures().is_empty(), "{:?}", first.failures());
        uncordon(&mut state, "node-2");
        mark_running(&mut state);
        let conns = NodeClients { clients: vec![] };

        // without --rebalance, the replicas stay where they are
        let mut plain = state.clone();
        let kept = dry_run_scheduler()
            .schedule(&conns, &mut plain, fixed_up(yaml), true)
            .await
            .unwrap();
        assert_eq!(pod_changes(&kept), vec![]);

        let moved = dry_run_scheduler()
            .rebalancing(true)
            .schedule(&conns, &mut state, fixed_up(yaml), true)
            .await
            .unwrap();
        assert_eq!(
            pod_changes(&moved),
            vec![
                (
                    OpType::Create,
                    "dpl-api-2".to_string(),
                    "node-2".to_string()
                ),
                (
                    OpType::Create,
                    "dpl-api-3".to_string(),
                    "node-2".to_string()
                ),
                (
                    OpType::Delete,
                    "dpl-api-2".to_string(),
                    "node-1".to_string()
                ),
                (
                    OpType::Delete,
                    "dpl-api-3".to_string(),
                    "node-1".to_string()
                ),
            ]
        );
        // once spread, it's left alone
        mark_running(&mut state);
        let again = dry_run_scheduler()
            .rebalancing(true)
            .schedule(&conns, &mut state, fixed_up(yaml), true)
            .await
            .unwrap();
        assert_eq!(pod_changes(&again), vec![]);
    }

    #[tokio::test]
    async fn rebalance_leaves_replicas_with_their_volumes() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: db, namespace: web}\nspec:\n  replicas: 2\n  strategy: {type: RollingUpdate}\n  selector: {}\n  template:\n    spec:\n      containers:\n      - {name: app, image: busybox}\n      volumes:\n      - {name: data, persistentVolumeClaim: {claimName: data}}\n";
        let mut state = pvc_state(&["node-1", "node-2"]);
        cordon(&mut state, "node-2");
        let first = dry_apply(&mut state, yaml).await;
        assert!(first.failures().is_empty(), "{:?}", first.failures());
        uncordon(&mut state, "node-2");
        mark_running(&mut state);
        let again = dry_run_scheduler()
            .rebalancing(true)
            .schedule(
                &NodeClients { clients: vec![] },
                &mut state,
                fixed_up(yaml),
                true,
            )
            .await
            .unwrap();
        assert_eq!(pod_changes(&again), vec![]);
    }

    /// Pods a dry run created are `Created`; a node would report them running.
    fn mark_running(state: &mut ClusterState) {
        for n in state.nodes.iter_mut() {
            for p in n
                .host_info
                .as_mut()
                .and_then(|h| h.system_info.as_mut())
                .and_then(|s| s.pods.as_mut())
                .into_iter()
                .flatten()
            {
                p.status = PodmanPodStatus::Running;
            }
        }
    }

    async fn dry_apply(state: &mut ClusterState, yaml: &str) -> ScheduleResult {
        let conns = NodeClients { clients: vec![] };
        dry_run_scheduler()
            .schedule(&conns, state, fixed_up(yaml), true)
            .await
            .unwrap()
    }

    /// Replans every stored record of `kinds` as reschedule does, in a dry run.
    async fn replan_records(state: &mut ClusterState, kinds: &[ResourceType]) -> ScheduleResult {
        let objects: Vec<_> = state
            .catalogue(None, kinds, None, None)
            .into_iter()
            .map(|c| SupportedResources::from_record(c.object).unwrap())
            .collect();
        for kind in kinds {
            assert!(
                objects
                    .iter()
                    .any(|o| Into::<ResourceType>::into(o) == *kind),
                "no {kind} record"
            );
        }
        dry_run_scheduler()
            .schedule(&NodeClients { clients: vec![] }, state, objects, true)
            .await
            .unwrap()
    }

    /// The operations of `result` that change something.
    fn changes(result: &ScheduleResult) -> Vec<String> {
        result
            .placements
            .iter()
            .filter(|op| {
                // a silent create rewrites a workload's record on each node, every apply
                (!matches!(op.operation, OpType::Unchanged | OpType::Info) && !op.silent)
                    || op.error.is_some()
            })
            .map(|op| format!("{:?} {}", op.operation, op.resource.name()))
            .collect()
    }

    #[tokio::test]
    async fn replanned_records_are_unchanged() {
        let mut state = pvc_state(&["node-1", "node-2"]);
        let yaml = format!(
            "{SERVICE}---\n{}",
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: api, namespace: apps}\nspec:\n  replicas: 2\n  selector: {}\n  template:\n    spec:\n      containers:\n      - name: app\n        image: busybox\n        env:\n        - name: PW\n          valueFrom: {secretKeyRef: {name: db, key: pw}}\n"
        );
        let yaml = format!(
            "{yaml}---\n{}",
            "apiVersion: v1\nkind: Pod\nmetadata: {name: tool, namespace: apps}\nspec:\n  nodeSelector: {skate.io/nodename: node-1}\n  containers:\n  - name: app\n    image: busybox\n    resources: {requests: {cpu: 100m, memory: 64Mi}}\n"
        );
        let first = dry_apply(&mut state, &yaml).await;
        assert!(first.failures().is_empty(), "{:?}", first.failures());
        // a dry run leaves Deployment and Pod records to the nodes: store what they're sent
        for op in &first.placements {
            let stored = match &op.resource {
                SupportedResources::Deployment(_) => true,
                SupportedResources::Pod(_) => op.resource.name().name == "tool",
                _ => false,
            };
            if !stored || op.operation != OpType::Create {
                continue;
            }
            // the node hashes what it stores, if the scheduler didn't
            let mut r = op.resource.clone();
            if let SupportedResources::Deployment(d) = &mut r {
                hash_k8s_resource(d);
            }
            let mut item = crate::object_list_item::ObjectListItem::try_from(&r).unwrap();
            item.manifest = Some(crate::api::manifest::to_manifest(&r).unwrap());
            let node = op.node.as_ref().map(|n| n.node_name.clone());
            for n in state
                .nodes
                .iter()
                .map(|n| n.node_name.clone())
                .collect::<Vec<_>>()
            {
                if node.is_none() || node.as_deref() == Some(n.as_str()) {
                    with_record(&mut state, &n, item.clone());
                }
            }
        }
        // each node gives the Service a cluster IP, which its record keeps; pods run
        for n in state.nodes.iter_mut() {
            let si = n.host_info.as_mut().unwrap().system_info.as_mut().unwrap();
            for p in si.pods.iter_mut().flatten() {
                p.status = PodmanPodStatus::Running;
            }
            for r in si.resources.iter_mut() {
                if r.resource_type == ResourceType::Service
                    && let Some(m) = r.manifest.as_mut()
                {
                    m["spec"]["clusterIP"] = serde_yaml::Value::from("10.1.2.3");
                }
            }
        }
        let again = replan_records(
            &mut state,
            &[
                ResourceType::Service,
                ResourceType::Deployment,
                ResourceType::Pod,
            ],
        )
        .await;
        assert_eq!(changes(&again), Vec::<String>::new());
    }

    /// The node ports in each planned Service, by node.
    fn planned_node_ports(result: &ScheduleResult) -> Vec<(String, Vec<i32>)> {
        result
            .placements
            .iter()
            .filter_map(|op| match (&op.resource, &op.node) {
                (SupportedResources::Service(s), Some(n)) if op.operation == OpType::Create => {
                    Some((n.node_name.clone(), node_ports::node_ports(s)))
                }
                _ => None,
            })
            .sorted()
            .collect()
    }

    /// The node gives each stored Service a cluster IP, as `ServiceController` does.
    fn give_cluster_ips(state: &mut ClusterState) {
        for n in state.nodes.iter_mut() {
            let si = n.host_info.as_mut().unwrap().system_info.as_mut().unwrap();
            for r in si.resources.iter_mut() {
                if r.resource_type == ResourceType::Service
                    && let Some(m) = r.manifest.as_mut()
                {
                    m["spec"]["clusterIP"] = serde_yaml::Value::from("10.1.2.3");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_node_port_service_gets_the_same_port_on_every_node() {
        let mut state = pvc_state(&["node-1", "node-2"]);
        let svc = SERVICE.replace("spec:\n", "spec:\n  type: NodePort\n");
        let first = dry_apply(&mut state, &svc).await;
        assert!(first.failures().is_empty(), "{:?}", first.failures());
        assert_eq!(
            planned_node_ports(&first),
            vec![
                ("node-1".to_string(), vec![30000]),
                ("node-2".to_string(), vec![30000])
            ]
        );
        give_cluster_ips(&mut state);

        // a re-apply without nodePort keeps the port, so nothing changes
        let again = dry_apply(&mut state, &svc).await;
        assert_eq!(changes(&again), Vec::<String>::new());
        let replanned = replan_records(&mut state, &[ResourceType::Service]).await;
        assert_eq!(changes(&replanned), Vec::<String>::new());

        // a second Service gets the next port
        let other = svc.replace("name: web", "name: api");
        let second = dry_apply(&mut state, &other).await;
        assert_eq!(
            planned_node_ports(&second),
            vec![
                ("node-1".to_string(), vec![30001]),
                ("node-2".to_string(), vec![30001])
            ]
        );
    }

    /// The cluster IP of each planned Service, by node.
    fn planned_ips(result: &ScheduleResult) -> Vec<(String, String, String)> {
        result
            .placements
            .iter()
            .filter_map(|op| match (&op.resource, &op.node) {
                (SupportedResources::Service(s), Some(n)) if op.operation != OpType::Delete => {
                    Some((
                        n.node_name.clone(),
                        metadata_name(s).name,
                        s.spec.as_ref()?.cluster_ip.clone()?,
                    ))
                }
                _ => None,
            })
            .sorted()
            .collect()
    }

    #[tokio::test]
    async fn an_updated_service_is_replaced_not_deleted() {
        let mut state = pvc_state(&["node-1", "node-2"]);
        let first = dry_apply(&mut state, SERVICE).await;
        assert!(first.failures().is_empty(), "{:?}", first.failures());
        let changed = dry_apply(&mut state, &SERVICE.replace("port: 80", "port: 81")).await;
        assert_eq!(
            changes(&changed),
            vec![
                "Clobber web.apps".to_string(),
                "Clobber web.apps".to_string()
            ]
        );
        assert_eq!(planned_ips(&changed), planned_ips(&first));
    }

    #[tokio::test]
    async fn a_service_gets_one_ip_on_every_node_and_keeps_it() {
        let mut state = pvc_state(&["node-1", "node-2"]);
        let ip = cluster_ips::preferred(&NamespacedName::new("web", "apps")).to_string();
        let first = dry_apply(&mut state, SERVICE).await;
        assert_eq!(
            planned_ips(&first),
            vec![
                ("node-1".into(), "web".into(), ip.clone()),
                ("node-2".into(), "web".into(), ip.clone())
            ]
        );
        let again = dry_apply(&mut state, SERVICE).await;
        assert_eq!(changes(&again), Vec::<String>::new());
        let replanned = replan_records(&mut state, &[ResourceType::Service]).await;
        assert_eq!(changes(&replanned), Vec::<String>::new());

        // a second Service in the cluster never gets the same IP
        let other = dry_apply(&mut state, &SERVICE.replace("name: web", "name: api")).await;
        let ips: BTreeSet<_> = planned_ips(&other)
            .into_iter()
            .map(|(_, _, ip)| ip)
            .collect();
        assert_eq!(ips.len(), 1);
        assert!(!ips.contains(&ip));
    }

    #[tokio::test]
    async fn a_user_cluster_ip_of_another_service_fails_the_apply() {
        let mut state = pvc_state(&["node-1", "node-2"]);
        dry_apply(&mut state, SERVICE).await;
        let ip = cluster_ips::preferred(&NamespacedName::new("web", "apps")).to_string();
        let api = SERVICE
            .replace("name: web", "name: api")
            .replace("spec:\n", &format!("spec:\n  clusterIP: {ip}\n"));
        let result = dry_apply(&mut state, &api).await;
        let errors: Vec<_> = result
            .failures()
            .iter()
            .filter_map(|f| f.error.clone())
            .collect();
        assert!(
            errors
                .iter()
                .any(|e| e.contains(&ip) && e.contains("web.apps")),
            "{errors:?}"
        );
        assert!(planned_ips(&result).is_empty());
    }

    #[tokio::test]
    async fn divergent_service_ips_converge_on_replan() {
        let mut state = pvc_state(&["node-1", "node-2"]);
        let record = |name: &str, ip: &str| {
            test_helpers::objects::stored_record(
                &SERVICE
                    .replace("name: web", &format!("name: {name}"))
                    .replace("spec:\n", &format!("spec:\n  clusterIP: {ip}\n")),
                |_| {},
            )
        };
        // each node gave web its own IP; db holds web's IP of node-2 on node-1
        with_record(&mut state, "node-1", record("web", "10.30.0.5"));
        with_record(&mut state, "node-2", record("web", "10.30.0.9"));
        with_record(&mut state, "node-1", record("db", "10.30.0.9"));
        with_record(&mut state, "node-2", record("db", "10.30.0.9"));
        let replanned = replan_records(&mut state, &[ResourceType::Service]).await;
        assert!(
            replanned.failures().is_empty(),
            "{:?}",
            replanned.failures()
        );
        // web keeps the IP of node-1, which db doesn't hold; db is unchanged
        assert_eq!(changes(&replanned), vec!["Clobber web.apps".to_string()]);
        assert_eq!(
            planned_ips(&replanned),
            vec![("node-2".into(), "web".into(), "10.30.0.5".into())]
        );
    }

    #[tokio::test]
    async fn after_a_partition_the_older_service_keeps_a_shared_ip() {
        let mut state = pvc_state(&["node-1", "node-2"]);
        let record = |name: &str, days_ago: i64| {
            let mut item = test_helpers::objects::stored_record(
                &SERVICE
                    .replace("name: web", &format!("name: {name}"))
                    .replace("spec:\n", "spec:\n  clusterIP: 10.30.0.7\n"),
                |_| {},
            );
            item.created_at = chrono::Local::now() - chrono::Duration::days(days_ago);
            item
        };
        for node in ["node-1", "node-2"] {
            with_record(&mut state, node, record("web", 1));
            with_record(&mut state, node, record("db", 5));
        }
        let replanned = replan_records(&mut state, &[ResourceType::Service]).await;
        let ip = cluster_ips::preferred(&NamespacedName::new("web", "apps")).to_string();
        assert_eq!(
            planned_ips(&replanned),
            vec![
                ("node-1".into(), "web".into(), ip.clone()),
                ("node-2".into(), "web".into(), ip)
            ]
        );
    }

    #[tokio::test]
    async fn node_port_services_in_one_apply_get_different_ports() {
        let mut state = pvc_state(&["node-1", "node-2"]);
        let a = SERVICE.replace("spec:\n", "spec:\n  type: NodePort\n");
        let b = a.replace("name: web", "name: api");
        let result = dry_apply(&mut state, &format!("{a}---\n{b}")).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        let ports: BTreeSet<_> = planned_node_ports(&result)
            .into_iter()
            .flat_map(|(_, p)| p)
            .collect();
        assert_eq!(ports, BTreeSet::from([30000, 30001]));
    }

    #[tokio::test]
    async fn an_unsupported_service_changes_no_node() {
        for bad in [
            SERVICE.replace("spec:\n", "spec:\n  type: LoadBalancer\n"),
            SERVICE
                .replace("spec:\n", "spec:\n  type: NodePort\n")
                .replace("{port: 80}", "{port: 80, protocol: UDP}"),
        ] {
            let mut state = pvc_state(&["node-1", "node-2"]);
            let result = dry_run_scheduler()
                .schedule(
                    &NodeClients { clients: vec![] },
                    &mut state,
                    fixed_up(&bad),
                    true,
                )
                .await;
            let errors = match result {
                Err(e) => vec![e.to_string()],
                Ok(r) => {
                    assert!(planned_node_ports(&r).is_empty(), "{bad}");
                    r.failures()
                        .iter()
                        .map(|f| f.error.clone().unwrap_or_default())
                        .collect()
                }
            };
            assert!(
                errors
                    .iter()
                    .any(|e| e.contains("LoadBalancer") || e.contains("only TCP")),
                "{errors:?}"
            );
        }
    }

    fn created_pods(result: &ScheduleResult) -> Vec<(Pod, String)> {
        result
            .placements
            .iter()
            .filter(|op| op.error.is_none())
            .filter_map(|op| match (&op.resource, &op.node) {
                (SupportedResources::Pod(p), Some(n)) if op.operation == OpType::Create => {
                    Some((p.clone(), n.node_name.clone()))
                }
                _ => None,
            })
            .collect()
    }

    const PVC_DB_DATA: &str = "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {name: db-data, namespace: web}\nspec:\n  accessModes: [ReadWriteOnce]\n  resources: {requests: {storage: 1Gi}}\n";

    fn pod_yaml(name: &str, image: &str, claims: &[&str]) -> String {
        let volumes: String = claims
            .iter()
            .map(|c| format!("  - {{name: {c}, persistentVolumeClaim: {{claimName: {c}}}}}\n"))
            .collect();
        format!(
            "apiVersion: v1\nkind: Pod\nmetadata: {{name: {name}, namespace: web}}\nspec:\n  containers:\n  - {{name: app, image: {image}}}\n  volumes:\n{volumes}"
        )
    }

    fn deployment_yaml(replicas: u32, claim: &str) -> String {
        format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {{name: db, namespace: web}}\nspec:\n  replicas: {replicas}\n  selector: {{}}\n  template:\n    spec:\n      containers:\n      - {{name: app, image: busybox}}\n      volumes:\n      - {{name: data, persistentVolumeClaim: {{claimName: {claim}}}}}\n"
        )
    }

    fn claim_names_of(pod: &Pod) -> Vec<String> {
        crate::storage::claim_names(pod.spec.as_ref().unwrap())
    }

    #[test]
    fn pvc_is_recorded_on_every_node_and_unchanged_when_reapplied() {
        let mut state = pvc_state(&["node-1", "node-2", "node-3"]);
        // a cordoned node still holds records; an unreachable one is skipped
        cordon(&mut state, "node-2");
        state.nodes[2].host_info = None;
        let SupportedResources::PersistentVolumeClaim(pvc) = fixed_up(PVC_DB_DATA).remove(0) else {
            unreachable!()
        };

        let plan = DefaultScheduler::plan_pvc(&state, &pvc, &BTreeSet::new()).unwrap();
        let ops = plan.actions.values().next().unwrap();
        assert_eq!(ops.len(), 2);
        assert!(ops.iter().all(|o| o.operation == OpType::Create));
        let nodes: Vec<_> = ops
            .iter()
            .map(|o| o.node.clone().unwrap().node_name)
            .collect();
        assert_eq!(nodes, ["node-1", "node-2"]);
        let SupportedResources::PersistentVolumeClaim(record) = &ops[0].resource else {
            unreachable!()
        };
        assert_eq!(pvc_class(record), Some(SKATE_LOCAL_CLASS));
        assert_eq!(pvc_uid_base(record), Some(BASE));
        assert_eq!(pvc_home_node(record), None);
        assert_eq!(crate::storage::pvc_size(record).as_deref(), Some("1Gi"));

        for op in ops {
            state
                .reconcile_object_creation(&op.resource, &op.node.as_ref().unwrap().node_name)
                .unwrap();
        }
        let again = DefaultScheduler::plan_pvc(&state, &pvc, &BTreeSet::new()).unwrap();
        let ops = again.actions.values().next().unwrap();
        assert_eq!(ops.len(), 2);
        assert!(
            ops.iter().all(|o| o.operation == OpType::Unchanged),
            "{ops:?}"
        );
    }

    #[test]
    fn reapplied_pvc_keeps_its_home_node_and_uid_base() {
        let mut state = pvc_state(&["node-1", "node-2"]);
        for n in ["node-1", "node-2"] {
            with_record(
                &mut state,
                n,
                pvc_record_item("db-data", "web", BASE + 1024, Some("node-2")),
            );
        }
        let SupportedResources::PersistentVolumeClaim(pvc) = fixed_up(PVC_DB_DATA).remove(0) else {
            unreachable!()
        };
        let plan = DefaultScheduler::plan_pvc(&state, &pvc, &BTreeSet::new()).unwrap();
        for op in plan.actions.values().next().unwrap() {
            let SupportedResources::PersistentVolumeClaim(r) = &op.resource else {
                unreachable!()
            };
            assert_eq!(pvc_uid_base(r), Some(BASE + 1024));
            assert_eq!(pvc_home_node(r), Some("node-2"));
        }
        // its class can't change
        let mut fast = pvc.clone();
        fast.spec.as_mut().unwrap().storage_class_name = Some("fast".into());
        let err = DefaultScheduler::plan_pvc(&state, &fast, &BTreeSet::new()).unwrap_err();
        assert!(err.to_string().contains("can't change"), "{err}");
    }

    #[tokio::test]
    async fn pvc_uses_a_default_storage_class_applied_with_it() {
        let mut state = pvc_state(&["node-1"]);
        // the PVC comes first in the file; classes are scheduled first anyway
        let yaml = format!(
            "{PVC_DB_DATA}---\napiVersion: storage.k8s.io/v1\nkind: StorageClass\nmetadata:\n  name: fast\n  annotations: {{storageclass.kubernetes.io/is-default-class: \"true\"}}\nprovisioner: skate.io/local\n"
        );
        let result = dry_apply(&mut state, &yaml).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        let r = &records(&state, "node-1")[0];
        assert_eq!(pvc_class(r), Some("fast"));
    }

    #[test]
    fn uid_base_skips_bases_recorded_on_any_node() {
        let mut state = pvc_state(&["node-1", "node-2"]);
        with_record(
            &mut state,
            "node-1",
            pvc_record_item("a", "web", BASE, None),
        );
        // only node-2 still reports PVC b (eg node-1 missed its update)
        with_record(
            &mut state,
            "node-2",
            pvc_record_item("b", "blog", BASE + 1024, None),
        );
        let SupportedResources::PersistentVolumeClaim(pvc) = fixed_up(PVC_DB_DATA).remove(0) else {
            unreachable!()
        };
        let plan = DefaultScheduler::plan_pvc(&state, &pvc, &BTreeSet::new()).unwrap();
        let SupportedResources::PersistentVolumeClaim(r) =
            &plan.actions.values().next().unwrap()[0].resource
        else {
            unreachable!()
        };
        assert_eq!(pvc_uid_base(r), Some(BASE + 2048));

        // the region holds 4 blocks
        with_record(
            &mut state,
            "node-1",
            pvc_record_item("c", "web", BASE + 2048, None),
        );
        with_record(
            &mut state,
            "node-2",
            pvc_record_item("d", "web", BASE + 3072, None),
        );
        let err = DefaultScheduler::plan_pvc(&state, &pvc, &BTreeSet::new()).unwrap_err();
        assert!(err.to_string().contains("no free UID block"), "{err}");

        // a cluster without a region can't take PVCs
        let mut no_region = pvc_state(&["node-1"]);
        no_region.pinned_region = None;
        let err = DefaultScheduler::plan_pvc(&no_region, &pvc, &BTreeSet::new()).unwrap_err();
        assert!(err.to_string().contains("skate upgrade node"), "{err}");
    }

    #[test]
    fn a_pvc_that_lost_a_uid_base_race_takes_a_fresh_block() {
        fn planned(
            state: &ClusterState,
            pvc: &PersistentVolumeClaim,
        ) -> Result<PersistentVolumeClaim, String> {
            let plan = DefaultScheduler::plan_pvc(state, pvc, &BTreeSet::new())
                .map_err(|e| e.to_string())?;
            let SupportedResources::PersistentVolumeClaim(r) =
                &plan.actions.values().next().unwrap()[0].resource
            else {
                unreachable!()
            };
            Ok(r.clone())
        }
        let SupportedResources::PersistentVolumeClaim(pvc) = fixed_up(PVC_DB_DATA).remove(0) else {
            unreachable!()
        };
        // a new PVC owns the block it takes
        let state = pvc_state(&["node-1", "node-2"]);
        let r = planned(&state, &pvc).unwrap();
        assert_eq!(pvc_uid_base(&r), Some(BASE));
        assert_eq!(pvc_uid_owner(&r), Some("web/db-data"));

        // a concurrent apply of blog/b took the same block: db-data got onto node-1
        // before node-2 refused it, and b onto node-2
        let mut state = pvc_state(&["node-1", "node-2"]);
        with_record(
            &mut state,
            "node-1",
            owned_record_item("db-data", "web", BASE, None, Some("web/db-data")),
        );
        with_record(
            &mut state,
            "node-2",
            owned_record_item("b", "blog", BASE, None, Some("blog/b")),
        );
        let r = planned(&state, &pvc).unwrap();
        assert_eq!(pvc_uid_base(&r), Some(BASE + 1024));
        assert_eq!(pvc_uid_owner(&r), Some("web/db-data"));

        // if both have volumes, nothing can be fixed automatically
        let mut state = pvc_state(&["node-1", "node-2"]);
        with_record(
            &mut state,
            "node-1",
            owned_record_item("db-data", "web", BASE, Some("node-1"), Some("web/db-data")),
        );
        with_record(
            &mut state,
            "node-2",
            owned_record_item("b", "blog", BASE, Some("node-2"), Some("blog/b")),
        );
        let err = planned(&state, &pvc).unwrap_err();
        assert!(err.contains("recreate one"), "{err}");

        // a PVC in use keeps its block over the unused loser's record
        let mut state = pvc_state(&["node-1", "node-2"]);
        with_record(
            &mut state,
            "node-1",
            owned_record_item("db-data", "web", BASE, Some("node-1"), Some("web/db-data")),
        );
        with_record(
            &mut state,
            "node-2",
            owned_record_item("b", "blog", BASE, None, Some("blog/b")),
        );
        assert_eq!(pvc_uid_base(&planned(&state, &pvc).unwrap()), Some(BASE));
    }

    #[tokio::test]
    async fn deployment_with_an_inline_claim_gets_an_implicit_pvc() {
        let mut state = pvc_state(&["node-1", "node-2"]);
        let result = dry_apply(&mut state, &deployment_yaml(1, "data")).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        for node in ["node-1", "node-2"] {
            let recs = records(&state, node);
            assert_eq!(recs.len(), 1, "{node}");
            let r = &recs[0];
            assert_eq!(r.metadata.name.as_deref(), Some("data"));
            assert_eq!(r.metadata.namespace.as_deref(), Some("web"));
            assert!(crate::storage::pvc_implicit(r));
            assert_eq!(pvc_class(r), Some(SKATE_LOCAL_CLASS));
            assert_eq!(pvc_uid_base(r), Some(BASE));
        }
        // re-applying creates no second implicit PVC
        let again = dry_apply(&mut state, &deployment_yaml(1, "data")).await;
        assert!(
            !again
                .placements
                .iter()
                .any(|o| matches!(o.resource, SupportedResources::PersistentVolumeClaim(_))),
            "{:?}",
            again.placements
        );
    }

    #[tokio::test]
    async fn claims_are_rewritten_to_namespaced_volumes() {
        let mut state = pvc_state(&["node-1"]);
        let result = dry_apply(&mut state, &pod_yaml("app", "busybox", &["data"])).await;
        let pods = created_pods(&result);
        assert_eq!(pods.len(), 1);
        let pod = &pods[0].0;
        assert_eq!(claim_names_of(pod), ["skate-web_data"]);
        let labels = pod.metadata.labels.clone().unwrap();
        assert_eq!(labels[UID_BASE_LABEL], BASE.to_string());
        assert_eq!(labels["pvc.skate.io/data"], "true");

        let mut state = pvc_state(&["node-1"]);
        let result = dry_apply(&mut state, &deployment_yaml(2, "data")).await;
        let mut claims: Vec<_> = created_pods(&result)
            .iter()
            .flat_map(|(p, _)| claim_names_of(p))
            .collect();
        claims.sort();
        assert_eq!(claims, ["skate-web_data_0", "skate-web_data_1"]);
        // and the pods are admitted on the node
        let policy = crate::admission::Policy::defaults_only("/etc/skate/policy.yaml");
        for (p, _) in created_pods(&result) {
            crate::admission::admit_resource(&policy, &SupportedResources::Pod(p)).unwrap();
        }
    }

    fn uid_base_of(state: &ClusterState, claim: &str) -> u64 {
        pvc_uid_base(&DefaultScheduler::pvc_record(state, "web", claim).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn new_pvcs_mounted_by_one_pod_share_a_uid_base() {
        let mut state = pvc_state(&["node-1"]);
        let result = dry_apply(&mut state, &pod_yaml("app", "busybox", &["a", "b"])).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        assert_eq!(uid_base_of(&state, "a"), BASE);
        assert_eq!(uid_base_of(&state, "b"), BASE);
        let pods = created_pods(&result);
        assert_eq!(pods.len(), 1);
        assert_eq!(
            pods[0].0.metadata.labels.as_ref().unwrap()[UID_BASE_LABEL],
            BASE.to_string()
        );
        // a PVC no pod mounts with them still gets its own block
        dry_apply(&mut state, &pod_yaml("other", "busybox", &["c"])).await;
        assert_eq!(uid_base_of(&state, "c"), BASE + crate::storage::UID_BLOCK);
    }

    #[tokio::test]
    async fn new_pvc_takes_the_uid_base_of_an_existing_pvc_in_the_same_pod() {
        let mut state = pvc_state(&["node-1"]);
        let b2 = BASE + 2 * crate::storage::UID_BLOCK;
        with_record(&mut state, "node-1", pvc_record_item("a", "web", b2, None));
        // explicit PVC applied with the pod: planned before the pod, it still takes a's base
        let yaml = format!(
            "{}---\n{}",
            PVC_DB_DATA,
            pod_yaml("app", "busybox", &["a", "db-data"])
        );
        let result = dry_apply(&mut state, &yaml).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        assert_eq!(uid_base_of(&state, "db-data"), b2);
        // and an implicit one does too
        let result = dry_apply(&mut state, &pod_yaml("app2", "busybox", &["a", "logs"])).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        assert_eq!(uid_base_of(&state, "logs"), b2);
    }

    #[tokio::test]
    async fn pod_mounting_existing_pvcs_with_different_uid_bases_is_refused() {
        let mut state = pvc_state(&["node-1"]);
        let b1 = BASE + crate::storage::UID_BLOCK;
        with_record(
            &mut state,
            "node-1",
            pvc_record_item("a", "web", BASE, None),
        );
        with_record(&mut state, "node-1", pvc_record_item("b", "web", b1, None));
        let result = dry_apply(&mut state, &pod_yaml("app", "busybox", &["a", "b", "c"])).await;
        let failures = result.failures();
        assert_eq!(failures.len(), 1, "{:?}", result.placements);
        let err = failures[0].error.clone().unwrap();
        assert!(err.contains("different UID bases"), "{err}");
        assert!(err.contains(&format!("a has {BASE}")), "{err}");
        assert!(err.contains(&format!("b has {b1}")), "{err}");
        assert!(created_pods(&result).is_empty());
        // and the new claim got no PVC
        assert!(DefaultScheduler::pvc_record(&state, "web", "c").is_none());
    }

    #[test]
    fn new_pvc_mounted_with_pvcs_of_different_uid_bases_is_refused() {
        let mut state = pvc_state(&["node-1"]);
        let b1 = BASE + crate::storage::UID_BLOCK;
        with_record(
            &mut state,
            "node-1",
            pvc_record_item("a", "web", BASE, None),
        );
        with_record(&mut state, "node-1", pvc_record_item("b", "web", b1, None));
        let SupportedResources::PersistentVolumeClaim(pvc) = fixed_up(PVC_DB_DATA).remove(0) else {
            unreachable!()
        };
        let siblings = BTreeSet::from(["a".to_string(), "b".to_string()]);
        let err = DefaultScheduler::plan_pvc(&state, &pvc, &siblings)
            .unwrap_err()
            .to_string();
        assert!(err.contains("web/db-data"), "{err}");
        assert!(err.contains(&format!("a has {BASE}")), "{err}");
        assert!(err.contains(&format!("b has {b1}")), "{err}");
    }

    #[tokio::test]
    async fn daemonset_claims_stay_bare_volumes_without_a_pvc() {
        let mut state = pvc_state(&["node-1", "node-2"]);
        let yaml = "apiVersion: apps/v1\nkind: DaemonSet\nmetadata: {name: agent, namespace: web}\nspec:\n  selector: {}\n  template:\n    spec:\n      containers:\n      - {name: app, image: busybox}\n      volumes:\n      - {name: data, persistentVolumeClaim: {claimName: data}}\n";
        let result = dry_apply(&mut state, yaml).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        assert!(records(&state, "node-1").is_empty());
        let pods = created_pods(&result);
        assert_eq!(pods.len(), 2);
        for (p, _) in pods {
            assert_eq!(claim_names_of(&p), ["data"]);
            assert!(!p.metadata.labels.unwrap().contains_key(UID_BASE_LABEL));
        }
    }

    #[tokio::test]
    async fn first_use_sets_the_home_node_and_later_pods_follow_it() {
        let mut state = pvc_state(&["node-1", "node-2", "node-3"]);
        // 3 replicas of one claim: all on the node replica 0 landed on
        let result = dry_apply(&mut state, &deployment_yaml(3, "data")).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        let pods = created_pods(&result);
        assert_eq!(pods.len(), 3);
        let home = pods[0].1.clone();
        assert!(pods.iter().all(|(_, n)| *n == home), "{pods:?}");
        for node in ["node-1", "node-2", "node-3"] {
            let r = &records(&state, node)[0];
            assert_eq!(pvc_home_node(r), Some(home.as_str()), "{node}");
        }

        // an edit recreates the pods on the home node
        let edited = deployment_yaml(3, "data").replace("busybox", "alpine");
        let ops = DefaultScheduler::plan_deployment(
            &state,
            match &fixed_up(&edited)[0] {
                SupportedResources::Deployment(d) => d,
                _ => unreachable!(),
            },
        )
        .unwrap();
        let creates: Vec<_> = ops
            .actions
            .values()
            .flatten()
            .filter(|o| {
                o.operation == OpType::Create && matches!(o.resource, SupportedResources::Pod(_))
            })
            .collect();
        assert_eq!(creates.len(), 3);
        assert!(
            creates
                .iter()
                .all(|o| o.node.as_ref().map(|n| n.node_name.as_str()) == Some(home.as_str())),
            "{creates:?}"
        );
    }

    #[tokio::test]
    async fn first_use_writes_the_home_node_to_every_node() {
        use crate::test_helpers::ssh_mocks::MockNodeClient;
        let mut state = pvc_state(&["node-1", "node-2"]);
        // node-2 is cordoned, so the pod lands on node-1; node-2 still gets the record
        cordon(&mut state, "node-2");
        let clients = [MockNodeClient::new("node-1"), MockNodeClient::new("node-2")];
        let conns = NodeClients {
            clients: clients
                .iter()
                .map(|c| Box::new(c.clone()) as Box<dyn NodeClient>)
                .collect(),
        };
        let result = dry_run_scheduler()
            .schedule(
                &conns,
                &mut state,
                fixed_up(&pod_yaml("db", "busybox", &["data"])),
                false,
            )
            .await
            .unwrap();
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        for c in &clients {
            let pvc_applies: Vec<_> = c
                .calls()
                .into_iter()
                .filter(|(op, m)| op == "apply_resource" && m.contains("PersistentVolumeClaim"))
                .map(|(_, m)| m)
                .collect();
            // the implicit PVC, then its home node
            assert_eq!(pvc_applies.len(), 2, "{:?}", c.calls());
            assert!(!pvc_applies[0].contains(HOME_NODE_ANNOTATION));
            assert!(
                pvc_applies[1].contains("skate.io/home-node: node-1"),
                "{}",
                pvc_applies[1]
            );
        }
        let r = &records(&state, "node-2")[0];
        assert_eq!(pvc_home_node(r), Some("node-1"));
        assert_eq!(r.metadata.generation, Some(2));
    }

    #[tokio::test]
    async fn edited_pod_is_recreated_on_its_home_node() {
        let mut state = pvc_state(&["node-1", "node-2"]);
        for n in ["node-1", "node-2"] {
            with_record(
                &mut state,
                n,
                pvc_record_item("db-data", "web", BASE, Some("node-2")),
            );
        }
        let first = dry_apply(&mut state, &pod_yaml("db", "busybox", &["db-data"])).await;
        assert_eq!(created_pods(&first)[0].1, "node-2");
        let edited = dry_apply(&mut state, &pod_yaml("db", "alpine", &["db-data"])).await;
        assert!(edited.failures().is_empty(), "{:?}", edited.failures());
        let pods = created_pods(&edited);
        assert_eq!(pods.len(), 1);
        assert_eq!(pods[0].1, "node-2");
    }

    fn home_node_error(state: &ClusterState) -> Vec<ScheduledOperation> {
        let SupportedResources::Pod(p) =
            fixed_up(&pod_yaml("db", "alpine", &["db-data"])).remove(0)
        else {
            unreachable!()
        };
        let mut p = p;
        DefaultScheduler::bind_claims(state, &mut p, None).unwrap();
        DefaultScheduler::plan_pod(state, &p).unwrap()
    }

    #[test]
    fn cordoned_home_node_fails_the_pod_and_creates_nothing_elsewhere() {
        let mut state = pvc_state(&["slop", "slim"]);
        for n in ["slop", "slim"] {
            with_record(
                &mut state,
                n,
                pvc_record_item("db-data", "web", BASE, Some("slop")),
            );
        }
        cordon(&mut state, "slop");
        let ops = home_node_error(&state);
        assert_eq!(ops.len(), 1, "{ops:?}");
        assert_eq!(ops[0].operation, OpType::Info);
        let err = ops[0].error.clone().unwrap();
        assert_eq!(
            err,
            "can't place pod db.web: its PersistentVolumeClaim web/db-data lives on node slop, which is cordoned"
        );
    }

    #[test]
    fn unreachable_or_missing_home_node_fails_the_pod() {
        let mut state = pvc_state(&["slop", "slim"]);
        for n in ["slop", "slim"] {
            with_record(
                &mut state,
                n,
                pvc_record_item("db-data", "web", BASE, Some("slop")),
            );
        }
        // the record survives on slim while slop is unreachable
        state.nodes[0].host_info = None;
        state.nodes[0].status = NodeStatus::Unknown;
        let ops = home_node_error(&state);
        assert_eq!(ops.len(), 1, "{ops:?}");
        let err = ops[0].error.clone().unwrap();
        assert!(
            err.contains("web/db-data") && err.contains("slop") && err.contains("unreachable"),
            "{err}"
        );

        state.nodes.remove(0);
        let ops = home_node_error(&state);
        let err = ops[0].error.clone().unwrap();
        assert!(
            err.contains("db-data") && err.contains("slop") && err.contains("not in the cluster"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn failed_placement_is_reported_and_keeps_the_running_pod() {
        let mut state = pvc_state(&["slop", "slim"]);
        for n in ["slop", "slim"] {
            with_record(
                &mut state,
                n,
                pvc_record_item("db-data", "web", BASE, Some("slop")),
            );
        }
        let first = dry_apply(&mut state, &pod_yaml("db", "busybox", &["db-data"])).await;
        assert_eq!(created_pods(&first)[0].1, "slop");
        cordon(&mut state, "slop");
        let result = dry_apply(&mut state, &pod_yaml("db", "alpine", &["db-data"])).await;
        assert_eq!(result.failures().len(), 1, "{:?}", result.placements);
        assert!(result.check().is_err());
        assert!(
            result
                .placements
                .iter()
                .all(|o| o.operation != OpType::Delete && o.operation != OpType::Create),
            "{:?}",
            result.placements
        );
    }

    #[tokio::test]
    async fn scale_down_and_up_reuses_replica_volumes() {
        let mut state = pvc_state(&["node-1"]);
        let three = dry_apply(&mut state, &deployment_yaml(3, "data")).await;
        assert_eq!(created_pods(&three).len(), 3);
        mark_running(&mut state);
        let two = dry_apply(&mut state, &deployment_yaml(2, "data")).await;
        // only replica 2's pod goes; no PVC is touched
        let deleted: Vec<_> = two
            .placements
            .iter()
            .filter(|o| o.operation == OpType::Delete)
            .map(|o| o.resource.name().name)
            .collect();
        assert_eq!(deleted, ["dpl-db-2"]);
        assert!(
            !two.placements
                .iter()
                .any(|o| matches!(o.resource, SupportedResources::PersistentVolumeClaim(_))),
            "{:?}",
            two.placements
        );
        let back = dry_apply(&mut state, &deployment_yaml(3, "data")).await;
        let pods = created_pods(&back);
        assert_eq!(pods.len(), 1);
        assert_eq!(claim_names_of(&pods[0].0), ["skate-web_data_2"]);
    }

    #[test]
    fn needs_admin_path_follows_the_gateway_reservation() {
        let in_skate = fixed_up(
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: x\n  namespace: skate\nspec:\n  containers: []\n",
        );
        let in_default = fixed_up(
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: x\n  namespace: default\nspec:\n  containers: []\n",
        );
        assert!(needs_admin_path(&in_skate[0]));
        assert!(!needs_admin_path(&in_default[0]));
    }

    // --- movable volumes (openspec add-movable-storage-class) ----------------------

    const MIB: u64 = 1024 * 1024;

    /// A `skate-movable`-class PVC record (or one of `class`) of 1 MiB living on `home`.
    fn movable_item(
        name: &str,
        class: &str,
        base: u64,
        home: &str,
    ) -> crate::object_list_item::ObjectListItem {
        let mut r = fixed_up(&format!(
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {{name: {name}, namespace: web}}\nspec:\n  storageClassName: {class}\n  resources: {{requests: {{storage: 1Mi}}}}\n"
        ))
        .remove(0);
        let SupportedResources::PersistentVolumeClaim(p) = &mut r else {
            unreachable!()
        };
        set_annotation(p, UID_BASE_ANNOTATION, base.to_string());
        set_annotation(p, HOME_NODE_ANNOTATION, home.to_string());
        p.metadata.generation = Some(1);
        hash_k8s_resource(p);
        crate::object_list_item::ObjectListItem::try_from(&r).unwrap()
    }

    fn movable_class_item(name: &str, params: &str) -> crate::object_list_item::ObjectListItem {
        let mut r = fixed_up(&format!(
            "apiVersion: storage.k8s.io/v1\nkind: StorageClass\nmetadata: {{name: {name}}}\nprovisioner: skate-movable\nparameters: {{{params}}}\n"
        ))
        .remove(0);
        let SupportedResources::StorageClass(c) = &mut r else {
            unreachable!()
        };
        c.metadata.generation = Some(1);
        hash_k8s_resource(c);
        crate::object_list_item::ObjectListItem::try_from(&r).unwrap()
    }

    /// Nodes `slop` and `slim`, PVCs `claims` of `class` living on `slop`, and the class
    /// record `class_params` if given.
    fn movable_state(claims: &[&str], class: &str, class_params: Option<&str>) -> ClusterState {
        let mut state = pvc_state(&["slop", "slim"]);
        for n in ["slop", "slim"] {
            for (i, c) in claims.iter().enumerate() {
                with_record(
                    &mut state,
                    n,
                    movable_item(
                        c,
                        class,
                        BASE + i as u64 * crate::storage::UID_BLOCK,
                        "slop",
                    ),
                );
            }
            if let Some(params) = class_params {
                with_record(&mut state, n, movable_class_item(class, params));
            }
        }
        state
    }

    /// Adds `n` unrelated running pods to `node`, so it scores lower.
    fn busy(state: &mut ClusterState, node: &str, n: usize) {
        for i in 0..n {
            let SupportedResources::Pod(p) =
                fixed_up(&pod_yaml(&format!("other-{i}"), "busybox", &[])).remove(0)
            else {
                unreachable!()
            };
            state
                .reconcile_object_creation(&SupportedResources::Pod(p), node)
                .unwrap();
        }
        mark_running(state);
    }

    fn moves(result: &ScheduleResult) -> Vec<&ScheduledOperation> {
        result
            .placements
            .iter()
            .filter(|o| o.operation == OpType::Move)
            .collect()
    }

    /// Applies pod `name` mounting `claims` in a dry run, and marks it running.
    async fn running_pod(state: &mut ClusterState, name: &str, claims: &[&str]) {
        let r = dry_apply(state, &pod_yaml(name, "busybox", claims)).await;
        assert!(r.failures().is_empty(), "{:?}", r.failures());
        mark_running(state);
    }

    #[tokio::test]
    async fn movable_pod_within_the_margin_stays_on_its_home_node() {
        let mut state = movable_state(&["db-data"], "patient", Some("moveMargin: \"250\""));
        running_pod(&mut state, "db", &["db-data"]).await;
        busy(&mut state, "slop", 3);
        let result = dry_apply(&mut state, &pod_yaml("db", "alpine", &["db-data"])).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        assert!(moves(&result).is_empty(), "{:?}", result.placements);
        assert_eq!(created_pods(&result)[0].1, "slop");
    }

    #[tokio::test]
    async fn movable_pod_beyond_the_margin_moves_with_its_volume() {
        let mut state = movable_state(&["db-data"], "eager", Some("moveMargin: \"10\""));
        running_pod(&mut state, "db", &["db-data"]).await;
        // equal scores: the first placement stayed home
        assert_eq!(state.locate_pods("db", "web")[0].1.node_name, "slop");
        busy(&mut state, "slop", 3);
        let result = dry_apply(&mut state, &pod_yaml("db", "alpine", &["db-data"])).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        let m = moves(&result);
        assert_eq!(m.len(), 1, "{:?}", result.placements);
        assert_eq!(m[0].node.as_ref().unwrap().node_name, "slim");
        let mv = m[0].volume_move.as_ref().unwrap();
        assert_eq!((mv.source.as_str(), mv.target.as_str()), ("slop", "slim"));
        assert_eq!(mv.volumes, ["skate-web_db-data"]);
        assert_eq!(mv.size, MIB);
        assert!(mv.stop.is_some(), "the running pod is stopped by the move");
        // the move stops the pod itself: no separate delete or create
        assert!(
            result.placements.iter().all(|o| !matches!(
                o.operation,
                OpType::Delete | OpType::Create
            ) || !matches!(
                o.resource,
                SupportedResources::Pod(_)
            )),
            "{:?}",
            result.placements
        );
    }

    #[tokio::test]
    async fn movable_pod_moves_off_a_cordoned_home_node() {
        let mut state = movable_state(&["db-data"], SKATE_MOVABLE_CLASS, None);
        running_pod(&mut state, "db", &["db-data"]).await;
        cordon(&mut state, "slop");
        // unchanged, but its node is cordoned: recreated, and moved
        let result = dry_apply(&mut state, &pod_yaml("db", "busybox", &["db-data"])).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        let m = moves(&result);
        assert_eq!(m.len(), 1, "{:?}", result.placements);
        let mv = m[0].volume_move.as_ref().unwrap();
        assert_eq!(mv.target, "slim");
        assert_eq!(
            mv.describe(),
            "PersistentVolumeClaim web/db-data (1.0 MiB) from slop to slim, about 1s"
        );
    }

    #[tokio::test]
    async fn movable_pod_moves_when_its_node_selector_excludes_the_home_node() {
        let mut state = movable_state(&["db-data"], SKATE_MOVABLE_CLASS, None);
        running_pod(&mut state, "db", &["db-data"]).await;
        let yaml = pod_yaml("db", "busybox", &["db-data"]).replace(
            "spec:\n",
            &format!(
                "spec:\n  nodeSelector: {{{}: slim}}\n",
                SkateLabels::Nodename
            ),
        );
        let result = dry_apply(&mut state, &yaml).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        let m = moves(&result);
        assert_eq!(m.len(), 1, "{:?}", result.placements);
        assert_eq!(m[0].volume_move.as_ref().unwrap().target, "slim");
    }

    #[tokio::test]
    async fn movable_class_with_moves_disabled_behaves_like_skate_local() {
        let mut state = movable_state(&["db-data"], "pinned", Some("allowMove: \"false\""));
        running_pod(&mut state, "db", &["db-data"]).await;
        cordon(&mut state, "slop");
        let ops = home_node_error(&state);
        assert_eq!(ops.len(), 1, "{ops:?}");
        assert_eq!(
            ops[0].error.as_deref(),
            Some(
                "can't place pod db.web: its PersistentVolumeClaim web/db-data lives on node slop, which is cordoned"
            )
        );
    }

    #[test]
    fn movable_pod_with_a_missing_or_unreachable_home_node_fails() {
        let mut state = movable_state(&["db-data"], SKATE_MOVABLE_CLASS, None);
        state.nodes[0].host_info = None;
        let ops = home_node_error(&state);
        assert_eq!(ops.len(), 1, "{ops:?}");
        assert_eq!(ops[0].operation, OpType::Info);
        let err = ops[0].error.clone().unwrap();
        assert!(
            err.contains("db-data") && err.contains("slop") && err.contains("unreachable"),
            "{err}"
        );
        state.nodes.remove(0);
        let ops = home_node_error(&state);
        assert_eq!(ops.len(), 1, "{ops:?}");
        let err = ops[0].error.clone().unwrap();
        assert!(
            err.contains("db-data") && err.contains("slop") && err.contains("not in the cluster"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn shared_movable_volumes_stay_with_their_other_pods() {
        // replicas share the PVC's home node, so one replica can't take the volumes away
        let mut state = movable_state(&["data"], SKATE_MOVABLE_CLASS, None);
        let r = dry_apply(&mut state, &deployment_yaml(2, "data")).await;
        assert!(r.failures().is_empty(), "{:?}", r.failures());
        mark_running(&mut state);
        cordon(&mut state, "slop");
        let result = dry_apply(&mut state, &deployment_yaml(2, "data")).await;
        assert!(moves(&result).is_empty(), "{:?}", result.placements);
        let failures = result.failures();
        assert!(!failures.is_empty());
        assert!(
            failures[0]
                .error
                .as_ref()
                .unwrap()
                .contains("can't move because pod dpl-db-"),
            "{:?}",
            failures
        );
    }

    #[tokio::test]
    async fn dry_run_lists_moves_and_changes_nothing() {
        use crate::test_helpers::ssh_mocks::MockNodeClient;
        let mut state = movable_state(&["db-data"], SKATE_MOVABLE_CLASS, None);
        running_pod(&mut state, "db", &["db-data"]).await;
        cordon(&mut state, "slop");
        let clients = [MockNodeClient::new("slop"), MockNodeClient::new("slim")];
        let conns = NodeClients {
            clients: clients
                .iter()
                .map(|c| Box::new(c.clone()) as Box<dyn NodeClient>)
                .collect(),
        };
        let transfer = Arc::new(MockTransfer::default());
        let result = dry_run_scheduler()
            .with_volume_transfer(transfer.clone())
            .schedule(
                &conns,
                &mut state,
                fixed_up(&pod_yaml("db", "busybox", &["db-data"])),
                true,
            )
            .await
            .unwrap();
        assert_eq!(moves(&result).len(), 1);
        assert!(result.failures().is_empty());
        assert!(transfer.sent().is_empty());
        for c in &clients {
            assert!(c.calls().is_empty(), "{:?}", c.calls());
        }
        // the PVC's home node is unchanged
        assert_eq!(pvc_home_node(&records(&state, "slim")[0]), Some("slop"));
    }

    /// Records the moves it sends; fails `check` or `send` for moves of the given claims.
    #[derive(Default)]
    struct MockTransfer {
        fail_check: Vec<String>,
        fail_send: Vec<String>,
        /// The size `check` reports the source measured.
        measured: Option<u64>,
        sent: std::sync::Mutex<Vec<String>>,
    }

    impl MockTransfer {
        fn sent(&self) -> Vec<String> {
            self.sent.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl VolumeTransfer for MockTransfer {
        async fn check(&self, _: &NodeClients, mv: &VolumeMove) -> Result<Option<u64>, String> {
            if self.fail_check.contains(&mv.claims[0]) {
                return Err(format!("{} can't reach {}", mv.source, mv.target));
            }
            Ok(self.measured)
        }
        async fn send(&self, _: &NodeClients, mv: &VolumeMove) -> Result<u64, String> {
            if self.fail_send.contains(&mv.claims[0]) {
                return Err("connection reset".into());
            }
            self.sent.lock().unwrap().push(mv.volumes.join(","));
            Ok(mv.size)
        }
    }

    struct MoveRun {
        result: ScheduleResult,
        state: ClusterState,
        slop: crate::test_helpers::ssh_mocks::MockNodeClient,
        slim: crate::test_helpers::ssh_mocks::MockNodeClient,
        transfer: Arc<MockTransfer>,
    }

    /// Pods `db-<claim>` mounting each of `claims` run on `slop`, which is then cordoned,
    /// and the pods are applied again for real with `slop`/`slim` mock clients.
    async fn run_moves_with(
        claims: &[&str],
        slop: crate::test_helpers::ssh_mocks::MockNodeClient,
        slim: crate::test_helpers::ssh_mocks::MockNodeClient,
        transfer: MockTransfer,
    ) -> MoveRun {
        let mut state = movable_state(claims, SKATE_MOVABLE_CLASS, None);
        let yaml = claims
            .iter()
            .map(|c| pod_yaml(&format!("db-{c}"), "busybox", &[c]))
            .join("---\n");
        let r = dry_apply(&mut state, &yaml).await;
        assert!(r.failures().is_empty(), "{:?}", r.failures());
        mark_running(&mut state);
        cordon(&mut state, "slop");
        let conns = NodeClients {
            clients: vec![Box::new(slop.clone()), Box::new(slim.clone())],
        };
        let transfer = Arc::new(transfer);
        let result = dry_run_scheduler()
            .with_volume_transfer(transfer.clone())
            .schedule(&conns, &mut state, fixed_up(&yaml), false)
            .await
            .unwrap();
        MoveRun {
            result,
            state,
            slop,
            slim,
            transfer,
        }
    }

    fn mock(name: &str) -> crate::test_helpers::ssh_mocks::MockNodeClient {
        crate::test_helpers::ssh_mocks::MockNodeClient::new(name)
    }

    fn ops_of(c: &crate::test_helpers::ssh_mocks::MockNodeClient) -> Vec<String> {
        c.calls()
            .into_iter()
            .map(|(op, m)| {
                let what = if m.contains("kind: Pod") {
                    "pod"
                } else if m.contains(crate::storage::MOVE_TARGET_ANNOTATION) {
                    "move-target"
                } else if m.contains("kind: PersistentVolumeClaim") {
                    "pvc"
                } else {
                    "other"
                };
                format!("{op} {what}")
            })
            .collect()
    }

    #[tokio::test]
    async fn move_stops_copies_starts_and_switches_the_home_node() {
        let run = run_moves_with(
            &["db-data"],
            mock("slop"),
            mock("slim"),
            MockTransfer::default(),
        )
        .await;
        assert!(
            run.result.failures().is_empty(),
            "{:?}",
            run.result.failures()
        );
        assert_eq!(moves(&run.result).len(), 1);
        assert_eq!(run.transfer.sent(), ["skate-web_db-data"]);
        assert_eq!(
            ops_of(&run.slop),
            ["remove_resource_by_manifest pod", "apply_resource pvc"]
        );
        assert_eq!(
            ops_of(&run.slim),
            [
                "apply_resource move-target",
                "apply_resource pod",
                "apply_resource pvc"
            ]
        );
        for node in ["slop", "slim"] {
            let r = &records(&run.state, node)[0];
            assert_eq!(pvc_home_node(r), Some("slim"), "{node}");
            assert!(crate::storage::pvc_move_target(r).is_none());
            assert!(crate::storage::pvc_stale_copies(r).contains_key("slop"));
            assert!(crate::storage::pvc_move_rate(r, "slop", "slim").is_some());
            assert_eq!(r.metadata.generation, Some(2));
        }
        assert_eq!(
            run.state.locate_pods("db-db-data", "web")[0].1.node_name,
            "slim"
        );
    }

    #[tokio::test]
    async fn move_is_estimated_from_the_size_the_source_measured() {
        let run = run_moves_with(
            &["db-data"],
            mock("slop"),
            mock("slim"),
            MockTransfer {
                measured: Some(4 << 20),
                ..Default::default()
            },
        )
        .await;
        assert!(
            run.result.failures().is_empty(),
            "{:?}",
            run.result.failures()
        );
        let mv = moves(&run.result)[0].volume_move.as_ref().unwrap();
        assert_eq!(mv.size, 4 << 20);
        assert_eq!(mv.size_source, SizeSource::Measured);
        assert_eq!(mv.estimate_secs, (4u64 << 20).div_ceil(mv.rate));
        assert!(
            mv.describe().contains("(4.0 MiB used)"),
            "{}",
            mv.describe()
        );
    }

    /// The PVC keeps home node `slop`, and the pod runs there again.
    fn assert_stayed(run: &MoveRun) {
        let failures = run.result.failures();
        assert_eq!(failures.len(), 1, "{:?}", run.result.placements);
        let err = failures[0].error.clone().unwrap();
        assert!(err.contains("slop") && err.contains("slim"), "{err}");
        for node in ["slop", "slim"] {
            assert_eq!(pvc_home_node(&records(&run.state, node)[0]), Some("slop"));
        }
        let pods = run.state.locate_pods("db-db-data", "web");
        assert_eq!(pods.len(), 1, "{pods:?}");
        assert_eq!(pods[0].1.node_name, "slop");
    }

    #[tokio::test]
    async fn move_to_an_unreachable_target_fails_up_front_and_touches_nothing() {
        let run = run_moves_with(
            &["db-data"],
            mock("slop"),
            mock("slim"),
            MockTransfer {
                fail_check: vec!["db-data".into()],
                ..Default::default()
            },
        )
        .await;
        assert_stayed(&run);
        assert!(run.slop.calls().is_empty(), "{:?}", run.slop.calls());
        assert!(run.slim.calls().is_empty(), "{:?}", run.slim.calls());
        assert!(run.transfer.sent().is_empty());
        let err = run.result.failures()[0].error.clone().unwrap();
        assert!(err.contains("slop can't reach slim"), "{err}");
    }

    #[tokio::test]
    async fn move_whose_pod_cant_be_stopped_restarts_it_on_the_source() {
        let run = run_moves_with(
            &["db-data"],
            mock("slop").rejecting_remove("kind: Pod"),
            mock("slim"),
            MockTransfer::default(),
        )
        .await;
        assert_stayed(&run);
        assert!(run.transfer.sent().is_empty());
        assert_eq!(
            ops_of(&run.slop),
            ["remove_resource_by_manifest pod", "apply_resource pod"]
        );
        assert!(run.slim.calls().is_empty());
    }

    #[tokio::test]
    async fn move_whose_target_cant_be_marked_restarts_on_the_source() {
        let run = run_moves_with(
            &["db-data"],
            mock("slop"),
            mock("slim").rejecting_apply(crate::storage::MOVE_TARGET_ANNOTATION),
            MockTransfer::default(),
        )
        .await;
        assert_stayed(&run);
        assert!(run.transfer.sent().is_empty());
        assert_eq!(
            ops_of(&run.slop),
            ["remove_resource_by_manifest pod", "apply_resource pod"]
        );
    }

    #[tokio::test]
    async fn move_whose_transfer_fails_restarts_on_the_source() {
        let run = run_moves_with(
            &["db-data"],
            mock("slop"),
            mock("slim"),
            MockTransfer {
                fail_send: vec!["db-data".into()],
                ..Default::default()
            },
        )
        .await;
        assert_stayed(&run);
        let err = run.result.failures()[0].error.clone().unwrap();
        assert!(
            err.contains("connection reset") && err.contains("runs on slop again"),
            "{err}"
        );
        assert_eq!(
            ops_of(&run.slop),
            ["remove_resource_by_manifest pod", "apply_resource pod"]
        );
        // only the move-target mark reached the target; no pod
        assert_eq!(ops_of(&run.slim), ["apply_resource move-target"]);
    }

    #[tokio::test]
    async fn move_whose_pod_cant_start_on_the_target_restarts_on_the_source() {
        let run = run_moves_with(
            &["db-data"],
            mock("slop"),
            mock("slim").rejecting_apply("kind: Pod"),
            MockTransfer::default(),
        )
        .await;
        assert_stayed(&run);
        assert_eq!(run.transfer.sent(), ["skate-web_db-data"]);
        assert_eq!(
            ops_of(&run.slop),
            ["remove_resource_by_manifest pod", "apply_resource pod"]
        );
    }

    #[tokio::test]
    async fn move_whose_home_switch_fails_everywhere_is_reported() {
        let run = run_moves_with(
            &["db-data"],
            mock("slop").rejecting_apply("skate.io/stale-copies"),
            mock("slim").rejecting_apply("skate.io/stale-copies"),
            MockTransfer::default(),
        )
        .await;
        let failures = run.result.failures();
        assert_eq!(failures.len(), 1, "{:?}", run.result.placements);
        let err = failures[0].error.clone().unwrap();
        assert!(err.contains("recording its new home node failed"), "{err}");
    }

    #[tokio::test]
    async fn moves_run_one_by_one_past_failures_and_a_rerun_plans_only_the_failed_one() {
        let claims = ["d1", "d2", "d3"];
        let mut run = run_moves_with(
            &claims,
            mock("slop"),
            mock("slim"),
            MockTransfer {
                fail_send: vec!["d2".into()],
                ..Default::default()
            },
        )
        .await;
        let m = moves(&run.result);
        assert_eq!(m.len(), 3, "{:?}", run.result.placements);
        let failed: Vec<_> = m
            .iter()
            .filter(|o| o.error.is_some())
            .map(|o| o.volume_move.as_ref().unwrap().claims[0].clone())
            .collect();
        assert_eq!(failed, ["d2"]);
        // the transfers ran in order, after every other operation
        assert_eq!(run.transfer.sent(), ["skate-web_d1", "skate-web_d3"]);
        let slim = ops_of(&run.slim);
        let first_move = slim
            .iter()
            .position(|o| o == "apply_resource move-target")
            .unwrap();
        assert!(
            slim[..first_move].iter().all(|o| o == "apply_resource pvc"),
            "{slim:?}"
        );

        mark_running(&mut run.state);
        let yaml = claims
            .iter()
            .map(|c| pod_yaml(&format!("db-{c}"), "busybox", &[c]))
            .join("---\n");
        let again = dry_apply(&mut run.state, &yaml).await;
        let m = moves(&again);
        assert_eq!(m.len(), 1, "{:?}", again.placements);
        assert_eq!(m[0].volume_move.as_ref().unwrap().claims, ["d2"]);
    }

    #[test]
    fn measured_rate_is_bytes_per_second() {
        use crate::volume_move::measured_rate;
        use std::time::Duration;
        assert_eq!(measured_rate(10 * MIB, Duration::from_secs(4)), 2_621_440);
        assert_eq!(measured_rate(1000, Duration::from_millis(500)), 2000);
        // never divides by zero
        assert_eq!(measured_rate(5, Duration::ZERO), 5000);
    }

    #[tokio::test]
    async fn a_measured_rate_feeds_the_next_estimate() {
        let mut state = movable_state(&["db-data"], SKATE_MOVABLE_CLASS, None);
        for n in ["slop", "slim"] {
            let node = state.nodes.iter_mut().find(|x| x.node_name == n).unwrap();
            let resources = &mut node
                .host_info
                .as_mut()
                .unwrap()
                .system_info
                .as_mut()
                .unwrap()
                .resources;
            resources.clear();
        }
        // 1 MiB recorded as moving at 512 KiB/s from slop to slim: 2s
        let mut r = fixed_up(
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {name: db-data, namespace: web}\nspec:\n  storageClassName: skate-movable\n  resources: {requests: {storage: 1Mi}}\n",
        )
        .remove(0);
        let SupportedResources::PersistentVolumeClaim(p) = &mut r else {
            unreachable!()
        };
        set_annotation(p, UID_BASE_ANNOTATION, BASE.to_string());
        set_annotation(p, HOME_NODE_ANNOTATION, "slop".into());
        crate::storage::set_move_rate(p, "slop", "slim", 512 * 1024);
        p.metadata.generation = Some(1);
        hash_k8s_resource(p);
        for n in ["slop", "slim"] {
            with_record(
                &mut state,
                n,
                crate::object_list_item::ObjectListItem::try_from(&r).unwrap(),
            );
        }
        running_pod(&mut state, "db", &["db-data"]).await;
        cordon(&mut state, "slop");
        let result = dry_apply(&mut state, &pod_yaml("db", "busybox", &["db-data"])).await;
        let m = moves(&result);
        assert_eq!(m.len(), 1, "{:?}", result.placements);
        assert_eq!(m[0].volume_move.as_ref().unwrap().estimate_secs, 2);
    }

    #[tokio::test]
    async fn probed_node_rates_feed_an_unmeasured_estimate() {
        let mut state = movable_state(&["db-data"], SKATE_MOVABLE_CLASS, None);
        for n in ["slop", "slim"] {
            let node = state.nodes.iter_mut().find(|x| x.node_name == n).unwrap();
            node.host_info
                .as_mut()
                .unwrap()
                .system_info
                .as_mut()
                .unwrap()
                .resources
                .clear();
        }
        let mut r = fixed_up(
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {name: db-data, namespace: web}\nspec:\n  storageClassName: skate-movable\n  resources: {requests: {storage: 1Mi}}\n",
        )
        .remove(0);
        let SupportedResources::PersistentVolumeClaim(p) = &mut r else {
            unreachable!()
        };
        set_annotation(p, UID_BASE_ANNOTATION, BASE.to_string());
        set_annotation(p, HOME_NODE_ANNOTATION, "slop".into());
        p.metadata.generation = Some(1);
        hash_k8s_resource(p);
        for n in ["slop", "slim"] {
            with_record(
                &mut state,
                n,
                crate::object_list_item::ObjectListItem::try_from(&r).unwrap(),
            );
        }
        // slop is fast, slim is on 256 KiB/s Wi-Fi: 1 MiB takes 4s
        state.node_rates = BTreeMap::from([
            ("slop".to_string(), 100 * 1024 * 1024),
            ("slim".to_string(), 256 * 1024),
        ]);
        running_pod(&mut state, "db", &["db-data"]).await;
        cordon(&mut state, "slop");
        let result = dry_apply(&mut state, &pod_yaml("db", "busybox", &["db-data"])).await;
        let m = moves(&result);
        assert_eq!(m.len(), 1, "{:?}", result.placements);
        assert_eq!(m[0].volume_move.as_ref().unwrap().estimate_secs, 4);
    }

    #[tokio::test]
    async fn stale_copy_is_removed_from_its_node_and_the_record() {
        let mut run = run_moves_with(
            &["db-data"],
            mock("slop"),
            mock("slim"),
            MockTransfer::default(),
        )
        .await;
        assert!(run.result.failures().is_empty());
        let (slop, slim) = (mock("slop"), mock("slim"));
        let conns = NodeClients {
            clients: vec![Box::new(slop.clone()), Box::new(slim.clone())],
        };
        let session = crate::admin_session::testing::ScriptedPrompt::new(&[]).session();
        let admin = session.cluster("test");

        // the home node's copy isn't stale, and slim has none
        let err = crate::volume_move::remove_stale_copy(
            &conns,
            admin,
            &mut run.state,
            "web",
            "db-data",
            "slim",
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("no stale copy on node slim"),
            "{err}"
        );

        crate::volume_move::remove_stale_copy(
            &conns,
            admin,
            &mut run.state,
            "web",
            "db-data",
            "slop",
        )
        .await
        .unwrap();
        assert_eq!(
            slop.calls()[0],
            (
                "remove_resource".to_string(),
                "persistentvolumeclaim db-data web".to_string()
            )
        );
        assert_eq!(ops_of(&slop)[1..], ["apply_resource pvc"]);
        assert_eq!(ops_of(&slim), ["apply_resource pvc"]);
        for node in ["slop", "slim"] {
            let r = &records(&run.state, node)[0];
            assert!(crate::storage::pvc_stale_copies(r).is_empty(), "{node}");
            assert_eq!(pvc_home_node(r), Some("slim"));
        }
        let err = crate::volume_move::remove_stale_copy(
            &conns,
            admin,
            &mut run.state,
            "web",
            "db-data",
            "slop",
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("no stale copy on node slop"),
            "{err}"
        );
    }

    fn kinds_and_names(objects: &[SupportedResources]) -> Vec<(String, String)> {
        objects
            .iter()
            .map(|o| (o.to_string(), o.name().name))
            .collect()
    }

    const DEPLOYMENT_A: &str =
        "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: a\n  namespace: ns\n";
    const DEPLOYMENT_B: &str =
        "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: b\n  namespace: ns\n";
    const SECRET: &str = "apiVersion: v1\nkind: Secret\nmetadata:\n  name: s\n  namespace: ns\n";
    const PVC: &str =
        "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata:\n  name: data\n  namespace: ns\n";
    const STORAGE_CLASS: &str = "apiVersion: storage.k8s.io/v1\nkind: StorageClass\nmetadata:\n  name: fast\nprovisioner: skate.io/local\n";

    #[test]
    fn apply_order_puts_secrets_before_workloads() {
        let objects = fixed_up(&[DEPLOYMENT_A, SECRET].join("---\n"));
        let ordered = kinds_and_names(&apply_order(objects));
        assert_eq!(ordered[0].0, "Secret");
        assert_eq!(ordered[1].0, "Deployment");
    }

    const CONFIGMAP: &str =
        "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: conf\n  namespace: ns\ndata: {A: b}\n";

    #[test]
    fn apply_order_puts_configmaps_before_workloads() {
        let objects = fixed_up(&[DEPLOYMENT_A, CONFIGMAP].join("---\n"));
        let ordered = kinds_and_names(&apply_order(objects));
        assert_eq!(ordered[0].0, "ConfigMap");
        assert_eq!(ordered[1].0, "Deployment");
    }

    /// The operation planned for `configmap` on each node, by node name.
    fn configmap_ops(
        nodes: Vec<NodeState>,
        configmap: &SupportedResources,
    ) -> BTreeMap<String, OpType> {
        let SupportedResources::ConfigMap(c) = configmap else {
            panic!("expected a configmap")
        };
        let state = ClusterState {
            cluster_name: "test".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes,
        };
        DefaultScheduler::plan_configmap(&state, c)
            .actions
            .into_values()
            .flatten()
            .map(|a| (a.node.unwrap().node_name, a.operation))
            .collect()
    }

    /// `name` holding `configmap` as the scheduler stored it (hashed).
    fn node_with_configmap(name: &str, configmap: &SupportedResources) -> NodeState {
        node_with_configmap_at(name, configmap, 1)
    }

    /// `name` holding `configmap` at `generation`, as the scheduler stored it (hashed).
    fn node_with_configmap_at(
        name: &str,
        configmap: &SupportedResources,
        generation: i64,
    ) -> NodeState {
        let SupportedResources::ConfigMap(c) = configmap else {
            panic!("expected a configmap")
        };
        let mut c = c.clone();
        c.metadata.generation = Some(generation);
        let hash = hash_k8s_resource(&mut c);
        let mut node = test_helpers::objects::node_state(name);
        let si = node
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap();
        si.resources = vec![crate::object_list_item::ObjectListItem {
            resource_type: ResourceType::ConfigMap,
            name: "conf.ns".into(),
            manifest_hash: hash,
            manifest: Some(serde_yaml::to_value(&c).unwrap()),
            generation,
            ..Default::default()
        }];
        node
    }

    /// The generation of `configmap` as planned onto `nodes`, and the operation on each node.
    fn planned_configmap(
        nodes: Vec<NodeState>,
        configmap: &SupportedResources,
    ) -> (i64, BTreeMap<String, OpType>) {
        let SupportedResources::ConfigMap(c) = configmap else {
            panic!("expected a configmap")
        };
        let plan = DefaultScheduler::plan_configmap(&cluster_of(nodes), c);
        let ops: Vec<_> = plan.actions.into_values().flatten().collect();
        let SupportedResources::ConfigMap(planned) = &ops[0].resource else {
            panic!("expected a configmap")
        };
        let generation = planned.metadata.generation.unwrap();
        let ops = ops
            .into_iter()
            .map(|a| (a.node.unwrap().node_name, a.operation))
            .collect();
        (generation, ops)
    }

    /// A node catching up on a copy the others hold unchanged gets their generation, not a
    /// newer one that would leave them looking a generation behind.
    #[test]
    fn unchanged_configmap_keeps_its_generation_on_a_node_catching_up() {
        let cm = fixed_up(CONFIGMAP).remove(0);
        let (generation, ops) = planned_configmap(
            vec![
                node_with_configmap_at("node-1", &cm, 3),
                test_helpers::objects::node_state("node-2"),
            ],
            &cm,
        );
        assert_eq!(generation, 3);
        assert_eq!(
            ops,
            BTreeMap::from([
                ("node-1".to_string(), OpType::Unchanged),
                ("node-2".to_string(), OpType::Create),
            ])
        );
    }

    #[test]
    fn re_created_configmap_starts_above_its_tombstone() {
        let cm = fixed_up(CONFIGMAP).remove(0);
        let mut deleted_on = test_helpers::objects::node_state("node-1");
        deleted_on
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .tombstones
            .push(crate::skatelet::database::tombstone::Tombstone {
                resource_type: ResourceType::ConfigMap,
                namespace: "ns".to_string(),
                name: "conf".to_string(),
                generation: 6,
                deleted_at: chrono::Utc::now(),
                deleted_by: "ci".to_string(),
            });
        let mut state = cluster_of(vec![deleted_on, node_with_configmap_at("node-2", &cm, 5)]);
        let plan = DefaultScheduler::plan(&mut state, &cm, false).unwrap();
        let ops: Vec<_> = plan.actions.into_values().flatten().collect();
        assert_eq!(ops.len(), 2);
        for mut op in ops {
            assert_ne!(op.operation, OpType::Unchanged);
            assert_eq!(op.resource.metadata_mut().generation, Some(7));
        }
    }

    #[test]
    fn diverged_configmap_converges_at_its_generation() {
        let cm = fixed_up(CONFIGMAP).remove(0);
        let other = fixed_up(&CONFIGMAP.replace("{A: b}", "{A: c}")).remove(0);
        for (applied, unchanged, clobbered) in
            [(&cm, "node-1", "node-2"), (&other, "node-2", "node-1")]
        {
            let (generation, ops) = planned_configmap(
                vec![
                    node_with_configmap_at("node-1", &cm, 3),
                    node_with_configmap_at("node-2", &other, 3),
                ],
                applied,
            );
            assert_eq!(generation, 3);
            assert_eq!(
                ops,
                BTreeMap::from([
                    (unchanged.to_string(), OpType::Unchanged),
                    (clobbered.to_string(), OpType::Clobber),
                ])
            );
        }
    }

    #[test]
    fn diverged_configmap_converges_past_a_copy_without_a_hash() {
        let cm = fixed_up(CONFIGMAP).remove(0);
        let other = fixed_up(&CONFIGMAP.replace("{A: b}", "{A: c}")).remove(0);
        let mut unhashed = node_with_configmap_at("node-0", &cm, 3);
        unhashed
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources[0]
            .manifest_hash = String::new();
        for (applied, unchanged) in [(&cm, "node-1"), (&other, "node-2")] {
            let (generation, ops) = planned_configmap(
                vec![
                    unhashed.clone(),
                    node_with_configmap_at("node-1", &cm, 3),
                    node_with_configmap_at("node-2", &other, 3),
                ],
                applied,
            );
            assert_eq!(generation, 3);
            assert_eq!(ops[unchanged], OpType::Unchanged, "{ops:?}");
        }
    }

    #[test]
    fn new_content_over_diverged_configmap_gets_the_next_generation() {
        let cm = fixed_up(CONFIGMAP).remove(0);
        let other = fixed_up(&CONFIGMAP.replace("{A: b}", "{A: c}")).remove(0);
        let third = fixed_up(&CONFIGMAP.replace("{A: b}", "{A: d}")).remove(0);
        let (generation, ops) = planned_configmap(
            vec![
                node_with_configmap_at("node-1", &cm, 3),
                node_with_configmap_at("node-2", &other, 3),
            ],
            &third,
        );
        assert_eq!(generation, 4);
        assert!(ops.values().all(|op| *op == OpType::Clobber));
    }

    #[test]
    fn changed_configmap_gets_the_next_generation() {
        let cm = fixed_up(CONFIGMAP).remove(0);
        let changed = fixed_up(&CONFIGMAP.replace("{A: b}", "{A: c}")).remove(0);
        let (generation, _) = planned_configmap(
            vec![
                node_with_configmap_at("node-1", &cm, 3),
                node_with_configmap_at("node-2", &cm, 2),
            ],
            &changed,
        );
        assert_eq!(generation, 4);
    }

    /// A record copied to a new node (planned against that node alone) keeps the
    /// generation it came with.
    #[test]
    fn configmap_new_to_the_cluster_keeps_its_incoming_generation() {
        let mut cm = fixed_up(CONFIGMAP).remove(0);
        let node = || vec![test_helpers::objects::node_state("node-1")];
        assert_eq!(planned_configmap(node(), &cm).0, 1);
        cm.metadata_mut().generation = Some(5);
        assert_eq!(planned_configmap(node(), &cm).0, 5);
    }

    #[test]
    fn configmap_goes_to_every_schedulable_node() {
        let cm = fixed_up(CONFIGMAP).remove(0);
        let ops = configmap_ops(
            vec![
                test_helpers::objects::node_state("node-1"),
                test_helpers::objects::node_state("node-2"),
            ],
            &cm,
        );
        assert_eq!(
            ops,
            BTreeMap::from([
                ("node-1".to_string(), OpType::Create),
                ("node-2".to_string(), OpType::Create),
            ])
        );
    }

    /// A CronJob printed by `get -o yaml` and applied again is unchanged.
    #[test]
    fn a_cronjob_printed_by_get_applies_again_unchanged() {
        let yaml = "apiVersion: batch/v1\nkind: CronJob\nmetadata: {name: backup, namespace: web, labels: {app: backup}}\nspec:\n  schedule: \"* * * * *\"\n  jobTemplate:\n    spec:\n      template:\n        metadata: {labels: {app: backup}}\n        spec:\n          containers:\n          - name: app\n            image: busybox\n            env:\n            - name: PW\n              valueFrom: {secretKeyRef: {name: db, key: pw}}\n";
        let empty = cluster_of(vec![test_helpers::objects::node_state("node-1")]);
        let SupportedResources::CronJob(cron) = fixed_up(yaml).remove(0) else {
            unreachable!()
        };
        // what the node stores: the planned CronJob
        let plan = DefaultScheduler::plan_cronjob(&empty, &cron).unwrap();
        let stored = plan
            .actions
            .values()
            .flatten()
            .next()
            .unwrap()
            .resource
            .clone();
        let mut item = crate::object_list_item::ObjectListItem::try_from(&stored).unwrap();
        let manifest = crate::api::manifest::to_manifest(&stored).unwrap();
        item.manifest = Some(manifest.clone());
        let mut node = test_helpers::objects::node_state("node-1");
        node.host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources = vec![item];
        let state = cluster_of(vec![node]);

        let printed = crate::api::manifest::printable_record(&manifest);
        let SupportedResources::CronJob(again) = SupportedResources::try_from(&printed)
            .unwrap()
            .fixup()
            .unwrap()
        else {
            unreachable!()
        };
        let ops: Vec<_> = DefaultScheduler::plan_cronjob(&state, &again)
            .unwrap()
            .actions
            .into_values()
            .flatten()
            .map(|op| op.operation)
            .collect();
        assert_eq!(ops, [OpType::Unchanged]);
    }

    #[test]
    fn configmap_unchanged_clobbered_or_removed_from_cordoned_nodes() {
        let cm = fixed_up(CONFIGMAP).remove(0);
        let changed = fixed_up(&CONFIGMAP.replace("{A: b}", "{A: c}")).remove(0);

        let mut cordoned = node_with_configmap("node-3", &cm);
        cordoned
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .cordoned = true;
        let mut cordoned_empty = test_helpers::objects::node_state("node-4");
        cordoned_empty
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .cordoned = true;
        let nodes = vec![
            node_with_configmap("node-1", &cm),
            node_with_configmap("node-2", &changed),
            cordoned,
            cordoned_empty,
        ];
        assert_eq!(
            configmap_ops(nodes, &cm),
            BTreeMap::from([
                ("node-1".to_string(), OpType::Unchanged),
                ("node-2".to_string(), OpType::Clobber),
                ("node-3".to_string(), OpType::Delete),
            ])
        );
    }

    #[test]
    fn apply_order_is_stable_within_a_rank() {
        let objects = fixed_up(&[DEPLOYMENT_B, DEPLOYMENT_A].join("---\n"));
        let names: Vec<_> = kinds_and_names(&apply_order(objects))
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(names, vec!["b", "a"]);
    }

    #[test]
    fn apply_order_puts_storage_class_and_pvc_first() {
        let objects = fixed_up(&[DEPLOYMENT_A, SECRET, PVC, STORAGE_CLASS].join("---\n"));
        let kinds: Vec<_> = kinds_and_names(&apply_order(objects))
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(
            kinds,
            vec![
                "StorageClass",
                "PersistentVolumeClaim",
                "Secret",
                "Deployment"
            ]
        );
    }

    /// CronJobs mounting PVCs (openspec change `cronjob-pvcs`).
    mod cronjob_pvcs {
        use super::*;

        fn cron_yaml(image: &str, claims: &[&str]) -> String {
            let volumes: String = claims
                .iter()
                .map(|c| {
                    format!(
                        "          - {{name: {c}, persistentVolumeClaim: {{claimName: {c}}}}}\n"
                    )
                })
                .collect();
            format!(
                "apiVersion: batch/v1\nkind: CronJob\nmetadata: {{name: backup, namespace: web}}\nspec:\n  schedule: '0 * * * *'\n  jobTemplate:\n    spec:\n      template:\n        spec:\n          containers:\n          - {{name: job, image: {image}}}\n          volumes:\n{volumes}"
            )
        }

        fn template(cron: &CronJob) -> PodTemplateSpec {
            cron.spec
                .clone()
                .unwrap()
                .job_template
                .spec
                .unwrap()
                .template
        }

        /// The CronJobs a plan creates, with their node.
        fn created_crons(result: &ScheduleResult) -> Vec<(CronJob, String)> {
            result
                .placements
                .iter()
                .filter(|op| op.error.is_none() && op.operation == OpType::Create)
                .filter_map(|op| match (&op.resource, &op.node) {
                    (SupportedResources::CronJob(c), Some(n)) => {
                        Some((c.clone(), n.node_name.clone()))
                    }
                    _ => None,
                })
                .collect()
        }

        fn homed_state(home: &str) -> ClusterState {
            let mut state = pvc_state(&["node-1", "node-2"]);
            for n in ["node-1", "node-2"] {
                with_record(
                    &mut state,
                    n,
                    pvc_record_item("data", "web", BASE, Some(home)),
                );
            }
            state
        }

        #[tokio::test]
        async fn cronjob_claim_gets_an_implicit_pvc_and_is_bound_to_its_volume() {
            let mut state = pvc_state(&["node-1", "node-2"]);
            let result = dry_apply(&mut state, &cron_yaml("busybox", &["data"])).await;
            assert!(result.failures().is_empty(), "{:?}", result.failures());
            let record = &records(&state, "node-1")[0];
            assert_eq!(record.metadata.name.as_deref(), Some("data"));
            let crons = created_crons(&result);
            assert_eq!(crons.len(), 1, "{:?}", result.placements);
            let t = template(&crons[0].0);
            assert_eq!(
                claim_names_of(&Pod {
                    spec: t.spec.clone(),
                    ..Default::default()
                }),
                ["skate-web_data"]
            );
            let labels = t.metadata.unwrap().labels.unwrap();
            assert_eq!(
                labels.get("pvc.skate.io/data").map(String::as_str),
                Some("true")
            );
            assert_eq!(
                labels.get(UID_BASE_LABEL).cloned(),
                pvc_uid_base(record).map(|b| b.to_string())
            );
            // the first create gives the PVC its home node, on every node
            for n in ["node-1", "node-2"] {
                assert_eq!(
                    pvc_home_node(&records(&state, n)[0]),
                    Some(crons[0].1.as_str())
                );
            }
        }

        #[tokio::test]
        async fn cronjob_mounting_pvcs_with_different_bases_is_refused() {
            let mut state = pvc_state(&["node-1"]);
            with_record(
                &mut state,
                "node-1",
                pvc_record_item("a", "web", BASE, None),
            );
            with_record(
                &mut state,
                "node-1",
                pvc_record_item("b", "web", BASE + crate::storage::UID_BLOCK, None),
            );
            let result = dry_apply(&mut state, &cron_yaml("busybox", &["a", "b"])).await;
            let failures = result.failures();
            assert_eq!(failures.len(), 1, "{:?}", result.placements);
            assert!(
                failures[0]
                    .error
                    .clone()
                    .unwrap()
                    .contains("different UID bases")
            );
            assert!(created_crons(&result).is_empty());
        }

        #[tokio::test]
        async fn edited_cronjob_is_recreated_on_its_home_node() {
            let mut state = homed_state("node-2");
            let first = dry_apply(&mut state, &cron_yaml("busybox", &["data"])).await;
            assert_eq!(created_crons(&first)[0].1, "node-2");
            let edited = dry_apply(&mut state, &cron_yaml("alpine", &["data"])).await;
            assert!(edited.failures().is_empty(), "{:?}", edited.failures());
            let crons = created_crons(&edited);
            assert_eq!(crons.len(), 1);
            assert_eq!(crons[0].1, "node-2");
            let unchanged = dry_apply(&mut state, &cron_yaml("alpine", &["data"])).await;
            assert!(
                created_crons(&unchanged).is_empty(),
                "{:?}",
                unchanged.placements
            );
        }

        #[tokio::test]
        async fn a_replanned_cronjob_record_with_a_claim_is_unchanged() {
            let mut state = homed_state("node-2");
            let first = dry_apply(&mut state, &cron_yaml("busybox", &["data"])).await;
            assert!(first.failures().is_empty(), "{:?}", first.failures());
            let again = replan_records(&mut state, &[ResourceType::CronJob]).await;
            assert_eq!(changes(&again), Vec::<String>::new());
        }

        #[tokio::test]
        async fn cronjob_with_a_cordoned_local_home_fails_and_plans_no_delete() {
            let mut state = homed_state("node-2");
            let first = dry_apply(&mut state, &cron_yaml("busybox", &["data"])).await;
            assert!(first.failures().is_empty());
            cordon(&mut state, "node-2");
            let SupportedResources::CronJob(cron) =
                fixed_up(&cron_yaml("alpine", &["data"])).remove(0)
            else {
                unreachable!()
            };
            let plan = DefaultScheduler::plan_cronjob(&state, &cron).unwrap();
            let ops = plan.actions.values().next().unwrap();
            assert_eq!(ops.len(), 1, "{ops:?}");
            assert_eq!(ops[0].operation, OpType::Info);
            let err = ops[0].error.clone().unwrap();
            assert!(
                err.contains("web/data lives on node node-2, which is cordoned"),
                "{err}"
            );
        }

        #[tokio::test]
        async fn pod_sharing_a_movable_pvc_with_a_cronjob_stays_home() {
            let mut state = movable_state(&["db-data"], "eager", Some("moveMargin: \"10\""));
            running_pod(&mut state, "db", &["db-data"]).await;
            let r = dry_apply(&mut state, &cron_yaml("busybox", &["db-data"])).await;
            assert!(r.failures().is_empty(), "{:?}", r.failures());
            busy(&mut state, "slop", 3);
            let result = dry_apply(&mut state, &pod_yaml("db", "alpine", &["db-data"])).await;
            assert!(result.failures().is_empty(), "{:?}", result.failures());
            assert!(moves(&result).is_empty(), "{:?}", result.placements);
            assert_eq!(created_pods(&result)[0].1, "slop");
        }

        #[tokio::test]
        async fn cronjob_moves_off_a_cordoned_home_with_its_run_active() {
            let mut state = movable_state(&["db-data"], SKATE_MOVABLE_CLASS, None);
            let r = dry_apply(&mut state, &cron_yaml("busybox", &["db-data"])).await;
            assert!(r.failures().is_empty(), "{:?}", r.failures());
            assert_eq!(created_crons(&r)[0].1, "slop");
            // an active run of the CronJob itself doesn't block its move
            let mut run = DefaultScheduler::cron_run_pod(&created_crons(&r)[0].0).unwrap();
            run.metadata.name = Some("crn-backup.web".into());
            state
                .reconcile_object_creation(&SupportedResources::Pod(run), "slop")
                .unwrap();
            mark_running(&mut state);
            cordon(&mut state, "slop");
            let result = dry_apply(&mut state, &cron_yaml("alpine", &["db-data"])).await;
            assert!(result.failures().is_empty(), "{:?}", result.failures());
            let m = moves(&result);
            assert_eq!(m.len(), 1, "{:?}", result.placements);
            assert!(matches!(m[0].resource, SupportedResources::CronJob(_)));
            let mv = m[0].volume_move.as_ref().unwrap();
            assert_eq!((mv.source.as_str(), mv.target.as_str()), ("slop", "slim"));
            assert!(matches!(mv.stop, Some(Stop::CronJob(_))), "{:?}", mv.stop);
            // the move suspends and removes it itself: no separate delete or create
            assert!(created_crons(&result).is_empty(), "{:?}", result.placements);
            assert!(
                result
                    .placements
                    .iter()
                    .all(|o| o.operation != OpType::Delete),
                "{:?}",
                result.placements
            );
        }

        #[test]
        fn daemonset_claims_are_warned_about() {
            let SupportedResources::DaemonSet(ds) = fixed_up("apiVersion: apps/v1\nkind: DaemonSet\nmetadata: {name: agent, namespace: web}\nspec:\n  selector: {}\n  template:\n    spec:\n      containers:\n      - {name: app, image: busybox}\n      volumes:\n      - {name: data, persistentVolumeClaim: {claimName: data}}\n").remove(0) else {
                unreachable!()
            };
            let w = DefaultScheduler::daemonset_claim_warnings(&ds);
            assert_eq!(w.len(), 1);
            assert!(
                w[0].contains("DaemonSet web/agent mounts claim data"),
                "{}",
                w[0]
            );
        }

        /// CronJob `backup` mounting `db-data` runs on `slop`, which is then cordoned, and
        /// is applied again for real with `slop`/`slim` mock clients.
        async fn move_cronjob(
            slop: crate::test_helpers::ssh_mocks::MockNodeClient,
            slim: crate::test_helpers::ssh_mocks::MockNodeClient,
            transfer: MockTransfer,
        ) -> MoveRun {
            let mut state = movable_state(&["db-data"], SKATE_MOVABLE_CLASS, None);
            let yaml = cron_yaml("busybox", &["db-data"]);
            let r = dry_apply(&mut state, &yaml).await;
            assert!(r.failures().is_empty(), "{:?}", r.failures());
            cordon(&mut state, "slop");
            let conns = NodeClients {
                clients: vec![Box::new(slop.clone()), Box::new(slim.clone())],
            };
            let transfer = Arc::new(transfer);
            let result = dry_run_scheduler()
                .with_volume_transfer(transfer.clone())
                .schedule(&conns, &mut state, fixed_up(&yaml), false)
                .await
                .unwrap();
            MoveRun {
                result,
                state,
                slop,
                slim,
                transfer,
            }
        }

        fn cron_ops(c: &crate::test_helpers::ssh_mocks::MockNodeClient) -> Vec<String> {
            c.calls()
                .into_iter()
                .map(|(op, m)| {
                    let what = if m.contains("kind: CronJob") {
                        if m.contains("suspend: true") {
                            "suspended-cronjob"
                        } else {
                            "cronjob"
                        }
                    } else if m.contains(crate::storage::MOVE_TARGET_ANNOTATION) {
                        "move-target"
                    } else if m.contains("kind: PersistentVolumeClaim") {
                        "pvc"
                    } else {
                        "other"
                    };
                    format!("{op} {what}")
                })
                .collect()
        }

        #[tokio::test]
        async fn cronjob_move_suspends_copies_removes_and_creates() {
            let run = move_cronjob(mock("slop"), mock("slim"), MockTransfer::default()).await;
            assert!(
                run.result.failures().is_empty(),
                "{:?}",
                run.result.failures()
            );
            assert_eq!(run.transfer.sent(), ["skate-web_db-data"]);
            assert_eq!(
                cron_ops(&run.slop),
                [
                    "apply_resource suspended-cronjob",
                    "remove_resource_by_manifest cronjob",
                    "apply_resource pvc"
                ]
            );
            assert_eq!(
                cron_ops(&run.slim),
                [
                    "apply_resource move-target",
                    "apply_resource cronjob",
                    "apply_resource pvc"
                ]
            );
            for node in ["slop", "slim"] {
                assert_eq!(pvc_home_node(&records(&run.state, node)[0]), Some("slim"));
            }
        }

        #[tokio::test]
        async fn failed_cronjob_copy_resumes_it_on_the_source() {
            let run = move_cronjob(
                mock("slop"),
                mock("slim"),
                MockTransfer {
                    fail_send: vec!["db-data".into()],
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(
                run.result.failures().len(),
                1,
                "{:?}",
                run.result.placements
            );
            assert_eq!(
                cron_ops(&run.slop),
                ["apply_resource suspended-cronjob", "apply_resource cronjob"]
            );
            for node in ["slop", "slim"] {
                assert_eq!(pvc_home_node(&records(&run.state, node)[0]), Some("slop"));
            }
        }

        #[tokio::test]
        async fn failed_cronjob_create_on_the_target_recreates_it_on_the_source() {
            let run = move_cronjob(
                mock("slop"),
                mock("slim").rejecting_apply("kind: CronJob"),
                MockTransfer::default(),
            )
            .await;
            assert_eq!(
                run.result.failures().len(),
                1,
                "{:?}",
                run.result.placements
            );
            assert_eq!(
                cron_ops(&run.slop),
                [
                    "apply_resource suspended-cronjob",
                    "remove_resource_by_manifest cronjob",
                    "apply_resource cronjob"
                ]
            );
            assert_eq!(pvc_home_node(&records(&run.state, "slop")[0]), Some("slop"));
        }
    }

    // ---- StatefulSets (openspec change `statefulsets`) ----

    fn sts_yaml(replicas: u32, image: &str, extra: &str) -> String {
        test_helpers::objects::statefulset_yaml("db", "web", replicas, extra)
            .replace("busybox", image)
    }

    /// The pod operations of a StatefulSet plan in plan order, as (operation, pod, gate),
    /// the gate written `<pod>` (ready) or `<pod>!` (gone).
    fn sts_ops(state: &mut ClusterState, yaml: &str) -> Vec<(OpType, String, String)> {
        let object = fixed_up(yaml).remove(0);
        let plan = DefaultScheduler::plan(state, &object, false).unwrap();
        assert_eq!(plan.actions.len(), 1, "{:?}", plan.actions.keys());
        plan.actions
            .into_values()
            .flatten()
            .filter(|op| matches!(op.resource, SupportedResources::Pod(_)))
            .map(|op| {
                let gate = match &op.gate {
                    Some(g) if g.ready => g.pod.name.clone(),
                    Some(g) => format!("{}!", g.pod.name),
                    None => String::new(),
                };
                (op.operation.clone(), op.resource.name().name, gate)
            })
            .collect()
    }

    /// A cluster running `replicas` pods of StatefulSet `web/db` with `image`.
    async fn running_sts(nodes: &[&str], replicas: u32, image: &str, extra: &str) -> ClusterState {
        let mut state = pvc_state(nodes);
        let result = dry_apply(&mut state, &sts_yaml(replicas, image, extra)).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        mark_running(&mut state);
        state
    }

    fn op(o: OpType, pod: &str, gate: &str) -> (OpType, String, String) {
        (o, pod.to_string(), gate.to_string())
    }

    #[tokio::test]
    async fn a_new_statefulset_creates_its_pods_in_order() {
        let mut state = pvc_state(&["node-1", "node-2"]);
        let ops = sts_ops(&mut state, &sts_yaml(3, "busybox", ""));
        assert_eq!(
            ops,
            [
                op(OpType::Create, "sts-db-0", ""),
                op(OpType::Create, "sts-db-1", "sts-db-0"),
                op(OpType::Create, "sts-db-2", "sts-db-1"),
            ]
        );
        let result = dry_apply(&mut state, &sts_yaml(3, "busybox", "")).await;
        let pods = created_pods(&result);
        assert_eq!(pods.len(), 3);
        let p = pods
            .iter()
            .map(|(p, _)| p)
            .find(|p| metadata_name(*p).name == "sts-db-1")
            .unwrap();
        let spec = p.spec.as_ref().unwrap();
        assert_eq!(spec.hostname.as_deref(), Some("db-1"));
        assert_eq!(spec.subdomain.as_deref(), Some("db"));
        let labels = p.metadata.labels.as_ref().unwrap();
        assert_eq!(labels["skate.io/statefulset"], "db");
        assert_eq!(labels["skate.io/replica"], "1");
        assert_eq!(p.metadata.name.as_deref(), Some("sts-db-1.web"));
    }

    #[tokio::test]
    async fn a_parallel_statefulset_has_no_gates() {
        let mut state = pvc_state(&["node-1"]);
        let ops = sts_ops(
            &mut state,
            &sts_yaml(2, "busybox", "  podManagementPolicy: Parallel\n"),
        );
        assert!(ops.iter().all(|(_, _, g)| g.is_empty()), "{ops:?}");
    }

    #[tokio::test]
    async fn a_host_network_statefulset_pod_keeps_the_node_hostname() {
        let mut state = pvc_state(&["node-1"]);
        let yaml = sts_yaml(1, "busybox", "").replace(
            "      containers:",
            "      hostNetwork: true\n      containers:",
        );
        let result = dry_apply(&mut state, &yaml).await;
        let (pod, _) = &created_pods(&result)[0];
        assert_eq!(pod.spec.as_ref().unwrap().hostname, None);
    }

    #[tokio::test]
    async fn scale_down_removes_the_highest_ordinals_one_at_a_time() {
        let mut state = running_sts(&["node-1"], 3, "busybox", "").await;
        let ops = sts_ops(&mut state, &sts_yaml(1, "busybox", ""));
        assert_eq!(
            ops,
            [
                op(OpType::Delete, "sts-db-2", ""),
                op(OpType::Delete, "sts-db-1", "sts-db-2!"),
                op(OpType::Unchanged, "sts-db-0", ""),
            ]
        );
    }

    #[tokio::test]
    async fn scale_up_waits_for_each_pod_below_even_an_unchanged_one() {
        let mut state = running_sts(&["node-1"], 1, "busybox", "").await;
        let ops = sts_ops(&mut state, &sts_yaml(3, "busybox", ""));
        assert_eq!(
            ops,
            [
                op(OpType::Create, "sts-db-1", "sts-db-0"),
                op(OpType::Create, "sts-db-2", "sts-db-1"),
                op(OpType::Unchanged, "sts-db-0", ""),
            ]
        );
    }

    #[tokio::test]
    async fn scale_up_with_an_image_change_creates_first_then_replaces_downwards() {
        let mut state = running_sts(&["node-1"], 1, "busybox", "").await;
        let ops = sts_ops(&mut state, &sts_yaml(3, "alpine", ""));
        assert_eq!(
            ops,
            [
                op(OpType::Create, "sts-db-1", "sts-db-0"),
                op(OpType::Create, "sts-db-2", "sts-db-1"),
                op(OpType::Delete, "sts-db-0", "sts-db-2"),
                op(OpType::Create, "sts-db-0", "sts-db-2"),
            ]
        );
    }

    #[tokio::test]
    async fn an_image_change_replaces_pods_from_the_highest_ordinal_down() {
        let mut state = running_sts(&["node-1"], 3, "busybox", "").await;
        let ops = sts_ops(&mut state, &sts_yaml(3, "alpine", ""));
        assert_eq!(
            ops,
            [
                op(OpType::Delete, "sts-db-2", ""),
                op(OpType::Create, "sts-db-2", ""),
                op(OpType::Delete, "sts-db-1", "sts-db-2"),
                op(OpType::Create, "sts-db-1", "sts-db-2"),
                op(OpType::Delete, "sts-db-0", "sts-db-1"),
                op(OpType::Create, "sts-db-0", "sts-db-1"),
            ]
        );
    }

    #[tokio::test]
    async fn a_partition_keeps_the_ordinals_below_it() {
        let extra = "  updateStrategy: {type: RollingUpdate, rollingUpdate: {partition: 2}}\n";
        let mut state = running_sts(&["node-1"], 3, "busybox", extra).await;
        let ops = sts_ops(&mut state, &sts_yaml(3, "alpine", extra));
        assert_eq!(
            ops,
            [
                op(OpType::Delete, "sts-db-2", ""),
                op(OpType::Create, "sts-db-2", ""),
                op(OpType::Unchanged, "sts-db-0", ""),
                op(OpType::Unchanged, "sts-db-1", ""),
            ]
        );
    }

    #[tokio::test]
    async fn on_delete_replaces_only_lost_pods() {
        let extra = "  updateStrategy: {type: OnDelete}\n";
        let mut state = running_sts(&["node-1"], 2, "busybox", extra).await;
        // the user removed pod 1
        for n in state.nodes.iter_mut() {
            if let Some(pods) = n
                .host_info
                .as_mut()
                .and_then(|h| h.system_info.as_mut())
                .and_then(|s| s.pods.as_mut())
            {
                pods.retain(|p| p.name != "sts-db-1.web");
            }
        }
        let ops = sts_ops(&mut state, &sts_yaml(2, "alpine", extra));
        assert_eq!(
            ops,
            [
                op(OpType::Create, "sts-db-1", "sts-db-0"),
                op(OpType::Unchanged, "sts-db-0", ""),
            ]
        );
    }

    #[tokio::test]
    async fn on_delete_keeps_a_starting_pod_and_repairs_an_unhealthy_one() {
        let extra = "  updateStrategy: {type: OnDelete}\n";
        for (health, replaced) in [("starting", false), ("unhealthy", true)] {
            let mut state = running_sts(&["node-1"], 2, "busybox", extra).await;
            for n in state.nodes.iter_mut() {
                for p in n
                    .host_info
                    .as_mut()
                    .and_then(|h| h.system_info.as_mut())
                    .and_then(|s| s.pods.as_mut())
                    .into_iter()
                    .flatten()
                    .filter(|p| p.name == "sts-db-1.web")
                {
                    p.containers = reported_pod(&p.name, Some(health)).containers;
                }
            }
            let ops = sts_ops(&mut state, &sts_yaml(2, "alpine", extra));
            let created = ops
                .iter()
                .any(|(o, pod, _)| *o == OpType::Create && pod == "sts-db-1");
            assert_eq!(created, replaced, "{health}: {ops:?}");
        }
    }

    #[tokio::test]
    async fn a_restarted_pod_is_replaced() {
        let mut state = running_sts(&["node-1"], 2, "busybox", "").await;
        // what `rollout restart` does to the pods
        for n in state.nodes.iter_mut() {
            for p in n
                .host_info
                .as_mut()
                .and_then(|h| h.system_info.as_mut())
                .and_then(|s| s.pods.as_mut())
                .into_iter()
                .flatten()
            {
                p.labels
                    .insert(SkateLabels::Hash.to_string(), String::new());
            }
        }
        let ops = sts_ops(&mut state, &sts_yaml(2, "busybox", ""));
        assert_eq!(
            ops,
            [
                op(OpType::Delete, "sts-db-1", ""),
                op(OpType::Create, "sts-db-1", ""),
                op(OpType::Delete, "sts-db-0", "sts-db-1"),
                op(OpType::Create, "sts-db-0", "sts-db-1"),
            ]
        );
    }

    #[tokio::test]
    async fn a_pod_on_a_cordoned_node_is_replaced_elsewhere() {
        let mut state = running_sts(&["node-1", "node-2"], 1, "busybox", "").await;
        let node = state
            .locate_pods("sts-db-0", "web")
            .first()
            .unwrap()
            .1
            .node_name
            .clone();
        cordon(&mut state, &node);
        let result = dry_apply(&mut state, &sts_yaml(1, "busybox", "")).await;
        let changes = pod_changes(&result);
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert_eq!(changes[0].0, OpType::Create);
        assert_ne!(changes[0].2, node);
        assert_eq!(changes[1], (OpType::Delete, "sts-db-0".to_string(), node));
    }

    const STS_CLAIMS: &str = "  volumeClaimTemplates:\n  - metadata: {name: data}\n    spec: {accessModes: [ReadWriteOnce], resources: {requests: {storage: 1Gi}}}\n";

    #[tokio::test]
    async fn claim_templates_make_one_pvc_per_ordinal_with_its_own_home() {
        let mut state = pvc_state(&["node-1", "node-2"]);
        let yaml = sts_yaml(2, "busybox", STS_CLAIMS);
        let result = dry_apply(&mut state, &yaml).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        for (pod, node) in created_pods(&result) {
            let n = &pod.metadata.labels.as_ref().unwrap()["skate.io/replica"];
            assert_eq!(
                claim_names_of(&pod),
                [format!("skate-web_data-db-{n}")],
                "{pod:?}"
            );
            for each in ["node-1", "node-2"] {
                let record = records(&state, each)
                    .into_iter()
                    .find(|r| r.metadata.name.as_deref() == Some(&format!("data-db-{n}")))
                    .unwrap_or_else(|| panic!("no data-db-{n} on {each}"));
                assert_eq!(pvc_home_node(&record), Some(node.as_str()));
                assert_eq!(
                    record.metadata.labels.as_ref().unwrap()["skate.io/statefulset"],
                    "db"
                );
            }
        }

        // applied again: the same records, no UID-base failure, nothing changes
        mark_running(&mut state);
        let again = dry_apply(&mut state, &yaml).await;
        assert!(again.failures().is_empty(), "{:?}", again.failures());
        assert!(pod_changes(&again).is_empty(), "{:?}", pod_changes(&again));
        assert_eq!(records(&state, "node-1").len(), 2);
    }

    #[tokio::test]
    async fn one_pod_s_claim_template_pvcs_share_a_uid_base() {
        let mut state = pvc_state(&["node-1"]);
        let claims = format!(
            "{STS_CLAIMS}  - metadata: {{name: logs}}\n    spec: {{accessModes: [ReadWriteOnce]}}\n"
        );
        let result = dry_apply(&mut state, &sts_yaml(2, "busybox", &claims)).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        for n in 0..2 {
            assert_eq!(
                uid_base_of(&state, &format!("data-db-{n}")),
                uid_base_of(&state, &format!("logs-db-{n}"))
            );
        }
        let again = dry_apply(&mut state, &sts_yaml(2, "busybox", &claims)).await;
        assert!(again.failures().is_empty(), "{:?}", again.failures());
    }

    #[tokio::test]
    async fn a_claim_the_template_mounts_directly_gets_a_volume_per_ordinal() {
        let mut state = pvc_state(&["node-1"]);
        let yaml = sts_yaml(2, "busybox", "").replace(
            "      containers:",
            "      volumes:\n      - {name: shared, persistentVolumeClaim: {claimName: shared}}\n      containers:",
        );
        let result = dry_apply(&mut state, &yaml).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        let mut volumes: Vec<_> = created_pods(&result)
            .iter()
            .flat_map(|(p, _)| claim_names_of(p))
            .collect();
        volumes.sort();
        assert_eq!(volumes, ["skate-web_shared_0", "skate-web_shared_1"]);
    }

    // ---- StatefulSet readiness gates (statefulsets design D5, D6) ----

    /// A pod `name` (podman name) as a node reports it: running, with one container whose
    /// health check reports `health`.
    fn reported_pod(
        name: &str,
        health: Option<&str>,
    ) -> crate::skatelet::system::podman::PodmanPodInfo {
        use crate::skatelet::system::podman::{
            ContainerRuntimeSpec, PodmanContainerInfo, PodmanPodInfo,
        };
        PodmanPodInfo {
            id: format!("id-{name}"),
            name: name.to_string(),
            status: PodmanPodStatus::Running,
            created: chrono::Local::now(),
            labels: Default::default(),
            containers: Some(vec![PodmanContainerInfo {
                id: format!("c-{name}"),
                names: format!("{name}-app"),
                status: "running".to_string(),
                restart_count: None,
                runtime: Some(ContainerRuntimeSpec {
                    health: health.map(str::to_string),
                    ..Default::default()
                }),
            }]),
        }
    }

    /// One node, `node-1`, whose info reports `pods`.
    fn gate_node(
        pods: Vec<crate::skatelet::system::podman::PodmanPodInfo>,
    ) -> (NodeClients, test_helpers::ssh_mocks::MockNodeClient) {
        let mut host = test_helpers::objects::node_state("node-1")
            .host_info
            .unwrap();
        host.system_info.as_mut().unwrap().pods = Some(pods);
        let client = test_helpers::ssh_mocks::MockNodeClient::new("node-1").with_host_info(host);
        let conns = NodeClients {
            clients: vec![Box::new(client.clone()) as Box<dyn NodeClient>],
        };
        (conns, client)
    }

    fn gated_scheduler() -> DefaultScheduler {
        dry_run_scheduler().with_ready_wait(
            std::time::Duration::from_millis(60),
            std::time::Duration::from_millis(10),
        )
    }

    /// (pod, error) of each pod operation of `result` that isn't unchanged.
    fn pod_outcomes(result: &ScheduleResult) -> Vec<(String, Option<String>)> {
        result
            .placements
            .iter()
            .filter(|o| matches!(o.resource, SupportedResources::Pod(_)))
            .filter(|o| o.operation != OpType::Unchanged)
            .map(|o| (o.resource.name().name, o.error.clone()))
            .collect()
    }

    /// The pods `client` was asked to create, in order.
    fn applied_pods(client: &test_helpers::ssh_mocks::MockNodeClient) -> Vec<String> {
        client
            .calls()
            .into_iter()
            .filter(|(call, m)| call == "apply_resource" && m.contains("kind: Pod"))
            .filter_map(|(_, m)| {
                m.lines()
                    .find_map(|l| l.trim().strip_prefix("skate.io/name: ").map(str::to_string))
            })
            .collect()
    }

    #[tokio::test]
    async fn a_gated_pod_starts_once_the_pod_below_is_ready() {
        let (conns, client) = gate_node(vec![reported_pod("sts-db-0.web", Some("healthy"))]);
        let mut state = pvc_state(&["node-1"]);
        let result = gated_scheduler()
            .schedule(
                &conns,
                &mut state,
                fixed_up(&sts_yaml(2, "busybox", "")),
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            pod_outcomes(&result),
            [
                ("sts-db-0".to_string(), None),
                ("sts-db-1".to_string(), None)
            ]
        );
        assert_eq!(applied_pods(&client), ["sts-db-0", "sts-db-1"]);
        // the readiness check asked for that pod only
        let info: Vec<_> = client
            .calls()
            .into_iter()
            .filter(|(c, _)| c == "get_node_system_info")
            .collect();
        assert!(!info.is_empty());
        assert!(info[0].1.contains("sts-db-0.web"), "{info:?}");
    }

    #[tokio::test]
    async fn a_pod_that_is_never_ready_stops_the_chain_but_not_other_objects() {
        let (conns, client) = gate_node(vec![reported_pod("sts-db-0.web", Some("starting"))]);
        let mut state = pvc_state(&["node-1"]);
        let mut objects = fixed_up(&sts_yaml(3, "busybox", ""));
        objects.extend(single_pod_deployments(1, None));
        let result = gated_scheduler()
            .schedule(&conns, &mut state, objects, false)
            .await
            .unwrap();
        let outcomes = pod_outcomes(&result);
        assert!(
            outcomes.contains(&("sts-db-0".to_string(), None)),
            "{outcomes:?}"
        );
        assert!(
            outcomes.contains(&(
                "sts-db-1".to_string(),
                Some("pod sts-db-0 not ready after 60ms".to_string())
            )),
            "{outcomes:?}"
        );
        assert!(
            outcomes.contains(&(
                "sts-db-2".to_string(),
                Some("waits for pod sts-db-1, which failed".to_string())
            )),
            "{outcomes:?}"
        );
        let applied = applied_pods(&client);
        assert!(applied.contains(&"dpl-app-01-0".to_string()), "{applied:?}");
        assert!(!applied.contains(&"sts-db-1".to_string()), "{applied:?}");
        assert!(result.check().is_err());
    }

    #[tokio::test]
    async fn an_unchanged_pod_that_is_not_ready_blocks_the_next_ordinal() {
        let mut state = running_sts(&["node-1"], 1, "busybox", "").await;
        let (conns, client) = gate_node(vec![reported_pod("sts-db-0.web", Some("unhealthy"))]);
        let result = gated_scheduler()
            .schedule(
                &conns,
                &mut state,
                fixed_up(&sts_yaml(2, "busybox", "")),
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            pod_outcomes(&result),
            [(
                "sts-db-1".to_string(),
                Some("pod sts-db-0 not ready after 60ms".to_string())
            )]
        );
        assert!(applied_pods(&client).is_empty());
    }

    #[tokio::test]
    async fn a_failed_pod_create_stops_the_chain() {
        let mut host = test_helpers::objects::node_state("node-1")
            .host_info
            .unwrap();
        host.system_info.as_mut().unwrap().pods = Some(vec![]);
        let client = test_helpers::ssh_mocks::MockNodeClient::new("node-1")
            .with_host_info(host)
            .rejecting_apply("sts-db-0");
        let conns = NodeClients {
            clients: vec![Box::new(client.clone()) as Box<dyn NodeClient>],
        };
        let mut state = pvc_state(&["node-1"]);
        let result = gated_scheduler()
            .schedule(
                &conns,
                &mut state,
                fixed_up(&sts_yaml(2, "busybox", "")),
                false,
            )
            .await
            .unwrap();
        let outcomes = pod_outcomes(&result);
        assert_eq!(outcomes.len(), 2, "{outcomes:?}");
        assert!(outcomes[0].1.is_some(), "{outcomes:?}");
        assert_eq!(
            outcomes[1],
            (
                "sts-db-1".to_string(),
                Some("waits for pod sts-db-0, which failed".to_string())
            )
        );
        assert!(!applied_pods(&client).contains(&"sts-db-1".to_string()));
    }

    #[tokio::test]
    async fn a_pod_that_cannot_be_placed_stops_the_chain() {
        let (conns, client) = gate_node(vec![]);
        let mut state = pvc_state(&["node-1"]);
        with_record(
            &mut state,
            "node-1",
            pvc_record_item("data-db-0", "web", BASE, Some("gone")),
        );
        let result = gated_scheduler()
            .schedule(
                &conns,
                &mut state,
                fixed_up(&sts_yaml(2, "busybox", STS_CLAIMS)),
                false,
            )
            .await
            .unwrap();
        let outcomes = pod_outcomes(&result);
        assert_eq!(outcomes.len(), 2, "{outcomes:?}");
        assert!(
            outcomes[0].1.as_ref().is_some_and(|e| e.contains("gone")),
            "{outcomes:?}"
        );
        assert_eq!(
            outcomes[1],
            (
                "sts-db-1".to_string(),
                Some("waits for pod sts-db-0, which failed".to_string())
            )
        );
        assert!(applied_pods(&client).is_empty());
    }

    #[test]
    fn readiness_follows_each_container_state() {
        use crate::scheduler::statefulset::pod_ready;
        assert!(pod_ready(&reported_pod("p.web", None)));
        assert!(pod_ready(&reported_pod("p.web", Some("healthy"))));
        assert!(!pod_ready(&reported_pod("p.web", Some("starting"))));
        assert!(!pod_ready(&reported_pod("p.web", Some("unhealthy"))));
        let mut exited = reported_pod("p.web", None);
        exited.containers.as_mut().unwrap()[0].status = "exited".into();
        assert!(!pod_ready(&exited));
        let mut stopped = reported_pod("p.web", None);
        stopped.status = PodmanPodStatus::Exited;
        assert!(!pod_ready(&stopped));
        let mut empty = reported_pod("p.web", None);
        empty.containers = Some(vec![]);
        assert!(!pod_ready(&empty));
    }

    // ---- review fixes ----

    #[tokio::test]
    async fn a_broken_pod_is_repaired_before_a_missing_one_above_it_is_created() {
        let mut state = running_sts(&["node-1"], 1, "busybox", "").await;
        for n in state.nodes.iter_mut() {
            for p in n
                .host_info
                .as_mut()
                .and_then(|h| h.system_info.as_mut())
                .and_then(|s| s.pods.as_mut())
                .into_iter()
                .flatten()
            {
                p.status = PodmanPodStatus::Exited;
            }
        }
        let ops = sts_ops(&mut state, &sts_yaml(2, "busybox", ""));
        assert_eq!(
            ops,
            [
                op(OpType::Delete, "sts-db-0", ""),
                op(OpType::Create, "sts-db-0", ""),
                op(OpType::Create, "sts-db-1", "sts-db-0"),
            ]
        );
    }

    #[tokio::test]
    async fn scale_down_runs_before_replacements() {
        let mut state = running_sts(&["node-1"], 4, "busybox", "").await;
        let ops = sts_ops(&mut state, &sts_yaml(2, "alpine", ""));
        assert_eq!(
            ops,
            [
                op(OpType::Delete, "sts-db-3", ""),
                op(OpType::Delete, "sts-db-2", "sts-db-3!"),
                op(OpType::Delete, "sts-db-1", "sts-db-2!"),
                op(OpType::Create, "sts-db-1", "sts-db-2!"),
                op(OpType::Delete, "sts-db-0", "sts-db-1"),
                op(OpType::Create, "sts-db-0", "sts-db-1"),
            ]
        );
    }

    #[tokio::test]
    async fn claim_templates_with_a_direct_implicit_claim_share_one_uid_base() {
        let mut state = pvc_state(&["node-1"]);
        let yaml = sts_yaml(2, "busybox", STS_CLAIMS).replace(
            "      containers:",
            "      volumes:\n      - {name: shared, persistentVolumeClaim: {claimName: shared}}\n      containers:",
        );
        let result = dry_apply(&mut state, &yaml).await;
        assert!(result.failures().is_empty(), "{:?}", result.failures());
        let base = uid_base_of(&state, "shared");
        assert_eq!(uid_base_of(&state, "data-db-0"), base);
        assert_eq!(uid_base_of(&state, "data-db-1"), base);
    }

    #[tokio::test]
    async fn a_failed_gate_stops_every_operation_of_its_pod() {
        let mut state = running_sts(&["node-1"], 2, "busybox", "").await;
        // the replacement of pod 1 never becomes ready
        let (conns, client) = gate_node(vec![reported_pod("sts-db-1.web", Some("starting"))]);
        let result = gated_scheduler()
            .schedule(
                &conns,
                &mut state,
                fixed_up(&sts_yaml(2, "alpine", "")),
                false,
            )
            .await
            .unwrap();
        let outcomes = pod_outcomes(&result);
        let not_ready = Some("pod sts-db-1 not ready after 60ms".to_string());
        assert_eq!(
            outcomes,
            [
                ("sts-db-1".to_string(), None),
                ("sts-db-1".to_string(), None),
                ("sts-db-0".to_string(), not_ready.clone()),
                ("sts-db-0".to_string(), not_ready),
            ]
        );
        assert_eq!(applied_pods(&client), ["sts-db-1"]);
        // one wait for the pod, not one for each operation
        let waits = client
            .calls()
            .iter()
            .filter(|(c, _)| c == "get_node_system_info")
            .count();
        assert!(waits <= 8, "{waits} readiness requests");
    }
}
