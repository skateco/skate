use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::refresh::{Refresh, RefreshDeps};
use crate::scheduler::{DefaultScheduler, pvc_label};
use crate::skate::ConfigFileArgs;
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::ClusterState;
use crate::storage::{pvc_home_node, pvc_stale_copies};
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
    #[command(aliases(["configmaps", "cm"]))]
    Configmap(DeleteResourceArgs),
    Deployment(DeleteResourceArgs),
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

    /// Removes a stale copy left by a move (openspec `add-movable-storage-class`).
    async fn delete_stale_copy(&self, args: DeleteStaleCopyArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let cluster = config.active_cluster(args.config.context.clone())?;
        let (conns, errors) = self.deps.get().cluster_connect(cluster).await;
        if let Some(errors) = &errors {
            eprintln!("{}", errors)
        }
        let conns = conns.ok_or_else(|| anyhow!("failed to create cluster connections"))?;
        let mut state = Refresh::<D>::refreshed_state(&cluster.name, &conns, &config).await?;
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
                vec![(
                    "remove_resource".to_string(),
                    "deployment web shop".to_string()
                )]
            );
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
