use crate::admin_session::AdminSession;
use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::node_client::{NodeClients, SecretValues};
use crate::refresh::{Refresh, RefreshDeps};
use crate::scheduler::DefaultScheduler;
use crate::skate::ConfigFileArgs;
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::ClusterState;
use crate::supported_resources::SupportedResources;
use clap::{Args, Subcommand};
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
    #[command(
        long_about = "Pin each node's SSH host key in the cluster config, so every later connection checks it. Nodes already pinned are left alone unless --replace is given. A key listed in ~/.ssh/known_hosts is pinned without asking; otherwise its fingerprint is shown for you to confirm."
    )]
    PinHostKeys(PinHostKeysArgs),
}

#[derive(Debug, Args)]
pub struct PinHostKeysArgs {
    #[arg(
        long = "node",
        long_help = "Pin only this node; repeat for more. Default: every node"
    )]
    pub nodes: Vec<String>,
    #[arg(
        long,
        long_help = "Re-pin nodes that already have a key, after a node was reinstalled. A changed key is shown next to the pinned one and asked about."
    )]
    pub replace: bool,
    #[arg(
        long,
        long_help = "The SHA256 fingerprint the key must have (SHA256:...), as `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` prints it on the node. Needs exactly one --node."
    )]
    pub host_key_fingerprint: Option<String>,
    #[arg(short, long, long_help = "Pin keys without asking")]
    pub yes: bool,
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
            Commands::PinHostKeys(args) => self.pin_host_keys(&global_args.config, args).await,
        }
    }

    pub async fn pin_host_keys(
        &self,
        config_args: &ConfigFileArgs,
        args: PinHostKeysArgs,
    ) -> Result<(), SkateError> {
        let mut config = Config::load(Some(config_args.skateconfig.clone()))?;
        let mut cluster = config.active_cluster(config_args.context.clone())?.clone();
        for n in &args.nodes {
            if !cluster.nodes.iter().any(|c| c.name == *n) {
                return Err(format!("node {} is not in cluster {}", n, cluster.name).into());
            }
        }
        if args.host_key_fingerprint.is_some() && args.nodes.len() != 1 {
            return Err("--host-key-fingerprint needs exactly one --node"
                .to_string()
                .into());
        }

        let mgr = self.deps.get();
        let mut errors = vec![];
        let mut changed = false;
        for node in cluster.nodes.iter_mut() {
            if !args.nodes.is_empty() && !args.nodes.contains(&node.name) {
                continue;
            }
            if node.host_key.is_some() && !args.replace {
                println!(
                    "node {}: already pinned ({})",
                    node.name,
                    crate::host_key::fingerprint_of(node.host_key.as_deref().unwrap_or_default())
                );
                continue;
            }
            let presented = match mgr.fetch_host_key(node).await {
                Ok(Some(k)) => k,
                Ok(None) => continue,
                Err(e) => {
                    errors.push(format!("node {}: {}", node.name, e));
                    continue;
                }
            };
            let ask = |prompt: &str| args.yes || crate::drain::ask(prompt);
            let trust = match args.host_key_fingerprint.as_deref() {
                Some(fp) => crate::host_key::Trust::Fingerprint(fp),
                None => crate::host_key::Trust::Ask(&ask),
            };
            match crate::host_key::decide_for(
                node,
                node.host_key.as_deref(),
                args.replace,
                &presented,
                trust,
            ) {
                Ok(line) => {
                    let fp = crate::host_key::fingerprint(&presented);
                    if node.host_key.as_deref() == Some(line.as_str()) {
                        println!("node {}: unchanged ({})", node.name, fp);
                    } else {
                        println!("node {}: pinned {}", node.name, fp);
                        node.host_key = Some(line);
                        changed = true;
                    }
                }
                Err(e) => errors.push(e),
            }
        }
        if changed {
            config.replace_cluster(&cluster)?;
            config.persist(Some(config_args.skateconfig.clone()))?;
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("\n").into())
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
    ) -> Result<(), SkateError> {
        let catalogue = state.catalogue(None, &[], None, None);

        let all_manifests: Result<Vec<SupportedResources>, _> = catalogue
            .iter()
            .filter(|item| item.object.resource_type != ResourceType::Namespace)
            .map(|item| SupportedResources::from_record(item.object))
            .collect();
        let all_manifests = crate::scheduler::node_ports::prepare_replan(state, all_manifests?);

        let inventory = crate::namespace_plan::Inventory::read(all_conns, state).await;
        let stage = crate::namespace_plan::prepare(
            all_conns,
            &inventory,
            all_manifests,
            session.cluster(&state.cluster_name),
            lease.as_ref(),
            dry_run,
        )
        .await;
        if !dry_run {
            crate::tombstones::report(
                &crate::tombstones::settle(all_conns, state, &[], &[], &stage.blocked).await,
            );
        }

        let mut filtered_state = state.clone();
        filtered_state
            .nodes
            .retain(|n| exclude_donor_node.is_none() || n.node_name != exclude_donor_node.unwrap());

        println!(
            "rescheduling {} resources across {} nodes",
            stage.objects.len(),
            filtered_state.nodes.len()
        );

        let scheduler = DefaultScheduler::with_admin_session(session)
            .rebalancing(rebalance)
            .watching(lease);

        crate::namespace_plan::finish(
            stage.errors,
            crate::apply::schedule_resources(
                &scheduler,
                all_conns,
                &mut filtered_state,
                stage.objects,
                dry_run,
            )
            .await,
        )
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
        let lease = crate::write_lease::WriteLease::acquire(&conns, "reschedule test")
            .await
            .unwrap();
        cluster
            .propagate_existing_resources(
                &conns,
                None,
                &state,
                false,
                false,
                Arc::new(AdminSession::with_password(None)),
                Some(lease.watch()),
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

    #[tokio::test]
    async fn reschedule_never_selects_a_namespace_copy_for_repair() {
        use crate::test_helpers::objects::{node_state, stored_record};
        use crate::test_helpers::ssh_mocks::namespace_record;
        let namespace = |grant: &str, generation: i64| {
            let mut manifest = k8s_openapi::api::core::v1::Namespace::default();
            manifest.metadata.name = Some("monitor".into());
            manifest.metadata.generation = Some(generation);
            manifest.metadata.annotations =
                Some([(crate::namespaces::GRANTS.into(), grant.into())].into());
            namespace_record(&manifest)
        };
        let left = namespace("hostPID: true", 1);
        let right = namespace("hostIPC: true", 2);
        let mut a = node_state("node-1");
        a.host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources = vec![
            left.clone(),
            stored_record(
                "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: config, namespace: monitor}\n",
                |_| {},
            ),
        ];
        let mut b = node_state("node-2");
        b.host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources = vec![right.clone()];
        let state = ClusterState {
            cluster_name: "test".into(),
            nodes: vec![a, b],
            ..Default::default()
        };
        let node1 = MockNodeClient::new("node-1").with_namespaces(vec![left]);
        let node2 = MockNodeClient::new("node-2").with_namespaces(vec![right]);
        let conns = NodeClients {
            clients: vec![Box::new(node1.clone()), Box::new(node2.clone())],
        };
        let cluster = Cluster {
            deps: TestDeps {
                client: node1.clone(),
            },
        };
        let lease = crate::write_lease::WriteLease::acquire(&conns, "reschedule test")
            .await
            .unwrap();
        let error = cluster
            .propagate_existing_resources(
                &conns,
                None,
                &state,
                false,
                false,
                Arc::new(AdminSession::with_password(None)),
                Some(lease.watch()),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("monitor") && error.contains("node-1") && error.contains("node-2"),
            "{error}"
        );
        for node in [node1, node2] {
            assert!(
                node.calls()
                    .iter()
                    .all(|(op, _)| op != "mutate_namespace" && op != "apply_resource")
            );
        }
    }

    struct KeySsh {
        key: russh::keys::PublicKey,
    }

    #[async_trait]
    impl SshManager for KeySsh {
        async fn node_connect(
            &self,
            _: &ClusterConfig,
            _: &Node,
        ) -> Result<Box<dyn NodeClient>, NodeClientError> {
            panic!("pinning doesn't log in")
        }
        async fn cluster_connect(
            &self,
            _: &ClusterConfig,
        ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
            panic!("pinning doesn't log in")
        }
        async fn fetch_host_key(&self, _: &Node) -> Result<Option<russh::keys::PublicKey>, String> {
            Ok(Some(self.key.clone()))
        }
    }

    struct KeyDeps {
        key: russh::keys::PublicKey,
    }
    impl With<dyn SshManager> for KeyDeps {
        fn get(&self) -> Box<dyn SshManager> {
            Box::new(KeySsh {
                key: self.key.clone(),
            })
        }
    }
    impl RefreshDeps for KeyDeps {}
    impl ClusterDeps for KeyDeps {}

    fn config_file(test: &str, pinned: Option<String>) -> ConfigFileArgs {
        let mut config = config();
        config.clusters[0].nodes[0].host = "node-1.skate-test.invalid".to_string();
        config.clusters[0].nodes[0].host_key = pinned;
        let path =
            std::env::temp_dir().join(format!("skate-pin-{}-{}.yaml", test, std::process::id()));
        let path = path.display().to_string();
        config.persist(Some(path.clone())).unwrap();
        ConfigFileArgs {
            skateconfig: path,
            context: None,
        }
    }

    fn pinned_key(args: &ConfigFileArgs) -> Option<String> {
        Config::load(Some(args.skateconfig.clone()))
            .unwrap()
            .clusters[0]
            .nodes[0]
            .host_key
            .clone()
    }

    fn pin_args(replace: bool, fingerprint: Option<String>) -> PinHostKeysArgs {
        PinHostKeysArgs {
            nodes: if fingerprint.is_some() {
                vec!["node-1".to_string()]
            } else {
                vec![]
            },
            replace,
            host_key_fingerprint: fingerprint,
            yes: true,
        }
    }

    #[tokio::test]
    async fn pin_host_keys_pins_an_unpinned_node() {
        let key = crate::host_key::test_key(1);
        let args = config_file("unpinned", None);
        let cluster = Cluster {
            deps: KeyDeps { key: key.clone() },
        };
        cluster
            .pin_host_keys(&args, pin_args(false, None))
            .await
            .unwrap();
        assert_eq!(pinned_key(&args), Some(crate::host_key::encode(&key)));
    }

    #[tokio::test]
    async fn pin_host_keys_leaves_a_pinned_node_alone_without_replace() {
        let old = crate::host_key::encode(&crate::host_key::test_key(1));
        let args = config_file("pinned", Some(old.clone()));
        let cluster = Cluster {
            deps: KeyDeps {
                key: crate::host_key::test_key(2),
            },
        };
        cluster
            .pin_host_keys(&args, pin_args(false, None))
            .await
            .unwrap();
        assert_eq!(pinned_key(&args), Some(old));
    }

    #[tokio::test]
    async fn pin_host_keys_replaces_a_changed_key_with_replace() {
        let new = crate::host_key::test_key(2);
        let args = config_file(
            "replace",
            Some(crate::host_key::encode(&crate::host_key::test_key(1))),
        );
        let cluster = Cluster {
            deps: KeyDeps { key: new.clone() },
        };
        cluster
            .pin_host_keys(&args, pin_args(true, None))
            .await
            .unwrap();
        assert_eq!(pinned_key(&args), Some(crate::host_key::encode(&new)));
    }

    #[tokio::test]
    async fn pin_host_keys_refuses_a_key_with_another_fingerprint() {
        let args = config_file("fingerprint", None);
        let cluster = Cluster {
            deps: KeyDeps {
                key: crate::host_key::test_key(2),
            },
        };
        let expected = crate::host_key::fingerprint(&crate::host_key::test_key(1));
        let err = cluster
            .pin_host_keys(&args, pin_args(false, Some(expected)))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not the expected"), "{err}");
        assert_eq!(pinned_key(&args), None);
    }
}
