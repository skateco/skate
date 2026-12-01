use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::refresh::{Refresh, RefreshDeps};
use crate::scheduler::{DefaultScheduler, pvc_label};
use crate::skate::ConfigFileArgs;
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::ClusterState;
use crate::storage::pvc_home_node;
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
    Cronjob(DeleteResourceArgs),
    Secret(DeleteResourceArgs),
    Deployment(DeleteResourceArgs),
    Daemonset(DeleteResourceArgs),
    Service(DeleteResourceArgs),
    ClusterIssuer(DeleteResourceArgs),
    #[command(aliases(["pvcs", "persistentvolumeclaim", "persistentvolumeclaims"]))]
    Pvc(DeleteResourceArgs),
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
pub struct DeleteClusterArgs {
    name: String,
    #[command(flatten)]
    config: ConfigFileArgs,
    #[arg(long, short, long_help = "Answer yes to confirmation")]
    pub yes: bool,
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
            DeleteCommands::Ingress(args) => {
                self.delete_resource(ResourceType::Ingress, args).await?
            }
            DeleteCommands::Cronjob(args) => {
                self.delete_resource(ResourceType::CronJob, args).await?
            }
            DeleteCommands::Secret(args) => {
                self.delete_resource(ResourceType::Secret, args).await?
            }
            DeleteCommands::Service(args) => {
                self.delete_resource(ResourceType::Service, args).await?
            }
            DeleteCommands::ClusterIssuer(args) => {
                self.delete_resource(ResourceType::ClusterIssuer, args)
                    .await?
            }
            DeleteCommands::Pvc(args) => self.delete_pvc(args).await?,
            DeleteCommands::Cluster(args) => self.delete_cluster(args).await?,
            DeleteCommands::Namespace(args) => {
                self.delete_resource(
                    ResourceType::Namespace,
                    DeleteResourceArgs {
                        name: args.name.clone(),
                        namespace: args.name,
                        config: args.config,
                    },
                )
                .await?
            }
        }
        Ok(())
    }

    async fn delete_resource(
        &self,
        r_type: ResourceType,
        args: DeleteResourceArgs,
    ) -> Result<(), SkateError> {
        // fetch state for resource type from nodes

        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let ssh_mgr = self.deps.get();
        let (conns, errors) = ssh_mgr
            .cluster_connect(config.active_cluster(args.config.context)?)
            .await;
        if errors.is_some() {
            eprintln!("{}", errors.unwrap())
        }

        let Some(conns) = conns else {
            return Err(anyhow!("failed to create cluster connections").into());
        };

        let mut results = vec![];
        let mut errors = vec![];

        for conn in conns.clients {
            match conn
                .remove_resource(r_type.clone(), &args.name, &args.namespace)
                .await
            {
                Ok(result) => {
                    if !result.0.is_empty() {
                        result
                            .0
                            .trim()
                            .split("\n")
                            .map(|line| format!("{} - {}", conn.node_name(), line))
                            .for_each(|line| println!("{}", line))
                    }
                    results.push(result)
                }
                Err(e) => errors.push(e.to_string()),
            }
        }

        match errors.is_empty() {
            false => Err(anyhow!("\n{}", errors.join("\n")).into()),
            true => {
                println!(
                    "{} deleted {} {}.{}",
                    CHECKBOX_EMOJI, r_type, args.name, args.namespace
                );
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
        if let Some(errors) = &errors {
            eprintln!("{}", errors)
        }
        let conns = conns.ok_or_else(|| anyhow!("failed to create cluster connections"))?;
        let state = Refresh::<D>::refreshed_state(&cluster.name, &conns, &config).await?;
        check_pvc_deletable(&state, &args.namespace, &args.name)?;
        self.delete_resource(ResourceType::PersistentVolumeClaim, args)
            .await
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
    if let Some(home) = pvc_home_node(&pvc)
        && !state
            .nodes
            .iter()
            .any(|n| n.node_name == home && n.host_info.is_some())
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

#[cfg(test)]
mod tests {
    use super::*;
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
}
