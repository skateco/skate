use crate::admin_session::AdminSession;
use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::node_client::{NodeClients, SecretValues};
use crate::refresh::{Refresh, RefreshDeps};
use crate::scheduler::{DefaultScheduler, Scheduler};
use crate::skate::ConfigFileArgs;
use crate::state::state::ClusterState;
use crate::supported_resources::SupportedResources;
use clap::{Args, Subcommand};
use std::error::Error;
use std::sync::Arc;

#[derive(Debug, Args)]
pub struct ClusterArgs {
    #[command(flatten)]
    config: ConfigFileArgs,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    #[command(
        long_about = "Re-apply all resources in the cluster. Useful after cordon/uncordon or node creation"
    )]
    Reschedule(RescheduleArgs),
    #[command(
        long_about = "Measure how fast each node sends to another, so moves of skate-movable volumes are estimated from a measurement. Each node sends 32 MiB to the fastest other node; the rates are saved in the cluster config."
    )]
    ProbeTransfer(ProbeTransferArgs),
}

#[derive(Debug, Args)]
pub struct ProbeTransferArgs {
    #[arg(
        long = "node",
        long_help = "Probe only this node; repeat for more. Default: every node"
    )]
    pub nodes: Vec<String>,
}

#[derive(Debug, Args)]
pub struct RescheduleArgs {
    #[command(flatten)]
    pub config: ConfigFileArgs,
    #[arg(long, long_help = "Will not affect the cluster if set to true")]
    pub dry_run: bool,
    #[arg(
        long,
        long_help = "Also spread each Deployment's replicas evenly over the schedulable nodes: a node runs at most ceil(replicas / nodes) of them, and up-to-date replicas over that move (following the Deployment's strategy) to nodes under it. Replicas mounting PVCs stay with their volumes."
    )]
    pub rebalance: bool,
}

pub trait ClusterDeps: With<dyn SshManager> + RefreshDeps {}

pub struct Cluster<D: ClusterDeps> {
    pub deps: D,
}

impl<D: ClusterDeps> Cluster<D> {
    pub async fn cluster(&self, global_args: ClusterArgs) -> Result<(), SkateError> {
        match global_args.command {
            Commands::Reschedule(args) => {
                let mut args = args;
                args.config = global_args.config;
                self.reschedule(args).await
            }
            Commands::ProbeTransfer(args) => self.probe_transfer(&global_args.config, args).await,
        }
    }

    pub async fn probe_transfer(
        &self,
        config_args: &ConfigFileArgs,
        args: ProbeTransferArgs,
    ) -> Result<(), SkateError> {
        let mut config = Config::load(Some(config_args.skateconfig.clone()))?;
        let mut cluster = config.active_cluster(config_args.context.clone())?.clone();
        let nodes = if args.nodes.is_empty() {
            cluster.nodes.iter().map(|n| n.name.clone()).collect()
        } else {
            for n in &args.nodes {
                if !cluster.nodes.iter().any(|c| c.name == *n) {
                    return Err(format!("node {} is not in cluster {}", n, cluster.name).into());
                }
            }
            args.nodes
        };
        let (conns, errors) = self.deps.get().cluster_connect(&cluster).await;
        if let Some(errors) = errors {
            eprintln!("{}", errors)
        }
        let conns = conns.ok_or("failed to get cluster connections".to_string())?;
        if crate::transfer_probe::probe_nodes(&mut cluster, &conns, &nodes, None).await {
            config.replace_cluster(&cluster)?;
            config.persist(Some(config_args.skateconfig.clone()))?;
        }
        Ok(())
    }

    pub async fn reschedule(&self, args: RescheduleArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        self.reschedule_with(
            &config,
            args.config.context,
            args.dry_run,
            args.rebalance,
            Arc::new(AdminSession::for_cli()),
        )
        .await
    }

    /// Re-applies every resource in the cluster. Reads state with Secret values included,
    /// through each deploy connection's admin side: the gateway redacts them, and
    /// re-applying a redacted Secret would overwrite its values on every node. Workloads
    /// are applied through the gateway, which only the deploy connection can reach.
    async fn reschedule_with(
        &self,
        config: &Config,
        context: Option<String>,
        dry_run: bool,
        rebalance: bool,
        session: Arc<AdminSession>,
    ) -> Result<(), SkateError> {
        let cluster = config.active_cluster(context)?;

        let (conns, errors) = self.deps.get().cluster_connect(cluster).await;
        if let Some(errors) = errors {
            eprintln!("{}", errors)
        }
        let conns = conns.ok_or("failed to get cluster connections".to_string())?;

        let lease = crate::write_lease::WriteLease::unless_dry_run(
            &conns,
            "skate cluster reschedule",
            dry_run,
        )
        .await?;
        let state = Refresh::<D>::refreshed_state_with_secret_values(
            &cluster.name,
            &conns,
            config,
            SecretValues::Include(session.cluster(&cluster.name)),
        )
        .await?;

        let watch = lease.as_ref().map(|l| l.watch());
        self.propagate_existing_resources(&conns, None, &state, dry_run, rebalance, session, watch)
            .await?;

        Ok(())
    }

