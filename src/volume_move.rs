//! Moving a pod's `skate-movable` volumes to another node (openspec change
//! `add-movable-storage-class`): the planned move, and how the CLI runs it.
use crate::admin_session::ClusterAdmin;
use crate::gateway_session::SignAnswer;
use crate::move_signer::{DeployKeySource, MoveSigner};
use crate::node_client::{DeployEndpoint, NodeClient, NodeClients};
use crate::scheduler::volume_locality::estimate_secs;
use crate::scheduler::{DefaultScheduler, ScheduledOperation, apply_on_node, remove_on_node};
use crate::skatelet::protocol::{
    Request, SendTarget, SendVolume, SignReply, SignRequest, VOLUME_SENT_EVENT, VOLUME_SIZE_EVENT,
};
use crate::state::state::ClusterState;
use crate::storage::{
    Compression, HOME_NODE_ANNOTATION, MOVE_TARGET_ANNOTATION, parse_volume_name, pvc_stale_copies,
    remove_annotation, set_annotation, set_move_rate, set_stale_copies,
};
use crate::supported_resources::SupportedResources;
use crate::util::hash_k8s_resource;
use anyhow::anyhow;
use async_trait::async_trait;
use k8s_openapi::api::batch::v1::CronJob;
use k8s_openapi::api::core::v1::Pod;
use std::error::Error;
use std::time::{Duration, Instant};

/// A planned move of the volumes of one pod, from the PVCs' home node to `target`.
/// The scheduler emits it as an `OpType::Move` operation whose resource is the pod to
/// start on the target (design D2, D3).
#[derive(Debug, Clone, PartialEq)]
pub struct VolumeMove {
    pub namespace: String,
    /// The PVCs whose home node changes.
    pub claims: Vec<String>,
    /// The podman volumes copied, one per claim the pod mounts.
    pub volumes: Vec<String>,
    pub source: String,
    pub target: String,
    /// Total size in bytes: the PVCs' requested sizes until the source measures the
    /// volumes (see [`VolumeMove::measured`]).
    pub size: u64,
    pub size_source: SizeSource,
    /// The expected transfer rate in bytes per second.
    pub rate: u64,
    pub estimate_secs: u64,
    pub compression: Compression,
    /// What runs on the source and is stopped before the copy.
    pub stop: Option<Stop>,
}

/// What a move stops on its source before copying (openspec cronjob-pvcs D6).
#[derive(Debug, Clone, PartialEq)]
pub enum Stop {
    /// A running pod: removed before the copy.
    Pod(Box<Pod>),
    /// A CronJob, as stored on the source: suspended before the copy, which also stops an
    /// active run, and removed after it, before the CronJob is created on the target.
    CronJob(Box<CronJob>),
}

impl Stop {
    /// The object on the source, for reconciling the cluster state.
    pub fn resource(&self) -> SupportedResources {
        match self {
            Stop::Pod(p) => SupportedResources::Pod((**p).clone()),
            Stop::CronJob(c) => SupportedResources::CronJob((**c).clone()),
        }
    }
}

/// Where a [`VolumeMove`]'s size comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeSource {
    /// Every PVC requests a size.
    Requested,
    /// Some PVC requests no size, so a default is counted for it.
    Assumed,
    /// The source node measured the volumes on disk.
    Measured,
}

impl VolumeMove {
    /// Takes `size` as measured on the source, and redoes the estimate from it.
    pub fn set_measured(&mut self, size: u64) {
        self.size = size;
        self.size_source = SizeSource::Measured;
        self.estimate_secs = estimate_secs(size, self.rate);
    }

