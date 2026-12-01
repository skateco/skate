use crate::apply::ApplyDeps;
use crate::config::{Cluster, Config};
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::refresh::{Refresh, RefreshDeps};
use crate::skate::ConfigFileArgs;
use crate::skatelet::JobArgs;
use crate::skatelet::database::resource::ResourceType;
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

        node::install_cluster_manifests(&self.deps, &args.config, cluster).await?;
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

        let state = &Refresh::<D>::refreshed_state(&cluster.name, &conns, &config)
            .await
            .expect("failed to refresh state");

        let cjobs = state.catalogue(
            None,
            &[ResourceType::CronJob],
            Some(&args.namespace),
            Some(&from_name),
        );

        if cjobs.is_empty() {
            return Err(anyhow!(
                "no cronjobs found by name of {} in namespace {}",
                args.args.from,
                args.namespace
            )
            .into());
        }

        let cjob = cjobs.first().unwrap();

        let node = state
            .nodes
            .iter()
            .find(|n| n.node_name == cjob.nodes.first().unwrap().node_name)
            .unwrap();

        let conn = conns.find(&node.node_name).unwrap();

        conn.create_job(
            &args.namespace,
            &args.args.from,
            &args.args.name,
            args.args.wait,
        )
        .await?;
        Ok(())
    }
}
