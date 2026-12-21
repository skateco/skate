use crate::apply::ApplyDeps;
use crate::config::{Cluster, Config};
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::refresh::{Refresh, RefreshDeps};
use crate::skate::ConfigFileArgs;
use crate::skatelet::JobArgs;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::InfoScope;
use anyhow::anyhow;
use clap::{Args, Subcommand};
use node::CreateNodeArgs;

pub(crate) mod node;

#[derive(Debug, Args)]
pub struct CreateArgs {
    #[command(flatten)]
    config: ConfigFileArgs,
    #[command(subcommand)]
    command: CreateCommands,
}

#[derive(Debug, Subcommand)]
pub enum CreateCommands {
    Node(CreateNodeArgs),
    Cluster(CreateClusterArgs),
    ClusterResources(CreateClusterResourcesArgs),
    Job(CreateJobArgs),
}

#[derive(Debug, Args)]
pub struct CreateClusterResourcesArgs {
    /// Accept the initial source ranges for stored Ingresses without prompting.
    #[arg(long)]
    accept_ingress_classes: bool,
    #[command(flatten)]
    config: ConfigFileArgs,
}

#[derive(Debug, Args)]
pub struct CreateJobArgs {
    #[command(flatten)]
    config: ConfigFileArgs,
    #[command(flatten)]
    args: JobArgs,
    #[arg(long, short, global = true, long_help = "Namespace of the resource.", default_value_t = String::from("default"))]
    namespace: String,
}

#[derive(Debug, Args)]
pub struct CreateClusterArgs {
    #[arg(
        long,
        long_help = "Configuration for skate.",
        default_value = "~/.skate/config.yaml"
    )]
    skateconfig: String,
    name: String,
    #[arg(long, long_help = "Default ssh user for connecting to nodes")]
    default_user: Option<String>,
    #[arg(long, long_help = "Default ssh key for connecting to nodes")]
    default_key: Option<String>,
    #[arg(
        long,
        long_help = "Ssh user for admin operations (provisioning, upgrades, the skate namespace). Defaults to the deploy user."
    )]
    admin_user: Option<String>,
    #[arg(
        long,
        long_help = "Ssh key for admin operations. Defaults to the deploy key."
    )]
    admin_key: Option<String>,
}

pub trait CreateDeps: With<dyn SshManager> + RefreshDeps + ApplyDeps {}

pub struct Create<D: CreateDeps> {
    pub deps: D,
}

impl<D: CreateDeps> Create<D> {
    pub async fn create(&self, args: CreateArgs) -> Result<(), SkateError> {
        match args.command {
            CreateCommands::Node(args) => node::create_node(&self.deps, args).await?,
            CreateCommands::ClusterResources(args) => self.create_cluster_resources(args).await?,
            CreateCommands::Cluster(args) => self.create_cluster(args).await?,
            CreateCommands::Job(args) => self.create_job(args).await?,
        }
        Ok(())
    }

    async fn create_cluster(&self, args: CreateClusterArgs) -> Result<(), SkateError> {
        let mut config = Config::load(Some(args.skateconfig.clone()))?;

        let cluster = Cluster {
            admin_user: args.admin_user,
            admin_key: args.admin_key,
            default_key: args.default_key,
            default_user: args.default_user,
            deploy_keys: vec![],
            name: args.name.clone(),
            ingress: Default::default(),
            policy: None,
            pinned_id_region: None,
            nodes: vec![],
        };

        if config.clusters.iter().any(|c| c.name == args.name) {
            return Err(anyhow!(
                "cluster by name of {} already exists in {}",
                args.name,
                args.skateconfig
            )
            .into());
        }

        config.clusters.push(cluster.clone());
        config.current_context = Some(args.name.clone());

        config.persist(Some(args.skateconfig.clone()))?;

        println!("added cluster {} to {}", args.name, args.skateconfig);

        Ok(())
    }

    async fn create_cluster_resources(
        &self,
        args: CreateClusterResourcesArgs,
    ) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;

        let cluster = config.active_cluster(args.config.context.clone())?;