    /// `web/db-data (1.0 GiB) from slop to slim, about 8m32s`
    pub fn describe(&self) -> String {
        let claims = self
            .claims
            .iter()
            .map(|c| format!("{}/{}", self.namespace, c))
            .collect::<Vec<_>>()
            .join(", ");
        let size = match self.size_source {
            SizeSource::Requested => human_bytes(self.size),
            SizeSource::Assumed => format!("size unknown, assuming {}", human_bytes(self.size)),
            SizeSource::Measured => format!("{} used", human_bytes(self.size)),
        };
        format!(
            "PersistentVolumeClaim {} ({}) from {} to {}, about {}",
            claims,
            size,
            self.source,
            self.target,
            human_duration(self.estimate_secs)
        )
    }
}

/// Copies a move's volumes from its source node directly to its target (design D2,
/// D5). The data never passes through the CLI host.
#[async_trait]
pub trait VolumeTransfer: Send + Sync {
    /// Checks that the move can run, eg that the source can reach the target, before
    /// the pod is stopped. A failure here leaves everything as it was. Returns the
    /// volumes' total size on disk, if the source could measure it.
    async fn check(&self, conns: &NodeClients, mv: &VolumeMove) -> Result<Option<u64>, String>;
    /// Copies the volumes into new volumes on the target. Returns the bytes sent.
    async fn send(&self, conns: &NodeClients, mv: &VolumeMove) -> Result<u64, String>;
}

/// The real transfer: the source's gateway `volume-send` streams the volumes over SSH
/// to the target's deploy user, and the CLI signs that one login with the deploy key
/// (design D5).
pub struct NodeTransfer;

impl NodeTransfer {
    /// The source's client and the target's deploy endpoint.
    fn ends<'a>(
        conns: &'a NodeClients,
        mv: &VolumeMove,
    ) -> Result<(&'a dyn NodeClient, DeployEndpoint), String> {
        let source = conns
            .find(&mv.source)
            .ok_or_else(|| format!("no connection to node {}", mv.source))?;
        let endpoint = conns
            .find(&mv.target)
            .and_then(|c| c.deploy_endpoint())
            .ok_or_else(|| format!("no deploy connection details for node {}", mv.target))?;
        Ok((source.as_ref(), endpoint))
    }

    fn request(
        mv: &VolumeMove,
        endpoint: &DeployEndpoint,
        keys: Vec<String>,
        check_only: bool,
    ) -> Result<Request, String> {
        let volumes = mv
            .volumes
            .iter()
            .map(|v| match parse_volume_name(v) {
                Some((_, claim, _)) => Ok(SendVolume {
                    claim: claim.to_string(),
                    volume: v.clone(),
                }),
                None => Err(format!("{:?} isn't a PersistentVolumeClaim volume", v)),
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Request::VolumeSend {
            namespace: mv.namespace.clone(),
            volumes,
            compression: mv.compression.to_string(),
            target: SendTarget {
                node: mv.target.clone(),
                host: endpoint.host.clone(),
                port: endpoint.port,
                user: endpoint.user.clone(),
                host_key: endpoint.host_key.clone(),
            },
            keys,
            check_only,
        })
    }
}

/// Answers sign requests with a refusal: a check never logs in.
struct NoSigning;

#[async_trait]
impl SignAnswer for NoSigning {
    async fn answer(&mut self, _request: SignRequest) -> SignReply {
        SignReply {
            signature: None,
            error: Some("a check doesn't log in".to_string()),
        }
    }
}

#[async_trait]
impl VolumeTransfer for NodeTransfer {
    async fn check(&self, conns: &NodeClients, mv: &VolumeMove) -> Result<Option<u64>, String> {
        let (source, endpoint) = Self::ends(conns, mv)?;
        // a missing key file or ssh-agent fails here, before the pod stops
        DeployKeySource::for_key(endpoint.key.as_deref())
            .public_keys()
            .await
            .map_err(|e| format!("the deploy key for node {}: {}", mv.target, e))?;
        let request = Self::request(mv, &endpoint, vec![], true)?;
        let out = source
            .volume_send(request, &mut NoSigning)
            .await
            .map_err(|e| e.to_string())?;
        Ok(out
            .events
            .iter()
            .find_map(|e| e.get(VOLUME_SIZE_EVENT)?.as_u64()))
    }