    async fn propagate_existing_resources(
        &self,
        all_conns: &NodeClients,
        exclude_donor_node: Option<&str>,
        state: &ClusterState,
        dry_run: bool,
        rebalance: bool,
        session: Arc<AdminSession>,
        lease: Option<crate::write_lease::LeaseWatch>,
    ) -> Result<(), Box<dyn Error>> {
        let catalogue = state.catalogue(None, &[], None, None);

        let all_manifests: Result<Vec<SupportedResources>, _> = catalogue
            .iter()
            .map(|item| SupportedResources::from_record(item.object))
            .collect();
        let all_manifests = all_manifests?;

        let mut filtered_state = state.clone();
        filtered_state
            .nodes
            .retain(|n| exclude_donor_node.is_none() || n.node_name != exclude_donor_node.unwrap());

        println!(
            "rescheduling {} resources across {} nodes",
            all_manifests.len(),
            filtered_state.nodes.len()
        );

        let scheduler = DefaultScheduler::with_admin_session(session)
            .rebalancing(rebalance)
            .watching(lease);

        scheduler
            .schedule(all_conns, &mut filtered_state, all_manifests, dry_run)
            .await?
            .check()?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Cluster as ClusterConfig, Node};
    use crate::node_client::{NodeClient, NodeClientError, NodeClientErrors};
    use crate::test_helpers::ssh_mocks::MockNodeClient;
    use async_trait::async_trait;

    /// Hands out `client` on the deploy path, which carries the admin connection too;
    /// the admin-only path panics, since its connections can't reach the gateway.
    struct DeploySsh {
        client: MockNodeClient,
    }

    #[async_trait]
    impl SshManager for DeploySsh {
        async fn node_connect(
            &self,
            _: &ClusterConfig,
            _: &Node,
        ) -> Result<Box<dyn NodeClient>, NodeClientError> {
            panic!("deploy path used")
        }
        async fn cluster_connect(
            &self,
            _: &ClusterConfig,
        ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
            (
                Some(NodeClients {
                    clients: vec![Box::new(self.client.clone())],
                }),
                None,
            )
        }
        async fn cluster_connect_admin(
            &self,
            _: &ClusterConfig,
        ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
            panic!("admin-only connections can't apply workloads through the gateway")
        }
    }

    struct TestDeps {
        client: MockNodeClient,
    }
    impl With<dyn SshManager> for TestDeps {
        fn get(&self) -> Box<dyn SshManager> {
            Box::new(DeploySsh {
                client: self.client.clone(),
            })
        }
    }
    impl RefreshDeps for TestDeps {}
    impl ClusterDeps for TestDeps {}

    fn config() -> Config {
        Config {
            current_context: Some("test".to_string()),
            clusters: vec![ClusterConfig {
                name: "test".to_string(),
                nodes: vec![Node {
                    name: "node-1".to_string(),
                    host: "127.0.0.1".to_string(),
                    subnet_cidr: "20.1.0.0/16".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }

    // Rescheduling re-applies what it read, so reading Secrets redacted would overwrite
    // every Secret with its redacted copy. Workloads still go through the gateway, so it
    // connects over the deploy path and reads Secrets through that connection's admin side.
    #[tokio::test]
    async fn reschedule_reads_secret_values_over_deploy_connections() {
        let client = MockNodeClient::new("node-1");
        let cluster = Cluster {
            deps: TestDeps {
                client: client.clone(),
            },
        };
        let session = Arc::new(AdminSession::with_password(Some("pw".to_string().into())));
        cluster
            .reschedule_with(&config(), None, true, false, session)
            .await
            .unwrap();
        let calls = client.calls();
        // a dry run takes no write lease
        assert_eq!(calls[0].0, "get_node_system_info", "{calls:?}");
        assert!(calls[0].1.starts_with("Include"), "{calls:?}");
    }

    #[tokio::test]
    async fn reschedule_honours_context() {
        use crate::test_helpers::cli_cluster::{Nodes, OTHER, config_args};
        use crate::test_helpers::tempdir::TempDir;
        let dir = TempDir::new();
        let nodes = Nodes::new(vec![MockNodeClient::new("n1")]);
        let args = config_args(&dir, Some(OTHER));
        let config = Config::load(Some(args.skateconfig.clone())).unwrap();
        let cluster = Cluster {
            deps: nodes.clone(),
        };
        let session = Arc::new(AdminSession::with_password(Some("pw".to_string().into())));
        cluster
            .reschedule_with(&config, args.context, true, false, session)
            .await
            .unwrap();
        assert_eq!(nodes.connected(), vec![OTHER]);
        assert!(nodes.current[0].calls().is_empty());
    }

    #[tokio::test]
    async fn reschedule_reapplies_configmaps_to_nodes_missing_them() {
        let mut holder = crate::test_helpers::objects::node_state("node-1");
        holder
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources = vec![crate::test_helpers::objects::stored_record(
            "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: app-config, namespace: web}\ndata: {A: b}\n",
            |_| {},
        )];
        let state = ClusterState {
            cluster_name: "test".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![holder, crate::test_helpers::objects::node_state("node-2")],
        };
        let node1 = MockNodeClient::new("node-1");
        let node2 = MockNodeClient::new("node-2");
        let conns = NodeClients {
            clients: vec![Box::new(node1.clone()), Box::new(node2.clone())],
        };
        let cluster = Cluster {
            deps: TestDeps {
                client: node1.clone(),
            },
        };
        cluster
            .propagate_existing_resources(
                &conns,
                None,
                &state,
                false,
                false,
                Arc::new(AdminSession::with_password(None)),
                None,
            )
            .await
            .unwrap();
        let applied = |c: &MockNodeClient| {
            c.calls()
                .into_iter()
                .filter(|(op, m)| op == "apply_resource" && m.contains("kind: ConfigMap"))
                .count()
        };
        // node-1 already holds it unchanged; node-2 gets it
        assert_eq!(applied(&node1), 0);
        assert_eq!(applied(&node2), 1);
    }
}
