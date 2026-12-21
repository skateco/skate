use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::node_client::NodeClients;
use crate::refresh::{Refresh, RefreshDeps};
use crate::skate::ConfigFileArgs;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::InfoScope;
use crate::util::CHECKBOX_EMOJI;
use anyhow::anyhow;
use clap::{Args, Subcommand};
use dialoguer::Confirm;
use itertools::Itertools;

#[derive(Debug, Args)]
pub struct DeleteArgs {
    #[command(flatten)]
    config: ConfigFileArgs,
    #[command(subcommand)]
    command: DeleteCommands,
}

#[derive(Debug, Subcommand)]
pub enum DeleteCommands {
    Node(DeleteResourceArgs),
    Ingress(DeleteResourceArgs),
    #[command(alias = "ingressclasses")]
    Ingressclass(DeleteResourceArgs),
    Cronjob(DeleteResourceArgs),
    Secret(DeleteResourceArgs),
    #[command(aliases(["configmaps", "cm"]))]
    Configmap(DeleteResourceArgs),
    Deployment(DeleteResourceArgs),
    #[command(aliases(["statefulsets", "sts"]))]
    Statefulset(DeleteResourceArgs),
    Daemonset(DeleteResourceArgs),
    Service(DeleteResourceArgs),
    ClusterIssuer(DeleteResourceArgs),
    #[command(aliases(["pvcs", "persistentvolumeclaim", "persistentvolumeclaims"]))]
    Pvc(DeleteResourceArgs),
    /// Removes the stale copy of a PVC's volumes that a move left on a node.
    #[command(alias("stale-copies"))]
    StaleCopy(DeleteStaleCopyArgs),
    Cluster(DeleteClusterArgs),
    Namespace(DeleteNamespaceArgs),
}

#[derive(Debug, Args)]
pub struct DeleteNamespaceArgs {
    name: String,
    #[command(flatten)]
    config: ConfigFileArgs,
}

#[derive(Debug, Args)]
pub struct DeleteResourceArgs {
    name: String,
    #[arg(long, short, global = true, long_help = "Namespace of the resource.", default_value_t = String::from("default"))]
    namespace: String,
    #[command(flatten)]
    config: ConfigFileArgs,
}

#[derive(Debug, Args)]
pub struct DeleteStaleCopyArgs {
    /// The PVC.
    name: String,
    #[arg(long, short, long_help = "Namespace of the PVC.", default_value_t = String::from("default"))]
    namespace: String,
    #[arg(long, long_help = "The node holding the stale copy.")]
    node: String,
    #[command(flatten)]
    config: ConfigFileArgs,
}

#[derive(Debug, Args)]
pub struct DeleteClusterArgs {
    name: String,
    #[command(flatten)]
    config: ConfigFileArgs,
    #[arg(long, short, long_help = "Answer yes to confirmation")]
    pub yes: bool,
}

/// An error per node `cluster_connect` couldn't reach: a delete didn't happen there.
fn unreachable(errors: Option<crate::node_client::NodeClientErrors>) -> Vec<String> {
    errors
        .map(|e| e.errors)
        .unwrap_or_default()
        .iter()
        .map(|e| {
            format!(
                "node {} unreachable, not deleted there: {}",
                e.node_name, e.error
            )
        })
        .collect()
}

fn class_delete_manifest(
    state: &crate::state::state::ClusterState,
    name: &str,
) -> Result<String, SkateError> {
    use crate::supported_resources::SupportedResources;
    crate::ingress_access::deletable(name)?;
    for node in &state.nodes {
        let info = node
            .system_info()
            .ok_or_else(|| anyhow!("Cannot check {}", node.node_name))?;
        for row in info
            .resources
            .iter()
            .filter(|r| r.resource_type == ResourceType::Ingress)
        {
            let SupportedResources::Ingress(ingress) = SupportedResources::try_from(row)? else {
                return Err(anyhow!("Invalid stored Ingress {}", row.name).into());
            };
            if crate::ingress_access::selected(&ingress) == name {
                return Err(anyhow!(
                    "IngressClass {name} is used by {} on {}",
                    row.name,
                    node.node_name
                )
                .into());
            }
        }
    }
    let rows = state.catalogue(
        None,
        &[ResourceType::IngressClass],
        Some("skate"),
        Some(name),
    );
    let row = rows
        .first()
        .ok_or_else(|| anyhow!("IngressClass {name} not found"))?;
    let class = SupportedResources::try_from(row.object)?;
    crate::validation::validate_resource_names(&class)?;
    if !matches!(&class, SupportedResources::IngressClass(_)) || class.name().name != name {
        return Err(anyhow!("invalid stored IngressClass {name}").into());
    }
    Ok(serde_yaml::to_string(&class)?)
}