    async fn send(&self, conns: &NodeClients, mv: &VolumeMove) -> Result<u64, String> {
        let (source, endpoint) = Self::ends(conns, mv)?;
        let mut signer = MoveSigner::new(
            &mv.target,
            &endpoint.user,
            DeployKeySource::for_key(endpoint.key.as_deref()),
        )
        .await
        .map_err(|e| format!("the deploy key for node {}: {}", mv.target, e))?;
        let request = Self::request(mv, &endpoint, signer.public_keys(), false)?;
        let out = source
            .volume_send(request, &mut signer)
            .await
            .map_err(|e| e.to_string())?;
        out.events
            .iter()
            .find_map(|e| e.get(VOLUME_SENT_EVENT)?.as_u64())
            .ok_or_else(|| format!("node {} didn't report the bytes it sent", mv.source))
    }
}

/// Bytes per second for `bytes` sent in `elapsed`.
pub fn measured_rate(bytes: u64, elapsed: Duration) -> u64 {
    let millis = elapsed.as_millis().max(1) as u64;
    bytes.saturating_mul(1000) / millis
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

type MoveResult = Result<(), Box<dyn Error>>;

/// Runs one planned move of a pod or CronJob (design D2, cronjob-pvcs D6):
/// 1. check the transfer can run and measure the volumes, redoing the estimate, 2. stop
///    the pod on the source, or suspend the CronJob there, 3. mark the target as
///    the PVCs' move target on its own record, so its gateway accepts the import,
/// 4. copy the volumes, then remove a CronJob from the source, 5. start the pod or
///    CronJob on the target, 6. switch the PVCs' home node
///    on every reachable node, recording the measured rate and the source's stale copy.
///
/// If a step before 6 fails, the pod or CronJob is started on the source again (which
/// resumes a suspended CronJob, or re-creates a removed one) and the PVCs keep
/// their home node; the source volumes are never touched. Returns `op` with `error`
/// set if the move failed.
pub(crate) async fn run_move(
    transfer: &dyn VolumeTransfer,
    conns: &NodeClients,
    admin: ClusterAdmin<'_>,
    state: &mut ClusterState,
    mut op: ScheduledOperation,
) -> ScheduledOperation {
    let Some(mut mv) = op.volume_move.clone() else {
        op.error = Some("internal error: move operation without details".into());
        return op;
    };
    let (source, target) = (mv.source.clone(), mv.target.clone());
    let what = kind(&op.resource);
    let fail = |op: &mut ScheduledOperation, e: String| {
        let e = format!(
            "move of {} {} from {} to {} failed: {}",
            kind(&op.resource),
            op.resource.name(),
            source,
            target,
            e
        );
        println!("{} {}", crate::util::CROSS_EMOJI, e);
        op.error = Some(e);
    };

    let checked = transfer.check(conns, &mv).await;
    if let Err(e) = &checked {
        // nothing was stopped; a pod that wasn't running is started on the source
        if mv.stop.is_none()
            && let Err(r) = start_on(conns, admin, state, &op.resource, &mv.source).await
        {
            fail(
                &mut op,
                format!("{}; restarting on {} failed too: {}", e, mv.source, r),
            );
            return op;
        }
        fail(
            &mut op,
            format!("{}; the {} stays on {}", e, what, mv.source),
        );
        return op;
    }
    // the plan assumed the requested size; the source measured what is really there
    if let Ok(Some(size)) = &checked {
        mv.set_measured(*size);
        op.volume_move = Some(mv.clone());
    }
    println!(
        "{} moving {} {}: {}",
        op.operation.symbol(),
        kind(&op.resource),
        op.resource.name(),
        mv.describe()
    );

    let started = Instant::now();
    match copy_and_start(transfer, conns, admin, state, &op, &mv).await {
        Ok(bytes) => {
            let rate = measured_rate(bytes, started.elapsed());
            if let Err(e) = switch_home(conns, admin, state, &op, &mv, rate).await {
                fail(
                    &mut op,
                    format!(
                        "the {} runs on {}, but recording its new home node failed: {}",
                        what, mv.target, e
                    ),
                );
                return op;
            }
            println!(
                "{} {} {} moved to {} in {}",
                op.operation.symbol(),
                kind(&op.resource),
                op.resource.name(),
                mv.target,
                human_duration(started.elapsed().as_secs())
            );
            op
        }
        Err(e) => {
            let restarted = start_on(conns, admin, state, &op.resource, &mv.source).await;
            let e = match restarted {
                Ok(()) => format!(
                    "{}; the {} runs on {} again",
                    e,
                    kind(&op.resource),
                    mv.source
                ),
                Err(r) => format!(
                    "{}; restarting it on {} failed too, the next apply retries: {}",
                    e, mv.source, r
                ),
            };
            fail(&mut op, e);
            op
        }
    }
}

/// Steps 2 to 5 of [`run_move`]. Returns the bytes sent.
async fn copy_and_start(
    transfer: &dyn VolumeTransfer,
    conns: &NodeClients,
    admin: ClusterAdmin<'_>,
    state: &mut ClusterState,
    op: &ScheduledOperation,
    mv: &VolumeMove,
) -> Result<u64, String> {
    match &mv.stop {
        Some(Stop::Pod(pod)) => {
            let pod = SupportedResources::Pod((**pod).clone());
            remove_from(conns, admin, &mv.source, &pod)
                .await
                .map_err(|e| format!("stopping the pod on {}: {}", mv.source, e))?;
            let _ = state.reconcile_object_deletion(&pod, &mv.source);
        }
        // suspended, not removed, so a failed copy only has to resume it (D6)
        Some(Stop::CronJob(cron)) => {
            let suspended = SupportedResources::CronJob(suspended(cron));
            on_node(conns, &mv.source, |c| async move {
                let manifest = serde_yaml::to_string(&suspended)?;
                apply_on_node(c, admin, &suspended, &manifest)
                    .await
                    .map(|_| ())
            })
            .await
            .map_err(|e| format!("suspending the cronjob on {}: {}", mv.source, e))?;
        }
        None => {}
    }

    for claim in &mv.claims {
        let Some(mut record) = DefaultScheduler::pvc_record(state, &mv.namespace, claim) else {
            return Err(format!(
                "PersistentVolumeClaim {}/{} has no record",
                mv.namespace, claim
            ));
        };
        set_annotation(&mut record, MOVE_TARGET_ANNOTATION, mv.target.clone());
        hash_k8s_resource(&mut record);
        let record = SupportedResources::PersistentVolumeClaim(record);
        on_node(conns, &mv.target, |c| async move {
            let manifest = serde_yaml::to_string(&record)?;
            apply_on_node(c, admin, &record, &manifest)
                .await
                .map(|_| ())
        })
        .await
        .map_err(|e| format!("marking {} as the move target: {}", mv.target, e))?;
    }

    let bytes = transfer.send(conns, mv).await?;

    if let Some(Stop::CronJob(cron)) = &mv.stop {
        let cron = SupportedResources::CronJob((**cron).clone());
        remove_from(conns, admin, &mv.source, &cron)
            .await
            .map_err(|e| format!("removing the cronjob from {}: {}", mv.source, e))?;
        let _ = state.reconcile_object_deletion(&cron, &mv.source);
    }

    start_on(conns, admin, state, &op.resource, &mv.target)
        .await
        .map_err(|e| {
            format!(
                "starting the {} on {}: {}",
                kind(&op.resource),
                mv.target,
                e
            )
        })?;
    Ok(bytes)
}

/// `pod` or `cronjob`, for messages about the moved object.
fn kind(resource: &SupportedResources) -> String {
    resource.to_string().to_lowercase()
}

/// `cron` with `spec.suspend: true`, rehashed: applied on a node, it stops the
/// CronJob's timer and any active run, and keeps its record (D7).
fn suspended(cron: &CronJob) -> CronJob {
    let mut cron = cron.clone();
    cron.spec.get_or_insert_with(Default::default).suspend = Some(true);
    hash_k8s_resource(&mut cron);
    cron
}

async fn remove_from(
    conns: &NodeClients,
    admin: ClusterAdmin<'_>,
    node: &str,
    resource: &SupportedResources,
) -> Result<(), String> {
    on_node(conns, node, |c| async move {
        let manifest = serde_yaml::to_string(resource)?;
        remove_on_node(c, admin, resource, &manifest)
            .await
            .map(|_| ())
    })
    .await
}

/// Step 6 of [`run_move`]: every PVC of the move gets `target` as its home node on
/// every reachable node, with the rate measured and the source's copy marked stale.
/// PVCs the pod mounts that had no home node yet get `target` too.
async fn switch_home(
    conns: &NodeClients,
    admin: ClusterAdmin<'_>,
    state: &mut ClusterState,
    op: &ScheduledOperation,
    mv: &VolumeMove,
    rate: u64,
) -> MoveResult {
    let since = now_rfc3339();
    for claim in &mv.claims {
        let mut record =
            DefaultScheduler::pvc_record(state, &mv.namespace, claim).ok_or_else(|| {
                anyhow!(
                    "PersistentVolumeClaim {}/{} has no record",
                    mv.namespace,
                    claim
                )
            })?;
        set_annotation(&mut record, HOME_NODE_ANNOTATION, mv.target.clone());
        remove_annotation(&mut record, MOVE_TARGET_ANNOTATION);
        set_move_rate(&mut record, &mv.source, &mv.target, rate);
        let mut stale = pvc_stale_copies(&record);
        stale.remove(&mv.target);
        stale.insert(mv.source.clone(), since.clone());
        set_stale_copies(&mut record, &stale);
        record.metadata.generation = Some(record.metadata.generation.unwrap_or_default() + 1);
        hash_k8s_resource(&mut record);
        write_record_everywhere(
            conns,
            admin,
            state,
            SupportedResources::PersistentVolumeClaim(record),
        )
        .await?;
    }
    let pod = match &op.resource {
        SupportedResources::Pod(pod) => Some(pod.clone()),
        SupportedResources::CronJob(cron) => DefaultScheduler::cron_run_pod(cron),
        _ => None,
    };
    if let Some(pod) = &pod {
        let failed =
            DefaultScheduler::record_home_node(conns, admin, state, pod, &mv.target, false).await?;
        if let Some(f) = failed.first() {
            return Err(anyhow!("{}", f.error.clone().unwrap_or_default()).into());
        }
    }
    Ok(())
}

/// Applies a PVC record on every reachable node. Succeeds if at least one node took it:
/// the newest generation wins, so one copy is enough for planning to see it.
pub(crate) async fn write_record_everywhere(
    conns: &NodeClients,
    admin: ClusterAdmin<'_>,
    state: &mut ClusterState,
    record: SupportedResources,
) -> MoveResult {
    let manifest = serde_yaml::to_string(&record)?;
    let nodes: Vec<String> = state
        .nodes
        .iter()
        .filter(|n| n.host_info.is_some())
        .map(|n| n.node_name.clone())
        .collect();
    let mut errors = vec![];
    let mut written = 0;
    for node in nodes {
        let applied = match conns.find(&node) {
            Some(c) => apply_on_node(c.as_ref(), admin, &record, &manifest)
                .await
                .map(|_| ()),
            None => Err(anyhow!("no client for node {}", node).into()),
        };
        match applied {
            Ok(()) => {
                state.reconcile_object_creation(&record, &node)?;
                written += 1;
            }
            Err(e) => {
                println!(
                    "{} {} {} on node {}: {}",
                    crate::util::CROSS_EMOJI,
                    record,
                    record.name(),
                    node,
                    e
                );
                errors.push(format!("{}: {}", node, e));
            }
        }
    }
    if written == 0 {
        return Err(anyhow!("no node took the record: {}", errors.join("; ")).into());
    }
    Ok(())
}

/// Removes the stale copy of PVC `namespace/name` that a move left on `node`: its
/// volumes and record go from that node, then the record without the copy is written to
/// every reachable node, `node` included.
pub(crate) async fn remove_stale_copy(
    conns: &NodeClients,
    admin: ClusterAdmin<'_>,
    state: &mut ClusterState,
    namespace: &str,
    name: &str,
    node: &str,
) -> MoveResult {
    let pvc_name = format!("PersistentVolumeClaim {}/{}", namespace, name);
    let mut record = DefaultScheduler::pvc_record(state, namespace, name)
        .ok_or_else(|| anyhow!("{} not found", pvc_name))?;
    let mut stale = pvc_stale_copies(&record);
    if stale.remove(node).is_none() {
        return Err(anyhow!("{} has no stale copy on node {}", pvc_name, node).into());
    }
    if crate::storage::pvc_home_node(&record) == Some(node) {
        return Err(anyhow!("{} lives on node {}: that copy isn't stale", pvc_name, node).into());
    }
    if !state
        .nodes
        .iter()
        .any(|n| n.node_name == node && n.host_info.is_some())
    {
        return Err(anyhow!("node {} is unreachable", node).into());
    }
    on_node(conns, node, |c| async move {
        c.remove_resource(
            crate::skatelet::database::resource::ResourceType::PersistentVolumeClaim,
            name,
            namespace,
            None,
        )
        .await
        .map(|_| ())
    })
    .await
    .map_err(|e| anyhow!("removing the copy on node {}: {}", node, e))?;
    set_stale_copies(&mut record, &stale);
    record.metadata.generation = Some(record.metadata.generation.unwrap_or_default() + 1);
    hash_k8s_resource(&mut record);
    let resource = SupportedResources::PersistentVolumeClaim(record);
    let _ = state.reconcile_object_deletion(&resource, node);
    write_record_everywhere(conns, admin, state, resource).await
}

async fn start_on(
    conns: &NodeClients,
    admin: ClusterAdmin<'_>,
    state: &mut ClusterState,
    pod: &SupportedResources,
    node: &str,
) -> Result<(), String> {
    on_node(conns, node, |c| async move {
        let manifest = serde_yaml::to_string(pod)?;
        apply_on_node(c, admin, pod, &manifest).await.map(|_| ())
    })
    .await?;
    // `kube play --replace` replaces a pod of the same name
    let _ = state.reconcile_object_deletion(pod, node);
    let _ = state.reconcile_object_creation(pod, node);
    Ok(())
}

async fn on_node<'a, F, Fut>(conns: &'a NodeClients, node: &str, f: F) -> Result<(), String>
where
    F: FnOnce(&'a dyn crate::node_client::NodeClient) -> Fut,
    Fut: std::future::Future<Output = Result<(), Box<dyn Error>>>,
{
    let client = conns
        .find(node)
        .ok_or_else(|| format!("no connection to node {}", node))?;
    f(client.as_ref()).await.map_err(|e| e.to_string())
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} B", bytes)
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

pub fn human_duration(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{}s", s),
        s if s < 3600 => format!("{}m{:02}s", s / 60, s % 60),
        s => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::move_signer::testing::{key_file, new_key, request};
    use crate::test_helpers::ssh_mocks::{MockNodeClient, VolumeSendScript};
    use crate::test_helpers::tempdir::TempDir;

    fn a_move() -> VolumeMove {
        VolumeMove {
            namespace: "web".into(),
            claims: vec!["db-data".into()],
            volumes: vec!["skate-web_db-data".into()],
            source: "slop".into(),
            target: "slim".into(),
            size: 1 << 30,
            size_source: SizeSource::Requested,
            rate: (1 << 30) / 60,
            estimate_secs: 60,
            compression: Compression::Zstd,
            stop: None,
        }
    }

    fn endpoint(key: Option<&std::path::Path>) -> DeployEndpoint {
        DeployEndpoint {
            host: "10.0.0.2".into(),
            port: 2222,
            user: "skate-deploy".into(),
            key: key.map(|k| k.display().to_string()),
            host_key: None,
        }
    }

    fn conns(source: MockNodeClient, target: MockNodeClient) -> NodeClients {
        NodeClients {
            clients: vec![Box::new(source), Box::new(target)],
        }
    }

    fn sent_request(c: &MockNodeClient) -> Request {
        let calls = c.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].0, "volume_send");
        serde_json::from_str(&calls[0].1).unwrap()
    }

    #[tokio::test]
    async fn send_signs_the_sources_one_login_and_reports_the_bytes() {
        let dir = TempDir::new();
        let key = new_key(1);
        let crate::move_signer::DeployKeySource::File(path) = key_file(&dir, &key) else {
            unreachable!()
        };
        let source = MockNodeClient::new("slop").with_volume_send(VolumeSendScript {
            sign: Some(request("slim", "skate-deploy", key.public_key())),
            bytes: 4096,
            error: None,
            probe: None,
            hang: false,
            size: None,
        });
        let target = MockNodeClient::new("slim").with_deploy_endpoint(endpoint(Some(&path)));
        let conns = conns(source.clone(), target);

        assert_eq!(NodeTransfer.send(&conns, &a_move()).await, Ok(4096));
        let replies = source.sign_replies.lock().unwrap().clone();
        assert!(replies[0].signature.is_some(), "{replies:?}");
        assert_eq!(
            sent_request(&source),
            Request::VolumeSend {
                namespace: "web".into(),
                volumes: vec![SendVolume {
                    claim: "db-data".into(),
                    volume: "skate-web_db-data".into(),
                }],
                compression: "zstd".into(),
                target: SendTarget {
                    node: "slim".into(),
                    host: "10.0.0.2".into(),
                    port: 2222,
                    user: "skate-deploy".into(),
                    host_key: None,
                },
                keys: vec![key.public_key().to_openssh().unwrap()],
                check_only: false,
            }
        );
    }

    #[tokio::test]
    async fn send_refuses_a_login_for_another_node() {
        let dir = TempDir::new();
        let key = new_key(1);
        let crate::move_signer::DeployKeySource::File(path) = key_file(&dir, &key) else {
            unreachable!()
        };
        let source = MockNodeClient::new("slop").with_volume_send(VolumeSendScript {
            sign: Some(request("flim", "skate-deploy", key.public_key())),
            error: Some("node slop can't log in to node slim: the client refused".into()),
            ..Default::default()
        });
        let target = MockNodeClient::new("slim").with_deploy_endpoint(endpoint(Some(&path)));
        let conns = conns(source.clone(), target);
        let e = NodeTransfer.send(&conns, &a_move()).await.unwrap_err();
        assert!(e.contains("can't log in"), "{e}");
        let replies = source.sign_replies.lock().unwrap().clone();
        assert!(replies[0].signature.is_none());
        assert!(replies[0].error.as_ref().unwrap().contains("node flim"));
    }

    #[tokio::test]
    async fn check_asks_the_source_to_reach_the_target_without_a_login() {
        let dir = TempDir::new();
        let key = new_key(1);
        let crate::move_signer::DeployKeySource::File(path) = key_file(&dir, &key) else {
            unreachable!()
        };
        let source = MockNodeClient::new("slop").with_volume_send(VolumeSendScript {
            size: Some(12 << 20),
            ..Default::default()
        });
        let target = MockNodeClient::new("slim").with_deploy_endpoint(endpoint(Some(&path)));
        let size = NodeTransfer
            .check(&conns(source.clone(), target.clone()), &a_move())
            .await
            .unwrap();
        assert_eq!(size, Some(12 << 20));
        let Request::VolumeSend {
            check_only, keys, ..
        } = sent_request(&source)
        else {
            panic!()
        };
        assert!(check_only && keys.is_empty());

        // the source can't reach the target: the gateway's error names both nodes
        let source = MockNodeClient::new("slop").with_volume_send(VolumeSendScript {
            error: Some("node slop can't reach node slim at 10.0.0.2:2222: refused".into()),
            ..Default::default()
        });
        let e = NodeTransfer
            .check(&conns(source, target), &a_move())
            .await
            .unwrap_err();
        assert!(e.contains("node slop can't reach node slim"), "{e}");
    }

    #[tokio::test]
    async fn transfer_connects_to_the_targets_peer_host_and_peer_port() {
        // the cli reaches the target at 127.0.0.1:2221; nodes reach it at 172.17.0.3:22
        let dir = TempDir::new();
        let key = new_key(1);
        let crate::move_signer::DeployKeySource::File(path) = key_file(&dir, &key) else {
            unreachable!()
        };
        let node = crate::config::Node {
            name: "slim".into(),
            host: "127.0.0.1".into(),
            peer_host: "172.17.0.3".into(),
            port: Some(2221),
            peer_port: Some(22),
            key: Some(path.display().to_string()),
            ..Default::default()
        };
        let deploy_node = node.with_cluster_defaults(&crate::config::Cluster::default());
        let target = MockNodeClient::new("slim")
            .with_deploy_endpoint(DeployEndpoint::from_deploy_node(&deploy_node));
        let source = MockNodeClient::new("slop");
        NodeTransfer
            .check(&conns(source.clone(), target), &a_move())
            .await
            .unwrap();
        let Request::VolumeSend { target, .. } = sent_request(&source) else {
            panic!()
        };
        assert_eq!((target.host.as_str(), target.port), ("172.17.0.3", 22));
    }

    #[tokio::test]
    async fn check_fails_before_anything_runs_without_a_key_or_endpoint() {
        let source = MockNodeClient::new("slop");
        let e = NodeTransfer
            .check(
                &conns(source.clone(), MockNodeClient::new("slim")),
                &a_move(),
            )
            .await
            .unwrap_err();
        assert!(
            e.contains("no deploy connection details for node slim"),
            "{e}"
        );

        let missing = std::path::Path::new("/nonexistent/deploy");
        let target = MockNodeClient::new("slim").with_deploy_endpoint(endpoint(Some(missing)));
        let e = NodeTransfer
            .check(&conns(source.clone(), target), &a_move())
            .await
            .unwrap_err();
        assert!(e.contains("the deploy key for node slim"), "{e}");
        assert!(source.calls().is_empty());
    }

    #[test]
    fn a_measured_size_redoes_the_estimate() {
        let planned = a_move();
        assert!(
            planned
                .describe()
                .contains("(1.0 GiB) from slop to slim, about 1m00s")
        );
        let mut mv = planned;
        mv.set_measured(3 << 20);
        assert_eq!((mv.size, mv.size_source), (3 << 20, SizeSource::Measured));
        assert_eq!(mv.estimate_secs, 1);
        assert!(
            mv.describe()
                .contains("(3.0 MiB used) from slop to slim, about 1s"),
            "{}",
            mv.describe()
        );
    }

    #[test]
    fn sizes_and_durations_read_naturally() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1024 * 1024 * 1024), "1.0 GiB");
        assert_eq!(human_bytes(1536 * 1024), "1.5 MiB");
        assert_eq!(human_duration(9), "9s");
        assert_eq!(human_duration(512), "8m32s");
        assert_eq!(human_duration(7300), "2h01m");
    }
}