        node::install_cluster_manifests(
            &self.deps,
            &args.config,
            cluster,
            args.accept_ingress_classes,
        )
        .await?;
        Ok(())
    }

    async fn create_job(&self, args: CreateJobArgs) -> Result<(), SkateError> {
        let (from_kind, from_name) = args
            .args
            .from
            .split_once("/")
            .ok_or("invalid --from".to_string())?;
        if from_kind != "cronjob" {
            return Err("only cronjob is supported".to_string().into());
        }

        let config = Config::load(Some(args.config.skateconfig.clone()))?;

        let cluster = config.active_cluster(args.config.context)?;

        let ssh_mgr = self.deps.get();

        let (conns, errors) = ssh_mgr.cluster_connect(cluster).await;
        if let Some(e) = errors {
            for e in e.errors {
                eprintln!("{} - {}", e.node_name, e.error)
            }
        };

        let conns = match conns {
            None => {
                return Err(anyhow!("failed to create cluster connections").into());
            }
            Some(c) => c,
        };

        let state = &Refresh::<D>::refreshed_state(
            &cluster.name,
            &conns,
            &config,
            &InfoScope::of(&[ResourceType::CronJob]),
        )
        .await?;

        crate::api::run_cronjob(
            &conns,
            state,
            &args.namespace,
            from_name,
            &args.args.name,
            args.args.wait,
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! Pins where `skate create job --from cronjob/<name>` starts the job (openspec change
    //! `web-ui-api-actions`, design D5).
    use super::*;
    use crate::node_client::HostInfo;
    use crate::test_helpers::cli_cluster::{Nodes, config_args};
    use crate::test_helpers::objects::{node_state, stored_record};
    use crate::test_helpers::ssh_mocks::MockNodeClient;
    use crate::test_helpers::tempdir::TempDir;

    const CRONJOB: &str = "apiVersion: batch/v1
kind: CronJob
metadata:
  name: nightly
  namespace: shop
spec:
  schedule: '0 3 * * *'
  jobTemplate:
    spec:
      template:
        spec:
          restartPolicy: Never
          containers:
          - name: job
            image: busybox
";

    /// A host holding the `nightly` CronJob.
    fn host_with_cronjob() -> HostInfo {
        let mut host = node_state("n").host_info.unwrap();
        host.system_info
            .as_mut()
            .unwrap()
            .resources
            .push(stored_record(CRONJOB, |_| {}));
        host
    }

    fn job_args(dir: &TempDir, from: &str, wait: bool) -> CreateArgs {
        CreateArgs {
            config: config_args(dir, None),
            command: CreateCommands::Job(CreateJobArgs {
                config: config_args(dir, None),
                args: JobArgs {
                    from: from.into(),
                    name: "nightly-manual".into(),
                    wait,
                },
                namespace: "shop".into(),
            }),
        }
    }

    #[tokio::test]
    async fn the_job_starts_on_the_node_holding_the_cronjob() {
        let dir = TempDir::new();
        let nodes = Nodes::new(vec![
            MockNodeClient::new("n1"),
            MockNodeClient::new("n2").with_host_info(host_with_cronjob()),
        ]);
        let create = Create {
            deps: nodes.clone(),
        };
        for wait in [false, true] {
            create
                .create(job_args(&dir, "cronjob/nightly", wait))
                .await
                .unwrap();
        }
        let jobs = |node: &MockNodeClient| {
            node.calls()
                .into_iter()
                .filter(|(op, _)| op == "create_job")
                .map(|(_, arg)| arg)
                .collect::<Vec<_>>()
        };
        assert!(jobs(&nodes.current[0]).is_empty());
        assert_eq!(
            jobs(&nodes.current[1]),
            vec![
                "shop cronjob/nightly nightly-manual false",
                "shop cronjob/nightly nightly-manual true"
            ]
        );
    }

    #[tokio::test]
    async fn a_failed_refresh_returns_an_error() {
        let dir = TempDir::new();
        let nodes = Nodes::new(vec![
            MockNodeClient::new("n1").failing_system_info("podman timed out"),
            MockNodeClient::new("n2").with_host_info(host_with_cronjob()),
        ]);
        let create = Create {
            deps: nodes.clone(),
        };
        let err = create
            .create(job_args(&dir, "cronjob/nightly", false))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("podman timed out"), "{err}");
        assert!(
            !nodes.current[1]
                .calls()
                .iter()
                .any(|(op, _)| op == "create_job"),
            "{:?}",
            nodes.current[1].calls()
        );
    }

    #[tokio::test]
    async fn a_missing_cronjob_or_another_kind_fails() {
        let dir = TempDir::new();
        let create = Create {
            deps: Nodes::new(vec![MockNodeClient::new("n1")]),
        };
        let err = create
            .create(job_args(&dir, "cronjob/nightly", false))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no cronjobs found"), "{err}");
        let err = create
            .create(job_args(&dir, "deployment/web", false))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("only cronjob is supported"), "{err}");
    }
}