/// Every phase is a cluster-wide barrier. A failed cleanup leaves the records
/// marked, and peers that completed finalization are skipped on retry.
async fn delete_namespace_copies(
    conns: &NodeClients,
    name: &str,
    admin: crate::admin_session::ClusterAdmin<'_>,
    lease: &crate::write_lease::LeaseWatch,
) -> anyhow::Result<()> {
    use crate::namespaces::{Action, Mutation, deleting, pending, protected, same_copy};
    use crate::supported_resources::SupportedResources;
    use anyhow::ensure;
    let mut copies = vec![];
    for conn in &conns.clients {
        let row = conn
            .namespace_inventory(None)
            .await
            .map_err(|e| anyhow!("{}: {e:#}", conn.node_name()))?
            .into_iter()
            .find(|row| row.name.name == name);
        if let Some(row) = row {
            copies.push((conn, row));
        }
    }
    if copies.is_empty() {
        return Ok(());
    }
    ensure!(
        copies.len() == conns.clients.len() || copies.iter().all(|(_, r)| deleting(r)),
        "Namespace {name} has missing replicas. Reconcile it before deleting"
    );
    let admin = copies
        .iter()
        .any(|(_, row)| protected(row) || pending(row))
        .then_some(admin);
    if let Some(admin) = admin {
        for conn in &conns.clients {
            let full = conn
                .namespace_inventory(Some(admin))
                .await
                .map_err(|e| anyhow!("{}: {e:#}", conn.node_name()))?;
            let actual = full.iter().find(|row| row.name.name == name);
            let observed = copies
                .iter()
                .find(|(peer, _)| peer.node_name() == conn.node_name())
                .map(|(_, r)| r);
            ensure!(
                match (observed, actual) {
                    (Some(a), Some(b)) => same_copy(a, b),
                    (None, None) => true,
                    _ => false,
                },
                "Namespace {name} changed on {} during preflight",
                conn.node_name()
            );
        }
    }
    let mut ns = k8s_openapi::api::core::v1::Namespace::default();
    ns.metadata.name = Some(name.into());
    let manifest = serde_yaml::to_string(&SupportedResources::Namespace(ns))?;
    for phase in ["mark", "cleanup", "finalize"] {
        let mut errors = vec![];
        for (conn, row) in &copies {
            lease.check().map_err(|e| anyhow!(e))?;
            let result = async {
                if phase == "cleanup" {
                    match admin {
                        Some(admin) => {
                            conn.remove_resource_by_manifest_admin(admin, &manifest)
                                .await
                        }
                        None => {
                            conn.remove_resource(ResourceType::Namespace, name, name, None)
                                .await
                        }
                    }
                    .map_err(|e| anyhow!("{e}"))?;
                } else {
                    if phase == "mark" && deleting(row) {
                        return Ok(());
                    }
                    conn.mutate_namespace(
                        admin,
                        &Mutation {
                            name: name.into(),
                            expected: Some((row.generation, row.manifest_hash.clone())),
                            action: if phase == "mark" {
                                Action::MarkDeleting
                            } else {
                                Action::Finalize
                            },
                        },
                    )
                    .await?;
                    let actual = conn
                        .namespace_inventory(None)
                        .await?
                        .into_iter()
                        .find(|r| r.name.name == name);
                    if phase == "mark" {
                        ensure!(
                            actual.is_some_and(|r| deleting(&r)
                                && r.generation == row.generation
                                && r.manifest_hash == row.manifest_hash),
                            "deletion marker not confirmed"
                        );
                    } else {
                        ensure!(actual.is_none(), "removal not confirmed");
                    }
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if let Err(e) = result {
                errors.push(format!("{}: {e:#}", conn.node_name()));
            }
        }
        ensure!(
            errors.is_empty(),
            "Namespace {name} {phase} incomplete. Retry deletion: {}",
            errors.join(", ")
        );
    }
    Ok(())
}

pub trait DeleteDeps: With<dyn SshManager> + RefreshDeps {}

pub struct Delete<D: DeleteDeps> {
    pub deps: D,
}

impl<D: DeleteDeps> Delete<D> {
    pub async fn delete(&self, args: DeleteArgs) -> Result<(), SkateError> {
        match args.command {
            DeleteCommands::Node(args) => self.delete_node(args).await?,
            DeleteCommands::Daemonset(args) => {
                self.delete_resource(ResourceType::DaemonSet, args).await?
            }
            DeleteCommands::Deployment(args) => {
                self.delete_resource(ResourceType::Deployment, args).await?
            }
            DeleteCommands::Statefulset(args) => {
                self.delete_resource(ResourceType::StatefulSet, args)
                    .await?
            }
            DeleteCommands::Ingressclass(args) => self.delete_class(args).await?,
            DeleteCommands::Ingress(args) => {
                self.delete_resource(ResourceType::Ingress, args).await?
            }
            DeleteCommands::Cronjob(args) => {
                self.delete_resource(ResourceType::CronJob, args).await?
            }
            DeleteCommands::Secret(args) => {
                self.delete_resource(ResourceType::Secret, args).await?
            }
            DeleteCommands::Configmap(args) => {
                self.delete_resource(ResourceType::ConfigMap, args).await?
            }
            DeleteCommands::Service(args) => {
                self.delete_resource(ResourceType::Service, args).await?
            }
            DeleteCommands::ClusterIssuer(args) => {
                self.delete_resource(ResourceType::ClusterIssuer, args)
                    .await?
            }
            DeleteCommands::Pvc(args) => self.delete_pvc(args).await?,
            DeleteCommands::StaleCopy(args) => self.delete_stale_copy(args).await?,
            DeleteCommands::Cluster(args) => self.delete_cluster(args).await?,
            DeleteCommands::Namespace(args) => self.delete_namespace(args).await?,
        }
        Ok(())
    }

    async fn delete_namespace(&self, args: DeleteNamespaceArgs) -> Result<(), SkateError> {
        crate::validation::dns1123_label("namespace", &args.name)?;
        if args.name == "skate" {
            return Err(anyhow!("cannot delete the system namespace").into());
        }
        let config = Config::load(Some(args.config.skateconfig))?;
        let cluster = config.active_cluster(args.config.context)?;
        let (conns, errors) = self.deps.get().cluster_connect(cluster).await;
        if let Some(errors) = errors {
            return Err(anyhow!("Cannot preflight namespace deletion: {errors}").into());
        }
        let conns = conns.ok_or_else(|| anyhow!("no connected nodes"))?;
        for node in &cluster.nodes {
            if conns.find(&node.name).is_none() {
                return Err(anyhow!("Cannot preflight namespace deletion on {}", node.name).into());
            }
        }
        let lease =
            crate::write_lease::WriteLease::acquire(&conns, "skate delete namespace").await?;
        let session = crate::admin_session::AdminSession::for_cli();
        delete_namespace_copies(
            &conns,
            &args.name,
            session.cluster(&cluster.name),
            &lease.watch(),
        )
        .await?;
        println!("{} deleted namespace {}", CHECKBOX_EMOJI, args.name);
        Ok(())
    }

    async fn delete_class(&self, args: DeleteResourceArgs) -> Result<(), SkateError> {
        crate::ingress_access::deletable(&args.name)?;
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let cluster = config.active_cluster(args.config.context.clone())?;
        let (conns, errors) = self.deps.get().cluster_connect(cluster).await;
        if let Some(errors) = errors {
            return Err(anyhow!("Cannot verify class references on all nodes: {errors}").into());
        }
        let conns = conns.ok_or_else(|| anyhow!("no connected nodes"))?;
        let lease =
            crate::write_lease::WriteLease::acquire(&conns, "skate delete ingressclass").await?;
        let state = Refresh::<D>::refreshed_state(
            &cluster.name,
            &conns,
            &config,
            &InfoScope::of(&[ResourceType::Ingress, ResourceType::IngressClass]),
        )
        .await?;
        crate::scheduler::check_ingress_compatibility(&state)?;
        let manifest = class_delete_manifest(&state, &args.name)?;
        let session = crate::admin_session::AdminSession::for_cli();
        let mut failures = vec![];
        for conn in &conns.clients {
            lease.watch().check()?;
            if let Err(e) = conn
                .remove_resource_by_manifest_admin(session.cluster(&cluster.name), &manifest)
                .await
            {
                failures.push(format!("{}: {e}", conn.node_name()));
            }
        }
        if !failures.is_empty() {
            return Err(anyhow!(
                "Class deletion incomplete. Repair and retry: {}",
                failures.join(", ")
            )
            .into());
        }
        println!("{} deleted ingressclass {}", CHECKBOX_EMOJI, args.name);
        Ok(())
    }

    async fn delete_resource(
        &self,
        r_type: ResourceType,
        args: DeleteResourceArgs,
    ) -> Result<(), SkateError> {
        let (conns, unreachable) = self.connect(&args.config).await?;
        let _lease = crate::write_lease::WriteLease::acquire(&conns, "skate delete").await?;
        let outcome = crate::api::delete(
            &conns,
            &r_type,
            &args.namespace,
            &args.name,
            !unreachable.is_empty(),
        )
        .await?;
        self.report(&r_type, &args, outcome, unreachable)
    }

    /// Connects to `--context`'s cluster. Also returns an error for each node that
    /// couldn't be reached, since the object stays on it.
    async fn connect(
        &self,
        config: &ConfigFileArgs,
    ) -> Result<(NodeClients, Vec<String>), SkateError> {
        let loaded = Config::load(Some(config.skateconfig.clone()))?;
        let (conns, errors) = self
            .deps
            .get()
            .cluster_connect(loaded.active_cluster(config.context.clone())?)
            .await;
        let conns = conns.ok_or_else(|| anyhow!("failed to create cluster connections"))?;
        Ok((conns, unreachable(errors)))
    }

    /// Prints each node's output, then fails listing each unreachable node and each
    /// node's error, or says it's deleted.
    fn report(
        &self,
        r_type: &ResourceType,
        args: &DeleteResourceArgs,
        outcome: crate::api::DeleteOutcome,
        unreachable: Vec<String>,
    ) -> Result<(), SkateError> {
        let mut errors = unreachable;
        for node in outcome.nodes {
            match node.result {
                Ok(lines) => lines
                    .iter()
                    .for_each(|line| println!("{} - {}", node.node, line)),
                Err(e) => errors.push(e),
            }
        }
        match errors.is_empty() {
            false => Err(anyhow!("\n{}", errors.join("\n")).into()),
            true => {
                match r_type {
                    ResourceType::Namespace => {
                        println!("{} deleted {} {}", CHECKBOX_EMOJI, r_type, args.name)
                    }
                    _ => println!(
                        "{} deleted {} {}.{}",
                        CHECKBOX_EMOJI, r_type, args.name, args.namespace
                    ),
                }
                Ok(())
            }
        }
    }

    /// Deletes a PVC's record on every node and its volumes on its home node (design
    /// D6), unless a pod mounts it or its home node can't be reached.
    async fn delete_pvc(&self, args: DeleteResourceArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let cluster = config.active_cluster(args.config.context.clone())?;
        let (conns, errors) = self.deps.get().cluster_connect(cluster).await;
        let unreachable = unreachable(errors);
        let conns = conns.ok_or_else(|| anyhow!("failed to create cluster connections"))?;
        let scope = InfoScope::removing(&[ResourceType::PersistentVolumeClaim]);
        let _lease = crate::write_lease::WriteLease::acquire(&conns, "skate delete pvc").await?;
        let state = Refresh::<D>::refreshed_state(&cluster.name, &conns, &config, &scope).await?;
        let outcome = crate::api::delete_pvc(
            &conns,
            &state,
            &args.namespace,
            &args.name,
            !unreachable.is_empty(),
        )
        .await?;
        self.report(
            &ResourceType::PersistentVolumeClaim,
            &args,
            outcome,
            unreachable,
        )
    }

    /// Removes a stale copy left by a move (openspec `add-movable-storage-class`).
    async fn delete_stale_copy(&self, args: DeleteStaleCopyArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let cluster = config.active_cluster(args.config.context.clone())?;
        let (conns, errors) = self.deps.get().cluster_connect(cluster).await;
        if let Some(errors) = &errors {
            eprintln!("{}", errors)
        }
        let conns = conns.ok_or_else(|| anyhow!("failed to create cluster connections"))?;
        let _lease =
            crate::write_lease::WriteLease::acquire(&conns, "skate delete stale-copy").await?;
        // a move's stale copy involves volumes, pods and node rates: everything
        let mut state =
            Refresh::<D>::refreshed_state(&cluster.name, &conns, &config, &InfoScope::everything())
                .await?;
        let admin = crate::admin_session::AdminSession::for_cli();
        crate::volume_move::remove_stale_copy(
            &conns,
            admin.cluster(&cluster.name),
            &mut state,
            &args.namespace,
            &args.name,
            &args.node,
        )
        .await
        .map_err(|e| anyhow!("{}", e))?;
        println!(
            "{} deleted the stale copy of PersistentVolumeClaim {}/{} on node {}",
            CHECKBOX_EMOJI, args.namespace, args.name, args.node
        );
        Ok(())
    }

    async fn delete_node(&self, args: DeleteResourceArgs) -> Result<(), SkateError> {
        let mut config = Config::load(Some(args.config.skateconfig.clone()))?;

        let mut cluster = config.active_cluster(args.config.context.clone())?.clone();

        let find_result = cluster.nodes.iter().find_position(|n| n.name == args.name);

        match find_result {
            Some((p, _)) => {
                cluster.nodes.remove(p);
                config.replace_cluster(&cluster)?;
                config.persist(Some(args.config.skateconfig))
            }
            None => Ok(()),
        }
    }

    async fn delete_cluster(&self, args: DeleteClusterArgs) -> Result<(), SkateError> {
        let mut config = Config::load(Some(args.config.skateconfig.clone()))?;
        let cluster = config
            .clusters
            .iter()
            .find(|c| c.name == args.name)
            .ok_or(anyhow!("cluster not found"))?;

        if !args.yes {
            let confirmation = Confirm::new()
                .with_prompt(format!(
                    "Are you sure you want to delete cluster {}?",
                    args.name
                ))
                .wait_for_newline(true)
                .interact()
                .unwrap();

            if !confirmation {
                return Ok(());
            }
        }
        config.delete_cluster(&cluster.clone())?;
        config.persist(Some(args.config.skateconfig))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::actions::check_pvc_deletable;

    #[test]
    fn class_delete_checks_every_node_including_stale_references() {
        use crate::test_helpers::objects::{node_state, stored_record};
        let mut state = ClusterState {
            nodes: vec![node_state("a"), node_state("b")],
            ..Default::default()
        };
        let class = stored_record(include_str!("../examples/ingress-class.yaml"), |_| {});
        state.nodes[0]
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources
            .push(class);
        for name in ["internal", "external"] {
            assert!(
                class_delete_manifest(&state, name)
                    .unwrap_err()
                    .to_string()
                    .contains("protected")
            );
        }
        let site = stored_record(
            "apiVersion: networking.k8s.io/v1\nkind: Ingress\nmetadata: {name: api, namespace: other}\nspec: {ingressClassName: vpn}",
            |_| {},
        );
        state.nodes[1]
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources
            .push(site);
        assert!(
            class_delete_manifest(&state, "vpn")
                .unwrap_err()
                .to_string()
                .contains("api.other")
        );
        state.nodes[1]
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources
            .clear();
        assert!(
            class_delete_manifest(&state, "vpn")
                .unwrap()
                .contains("IngressClass")
        );
        state.nodes[1].host_info = None;
        assert!(class_delete_manifest(&state, "vpn").is_err());
    }
    use crate::state::state::ClusterState;
    use crate::state::state::NodeStatus;
    use crate::supported_resources::SupportedResources;
    use crate::test_helpers::objects::{WithPod, node_state};
    use crate::util::hash_k8s_resource;
    use k8s_openapi::api::core::v1::Pod;

    fn state_with_pvc(pod_labels: &[(&str, &str)]) -> ClusterState {
        let v: serde_yaml::Value = serde_yaml::from_str(
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata:\n  name: db-data\n  namespace: web\n  annotations: {skate.io/uid-base: \"102400000\", skate.io/home-node: slop}\n",
        )
        .unwrap();
        let mut r = SupportedResources::try_from(&v).unwrap().fixup().unwrap();
        if let SupportedResources::PersistentVolumeClaim(p) = &mut r {
            hash_k8s_resource(p);
        }
        let mut slop = node_state("slop");
        slop.host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources
            .push((&r).try_into().unwrap());
        let mut labels: std::collections::BTreeMap<String, String> =
            [("skate.io/name", "db"), ("skate.io/namespace", "web")]
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
        labels.extend(
            pod_labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string())),
        );
        let pod = Pod {
            metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
                name: Some("db.web".into()),
                labels: Some(labels),
                ..Default::default()
            },
            ..Default::default()
        };
        ClusterState {
            cluster_name: "c".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![slop.with_pod(&pod)],
        }
    }

    #[test]
    fn pvc_in_use_is_not_deleted() {
        let state = state_with_pvc(&[("pvc.skate.io/db-data", "true")]);
        let err = check_pvc_deletable(&state, "web", "db-data")
            .unwrap_err()
            .to_string();
        assert!(err.contains("mounted by pod db.web on node slop"), "{err}");
    }

    #[test]
    fn pvc_a_cronjob_mounts_is_not_deleted_between_runs() {
        let mut state = state_with_pvc(&[]);
        let v: serde_yaml::Value = serde_yaml::from_str(
            "apiVersion: batch/v1\nkind: CronJob\nmetadata: {name: backup, namespace: web}\nspec:\n  schedule: '0 * * * *'\n  jobTemplate:\n    spec:\n      template:\n        metadata:\n          labels: {pvc.skate.io/db-data: \"true\"}\n        spec:\n          containers: [{name: job, image: busybox}]\n",
        )
        .unwrap();
        let mut r = SupportedResources::try_from(&v).unwrap().fixup().unwrap();
        if let SupportedResources::CronJob(c) = &mut r {
            hash_k8s_resource(c);
        }
        state.nodes[0]
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources
            .push((&r).try_into().unwrap());
        let err = check_pvc_deletable(&state, "web", "db-data")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("mounted by cronjob web/backup on node slop"),
            "{err}"
        );
    }

    #[test]
    fn unused_pvc_can_be_deleted() {
        let state = state_with_pvc(&[("pvc.skate.io/other", "true")]);
        check_pvc_deletable(&state, "web", "db-data").unwrap();
        assert!(check_pvc_deletable(&state, "web", "missing").is_err());
    }

    #[test]
    fn pvc_whose_home_node_is_unreachable_is_not_deleted() {
        let mut state = state_with_pvc(&[]);
        let mut slim = node_state("slim");
        slim.host_info = state.nodes[0].host_info.clone();
        slim.node_name = "slim".into();
        state.nodes[0].host_info = None;
        state.nodes[0].status = NodeStatus::Unknown;
        state.nodes.push(slim);
        let err = check_pvc_deletable(&state, "web", "db-data")
            .unwrap_err()
            .to_string();
        assert!(err.contains("slop") && err.contains("unreachable"), "{err}");
    }

    #[test]
    fn pvc_with_a_stale_copy_on_an_unreachable_node_is_not_deleted() {
        let mut state = state_with_pvc(&[]);
        let item = &mut state.nodes[0]
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources[0];
        let mut pvc: k8s_openapi::api::core::v1::PersistentVolumeClaim =
            serde_yaml::from_value(item.manifest.clone().unwrap()).unwrap();
        crate::storage::set_stale_copies(
            &mut pvc,
            &std::collections::BTreeMap::from([(
                "flim".to_string(),
                "2026-12-01T10:00:00Z".to_string(),
            )]),
        );
        item.manifest = Some(serde_yaml::to_value(&pvc).unwrap());
        let err = check_pvc_deletable(&state, "web", "db-data")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("stale copy on node flim") && err.contains("unreachable"),
            "{err}"
        );
    }

    /// Pins what `skate delete <kind>` sends each node, and its errors (openspec change
    /// `web-ui-api-actions`, design D5).
    mod pinned {
        use super::*;
        use crate::test_helpers::cli_cluster::{Nodes, config_args};
        use crate::test_helpers::ssh_mocks::MockNodeClient;
        use crate::test_helpers::tempdir::TempDir;

        fn delete_args(
            dir: &TempDir,
            command: fn(DeleteResourceArgs) -> DeleteCommands,
        ) -> DeleteArgs {
            DeleteArgs {
                config: config_args(dir, None),
                command: command(DeleteResourceArgs {
                    name: "web".into(),
                    namespace: "shop".into(),
                    config: config_args(dir, None),
                }),
            }
        }

        #[tokio::test]
        async fn delete_removes_the_object_on_every_node() {
            let dir = TempDir::new();
            let nodes = Nodes::new(vec![MockNodeClient::new("n1"), MockNodeClient::new("n2")]);
            let delete = Delete {
                deps: nodes.clone(),
            };
            for (command, kind) in [
                (DeleteCommands::Deployment as fn(_) -> _, "deployment"),
                (DeleteCommands::Daemonset, "daemonset"),
                (DeleteCommands::Statefulset, "statefulset"),
                (DeleteCommands::Cronjob, "cronjob"),
                (DeleteCommands::Service, "service"),
                (DeleteCommands::Ingress, "ingress"),
                (DeleteCommands::Configmap, "configmap"),
            ] {
                delete.delete(delete_args(&dir, command)).await.unwrap();
                for node in &nodes.current {
                    let last = node.calls().pop().unwrap();
                    assert_eq!(last, ("remove_resource".into(), format!("{kind} web shop")));
                }
            }
        }

        #[tokio::test]
        async fn delete_fails_when_a_node_fails_but_still_removes_on_the_others() {
            let dir = TempDir::new();
            let nodes = Nodes::new(vec![
                MockNodeClient::new("n1").failing_remove("podman exploded"),
                MockNodeClient::new("n2"),
            ]);
            let delete = Delete {
                deps: nodes.clone(),
            };
            let err = delete
                .delete(delete_args(&dir, DeleteCommands::Deployment))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("podman exploded"), "{err}");
            assert_eq!(
                nodes.current[1].calls(),
                vec![
                    ("take_write_lease".to_string(), "skate delete".to_string()),
                    (
                        "remove_resource".to_string(),
                        "deployment web shop".to_string()
                    )
                ]
            );
        }

        #[tokio::test]
        async fn delete_fails_when_a_node_is_unreachable_but_still_removes_on_the_others() {
            let dir = TempDir::new();
            let mut nodes = Nodes::new(vec![MockNodeClient::new("n2")]);
            nodes.unreachable = vec!["n1".into()];
            let delete = Delete {
                deps: nodes.clone(),
            };
            let err = delete
                .delete(delete_args(&dir, DeleteCommands::Deployment))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("node n1 unreachable"), "{err}");
            assert_eq!(
                nodes.current[0].calls(),
                vec![
                    ("take_write_lease".to_string(), "skate delete".to_string()),
                    (
                        "remove_resource".to_string(),
                        "deployment web shop tombstone=1".to_string()
                    )
                ]
            );
        }

        #[tokio::test]
        async fn protected_namespace_delete_reports_why_the_admin_read_failed() {
            let dir = TempDir::new();
            let granted = k8s_openapi::api::core::v1::Namespace {
                metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
                    name: Some("monitor".into()),
                    annotations: Some(
                        [(crate::namespaces::GRANTS.into(), "hostPID: true".into())].into(),
                    ),
                    ..Default::default()
                },
                ..Default::default()
            };
            let row = crate::test_helpers::ssh_mocks::namespace_record(&granted);
            let nodes = Nodes::new(vec![
                MockNodeClient::new("n1").with_namespaces(vec![row.clone()]),
                MockNodeClient::new("n2")
                    .with_namespaces(vec![row])
                    .failing_namespace_admin("sudo rejected the password"),
            ]);
            let delete = Delete {
                deps: nodes.clone(),
            };
            let args = DeleteArgs {
                config: config_args(&dir, None),
                command: DeleteCommands::Namespace(DeleteNamespaceArgs {
                    name: "monitor".into(),
                    config: config_args(&dir, None),
                }),
            };
            let err = delete.delete(args).await.unwrap_err().to_string();
            assert!(
                err.contains("n2") && err.contains("sudo rejected the password"),
                "{err}"
            );
            for node in &nodes.current {
                assert!(
                    !node.calls().iter().any(|(op, _)| op == "mutate_namespace"),
                    "{:?}",
                    node.calls()
                );
            }
        }

        fn granted(name: &str) -> k8s_openapi::api::core::v1::Namespace {
            k8s_openapi::api::core::v1::Namespace {
                metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
                    name: Some(name.into()),
                    annotations: Some(
                        [(crate::namespaces::GRANTS.into(), "hostPID: true".into())].into(),
                    ),
                    ..Default::default()
                },
                ..Default::default()
            }
        }

        #[tokio::test]
        async fn protected_namespace_delete_prompts_for_the_password_once_across_all_nodes() {
            use crate::admin_session::testing::{ScriptedPrompt, sudo_ok};
            use crate::node_client::NodeClient;
            use crate::test_helpers::ssh_mocks::MockTransport;
            let row = crate::test_helpers::ssh_mocks::namespace_record(&granted("monitor"));
            let transports: Vec<_> = (0..3)
                .map(|_| {
                    let t = MockTransport::default();
                    for _ in 0..16 {
                        t.push_events(sudo_ok(""));
                    }
                    t
                })
                .collect();
            let mocks: Vec<_> = transports
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    MockNodeClient::new(&format!("n{}", i + 1))
                        .with_namespaces(vec![row.clone()])
                        .with_admin_transport(t.clone())
                })
                .collect();
            let conns = NodeClients {
                clients: mocks
                    .iter()
                    .map(|m| Box::new(m.clone()) as Box<dyn NodeClient>)
                    .collect(),
            };
            let lease = crate::write_lease::WriteLease::acquire(&conns, "skate delete namespace")
                .await
                .unwrap();
            let prompt = ScriptedPrompt::new(&["pw"]);
            let session = prompt.session();
            delete_namespace_copies(&conns, "monitor", session.cluster("c"), &lease.watch())
                .await
                .unwrap();
            assert_eq!(prompt.prompts().len(), 1, "{:?}", prompt.prompts());
            for (node, t) in mocks.iter().zip(&transports) {
                let mutations: Vec<_> = node
                    .calls()
                    .into_iter()
                    .filter(|(op, _)| op == "mutate_namespace")
                    .map(|(_, arg)| arg)
                    .collect();
                // mark and finalize, both through sudo
                assert_eq!(mutations, ["admin monitor", "admin monitor"]);
                let commands: Vec<_> = t.calls().into_iter().map(|c| c.command).collect();
                assert_eq!(
                    commands
                        .iter()
                        .filter(|c| c.contains("skatelet admin mutate-namespace-v1"))
                        .count(),
                    2,
                    "{commands:?}"
                );
                assert!(node.namespace_inventory(None).await.unwrap().is_empty());
            }
        }

        #[tokio::test]
        async fn namespace_delete_reads_the_inventory_under_the_write_lease() {
            let dir = TempDir::new();
            let plain = k8s_openapi::api::core::v1::Namespace {
                metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
                    name: Some("web".into()),
                    ..Default::default()
                },
                ..Default::default()
            };
            let row = crate::test_helpers::ssh_mocks::namespace_record(&plain);
            let nodes = Nodes::new(vec![
                MockNodeClient::new("n1").with_namespaces(vec![row.clone()]),
                MockNodeClient::new("n2").with_namespaces(vec![row]),
            ]);
            let delete = Delete {
                deps: nodes.clone(),
            };
            delete
                .delete(DeleteArgs {
                    config: config_args(&dir, None),
                    command: DeleteCommands::Namespace(DeleteNamespaceArgs {
                        name: "web".into(),
                        config: config_args(&dir, None),
                    }),
                })
                .await
                .unwrap();
            for node in &nodes.current {
                let ops: Vec<_> = node.calls().into_iter().map(|(op, _)| op).collect();
                let lease = ops.iter().position(|op| op == "take_write_lease").unwrap();
                let inventory = ops
                    .iter()
                    .position(|op| op == "namespace_inventory")
                    .unwrap();
                let mutate = ops.iter().position(|op| op == "mutate_namespace").unwrap();
                assert!(lease < inventory && inventory < mutate, "{ops:?}");
                // a plain namespace needs no sudo
                assert!(
                    node.calls()
                        .iter()
                        .all(|(op, arg)| op != "mutate_namespace" || arg == "deploy web"),
                    "{:?}",
                    node.calls()
                );
            }
        }

        #[tokio::test]
        async fn a_mounted_pvc_is_not_removed_anywhere() {
            let dir = TempDir::new();
            let host = state_with_pvc(&[("pvc.skate.io/db-data", "true")]).nodes[0]
                .host_info
                .clone()
                .unwrap();
            let nodes = Nodes::new(vec![MockNodeClient::new("n1").with_host_info(host)]);
            let delete = Delete {
                deps: nodes.clone(),
            };
            let args = DeleteArgs {
                config: config_args(&dir, None),
                command: DeleteCommands::Pvc(DeleteResourceArgs {
                    name: "db-data".into(),
                    namespace: "web".into(),
                    config: config_args(&dir, None),
                }),
            };
            let err = delete.delete(args).await.unwrap_err().to_string();
            assert!(err.contains("mounted by pod db.web"), "{err}");
            assert!(
                !nodes.current[0]
                    .calls()
                    .iter()
                    .any(|(op, _)| op == "remove_resource"),
                "{:?}",
                nodes.current[0].calls()
            );
        }
    }
}
