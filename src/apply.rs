use crate::admin_session::AdminSession;
use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::node_client::NodeClients;
use crate::refresh::{Refresh, RefreshDeps};
use crate::scheduler::{DefaultScheduler, Scheduler};
use crate::skate::ConfigFileArgs;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::InfoScope;
use crate::state::state::ClusterState;
use crate::supported_resources::SupportedResources;
use crate::validation::validate_resource_names;
use anyhow::anyhow;
use clap::Args;
use itertools::{Either, Itertools};
use serde::Deserialize;
use serde_yaml::Value;
use std::error::Error;
use std::io::Read;
use std::sync::Arc;
use std::{fs, io};

#[derive(Debug, Args)]
#[command(arg_required_else_help(true))]
pub struct ApplyArgs {
    #[arg(
        short,
        long,
        long_help = "The files that contain the configurations to apply."
    )]
    pub filename: Vec<String>,
    #[arg(long, default_value_t = - 1, long_help = "Period of time in seconds given to the resource to terminate gracefully. Ignored if negative. Set to 1 for \
immediate shutdown.")]
    pub grace_period: i32,
    #[command(flatten)]
    pub config: ConfigFileArgs,
    #[arg(long, long_help = "Will not affect the cluster if set to true")]
    pub dry_run: bool,
}

pub(crate) type Precondition<'a> = &'a (dyn Fn(&ClusterState) -> Result<(), SkateError> + Sync);

pub trait ApplyDeps: With<dyn SshManager> + RefreshDeps {}

pub struct Apply<D: ApplyDeps> {
    pub deps: D,
}

impl<D: ApplyDeps> Apply<D> {
    pub async fn apply(deps: &D, args: ApplyArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig))?;
        let objects = read_manifests(args.filename)?;
        Self::apply_supported_resources(deps, &config, args.config.context, objects, args.dry_run)
            .await
    }

    pub async fn apply_self(&self, args: ApplyArgs) -> Result<(), SkateError> {
        Self::apply(&self.deps, args).await
    }

    pub(crate) async fn apply_supported_resources(
        deps: &D,
        config: &Config,
        context: Option<String>,
        resources: Vec<SupportedResources>,
        dry_run: bool,
    ) -> Result<(), SkateError> {
        Self::apply_checked(deps, config, context, resources, dry_run, None).await
    }

    /// As [`Self::apply_supported_resources`], but `precondition` sees the state read
    /// under the write lease and stops the apply before anything is written if it fails.
    pub(crate) async fn apply_checked(
        deps: &D,
        config: &Config,
        context: Option<String>,
        resources: Vec<SupportedResources>,
        dry_run: bool,
        precondition: Option<Precondition<'_>>,
    ) -> Result<(), SkateError> {
        Self::apply_checked_with_admin(
            deps,
            config,
            context,
            resources,
            dry_run,
            precondition,
            Arc::new(AdminSession::for_cli()),
        )
        .await
    }

    pub(crate) async fn apply_checked_with_admin(
        deps: &D,
        config: &Config,
        context: Option<String>,
        resources: Vec<SupportedResources>,
        dry_run: bool,
        precondition: Option<Precondition<'_>>,
        admin: Arc<AdminSession>,
    ) -> Result<(), SkateError> {
        // fix up and validate before connecting, so invalid manifests fail early
        let objects: Vec<Result<_, _>> = resources
            .into_iter()
            .map(|sr| {
                let sr = sr.fixup()?;
                validate_resource_names(&sr)
                    .map_err(|e| Box::<dyn Error>::from(format!("{}: {}", sr, e)))?;
                Ok::<_, Box<dyn Error>>(sr)
            })
            .collect();

        // gather errors
        let (objects, errors): (Vec<_>, Vec<_>) = objects.into_iter().partition_map(|r| match r {
            Ok(o) => Either::Left(o),
            Err(e) => Either::Right(e),
        });

        if !errors.is_empty() {
            for e in errors {
                eprintln!("{}", e);
            }

            return Err(anyhow!("some resources were invalid").into());
        }
        crate::namespace_plan::validate_explicit(&objects)?;

        let cluster = config.active_cluster(context)?;
        let ssh_manager = deps.get();
        let (conns, errors) = ssh_manager.cluster_connect(cluster).await;
        if let Some(e) = errors {
            for e in e.errors {
                eprintln!("{} - {}", e.node_name, e.error)
            }
        };

        if conns.is_none() {
            return Err(anyhow!("failed to create cluster connections").into());
        };

        let conns = conns.ok_or("no clients".to_string())?;

        let kinds: Vec<ResourceType> = objects.iter().map(Into::into).collect();
        let lease =
            crate::write_lease::WriteLease::unless_dry_run(&conns, "skate apply", dry_run).await?;
        let mut state = Refresh::<D>::refreshed_state(
            &cluster.name,
            &conns,
            config,
            &InfoScope::placing(&kinds),
        )
        .await?;

        let inventory = crate::namespace_plan::Inventory::read(&conns, &state).await;
        inventory.populate_state(&mut state);
        if let Some(check) = precondition {
            if kinds.contains(&ResourceType::Namespace) {
                inventory.require_complete()?;
            }
            check(&state)?;
        }

        let keep: Vec<_> = objects
            .iter()
            .map(|o| (Into::<ResourceType>::into(o), o.name()))
            .collect();
        let watch = lease.as_ref().map(|l| l.watch());
        let stage = crate::namespace_plan::prepare(
            &conns,
            &inventory,
            objects,
            admin.cluster(&cluster.name),
            watch.as_ref(),
            dry_run,
        )
        .await;
        if !dry_run {
            crate::tombstones::report(
                &crate::tombstones::settle(&conns, &state, &kinds, &keep, &stage.blocked).await,
            );
        }

        let scheduler = DefaultScheduler::with_admin_session(admin).watching(watch);
        crate::namespace_plan::finish(
            stage.errors,
            schedule_resources(&scheduler, &conns, &mut state, stage.objects, dry_run).await,
        )
    }
}

/// Schedules `objects` and fails if any operation failed. The scheduler prints each
/// operation's outcome as it goes; per-operation failures (a node rejecting a resource,
/// say) are recorded on the operation rather than returned, so they're checked here to
/// set the exit code.
pub(crate) async fn schedule_resources(
    scheduler: &dyn Scheduler,
    conns: &NodeClients,
    state: &mut ClusterState,
    objects: Vec<SupportedResources>,
    dry_run: bool,
) -> Result<(), SkateError> {
    let result = match scheduler.schedule(conns, state, objects, dry_run).await {
        Ok(result) => result,
        Err(e) => {
            eprintln!("{}", e);
            return Err(anyhow!("failed to schedule resources").into());
        }
    };
    result.check()?;
    Ok(())
}

pub fn read_manifests(filenames: Vec<String>) -> Result<Vec<SupportedResources>, Box<dyn Error>> {
    let mut result: Vec<SupportedResources> = Vec::new();

    let num_filenames = filenames.len();

    for filename in filenames {
        let str_file = {
            if num_filenames == 1 && filename == "-" {
                let mut stdin = io::stdin();
                let mut buffer = String::new();
                stdin.read_to_string(&mut buffer)?;
                buffer
            } else {
                fs::read_to_string(filename).expect("failed to read file")
            }
        };
        for document in serde_yaml::Deserializer::from_str(&str_file) {
            let value = Value::deserialize(document).expect("failed to read document");
            if let Value::Mapping(_) = &value {
                result.extend(resources_from_document(&value)?)
            }
        }
    }
    Ok(result)
}

/// A document is either a single resource or a `kind: List` whose `items` are
/// each a resource (the shape `skate get -o yaml` emits). Nested Lists are not supported.
pub(crate) fn resources_from_document(
    value: &Value,
) -> Result<Vec<SupportedResources>, Box<dyn Error>> {
    let is_list = value.get("kind").and_then(Value::as_str) == Some("List");
    let items = match value.get("items") {
        Some(Value::Sequence(items)) if is_list => items,
        _ => return Ok(vec![SupportedResources::try_from(value)?]),
    };
    items
        .iter()
        .map(|item| {
            if !matches!(item, Value::Mapping(_)) {
                return Err(anyhow!("List items must be mappings").into());
            }
            if item.get("kind").and_then(Value::as_str) == Some("List") {
                return Err(anyhow!("nested Lists are not supported").into());
            }
            SupportedResources::try_from(item)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Cluster, Node};
    use crate::test_helpers::objects::node_state;
    use crate::test_helpers::ssh_mocks::{MockNodeClient, MockSshManager, namespace_record};
    use k8s_openapi::api::batch::v1::{CronJob, CronJobSpec};
    use k8s_openapi::api::core::v1::Service;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    struct TestDeps {}

    // MockSshManager panics on connect, so any test that returns normally never connected
    impl With<dyn SshManager> for TestDeps {
        fn get(&self) -> Box<dyn SshManager> {
            Box::new(MockSshManager {})
        }
    }
    impl RefreshDeps for TestDeps {}
    impl ApplyDeps for TestDeps {}

    fn config() -> Config {
        Config {
            current_context: Some("test".to_string()),
            clusters: vec![Cluster {
                name: "test".to_string(),
                admin_user: None,
                admin_key: None,
                default_user: None,
                default_key: None,
                deploy_keys: vec![],
                ingress: Default::default(),
                pinned_id_region: None,
                nodes: vec![Node {
                    name: "node-1".to_string(),
                    host: "127.0.0.1".to_string(),
                    subnet_cidr: "20.1.0.0/16".to_string(),
                    ..Default::default()
                }],
            }],
        }
    }

    fn meta(name: &str, ns: &str) -> ObjectMeta {
        ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some(ns.to_string()),
            ..Default::default()
        }
    }

    fn cronjob(name: &str, ns: &str) -> SupportedResources {
        SupportedResources::CronJob(CronJob {
            metadata: meta(name, ns),
            spec: Some(CronJobSpec {
                schedule: "* * * * *".to_string(),
                ..Default::default()
            }),
            status: None,
        })
    }

    fn service(name: &str, ns: &str) -> SupportedResources {
        SupportedResources::Service(Service {
            metadata: meta(name, ns),
            ..Default::default()
        })
    }

    async fn apply(resources: Vec<SupportedResources>) -> Result<(), SkateError> {
        Apply::<TestDeps>::apply_supported_resources(
            &TestDeps {},
            &config(),
            None,
            resources,
            false,
        )
        .await
    }

    #[tokio::test]
    async fn apply_takes_the_write_lease_before_reading_the_cluster() {
        use crate::test_helpers::cli_cluster::{Nodes, config_args};
        use crate::test_helpers::tempdir::TempDir;
        let dir = TempDir::new();
        let host = || node_state("n").host_info.unwrap();
        let manifest = dir.path().join("pod.yaml");
        fs::write(
            &manifest,
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: web\n  namespace: default\nspec:\n  containers:\n  - name: c\n    image: busybox\n",
        )
        .unwrap();
        for dry_run in [false, true] {
            let nodes = Nodes::new(vec![
                MockNodeClient::new("n1").with_host_info(host()),
                MockNodeClient::new("n2").with_host_info(host()),
            ]);
            Apply::apply(
                &nodes,
                ApplyArgs {
                    filename: vec![manifest.to_string_lossy().to_string()],
                    grace_period: -1,
                    config: config_args(&dir, None),
                    dry_run,
                },
            )
            .await
            .unwrap();
            let ops: Vec<_> = nodes.current[0]
                .calls()
                .into_iter()
                .map(|(op, _)| op)
                .collect();
            match dry_run {
                false => {
                    assert_eq!(ops[0], "take_write_lease", "{ops:?}");
                    assert_eq!(ops[1], "get_node_system_info", "{ops:?}");
                    // The scheduler may place the pod on either node.
                    let applied = nodes
                        .current
                        .iter()
                        .filter(|node| node.calls().iter().any(|(op, _)| op == "apply_resource"));
                    assert_eq!(applied.count(), 1, "{ops:?}");
                }
                true => assert!(!ops.contains(&"take_write_lease".to_string()), "{ops:?}"),
            }
        }
    }

    #[tokio::test]
    async fn apply_honours_context() {
        use crate::test_helpers::cli_cluster::{Nodes, OTHER, config_args};
        use crate::test_helpers::tempdir::TempDir;
        let dir = TempDir::new();
        let host = || node_state("n").host_info.unwrap();
        let mut nodes = Nodes::new(vec![MockNodeClient::new("n1").with_host_info(host())]);
        nodes.other = vec![
            MockNodeClient::new("o1").with_host_info(host()),
            MockNodeClient::new("o2").with_host_info(host()),
        ];
        let manifest = dir.path().join("pod.yaml");
        fs::write(
            &manifest,
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: web\n  namespace: default\nspec:\n  containers:\n  - name: c\n    image: busybox\n",
        )
        .unwrap();
        Apply::apply(
            &nodes,
            ApplyArgs {
                filename: vec![manifest.to_string_lossy().to_string()],
                grace_period: -1,
                config: config_args(&dir, Some(OTHER)),
                dry_run: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(nodes.connected(), vec![OTHER]);
        assert!(nodes.current[0].calls().is_empty());
    }

    fn grant_namespace(name: &str) -> k8s_openapi::api::core::v1::Namespace {
        k8s_openapi::api::core::v1::Namespace {
            metadata: ObjectMeta {
                name: Some(name.into()),
                annotations: Some(
                    [(crate::namespaces::GRANTS.into(), "hostPID: true".into())].into(),
                ),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn secret(name: &str, namespace: &str) -> SupportedResources {
        SupportedResources::Secret(k8s_openapi::api::core::v1::Secret {
            metadata: meta(name, namespace),
            ..Default::default()
        })
    }

    async fn apply_to(
        nodes: &crate::test_helpers::cli_cluster::Nodes,
        resources: Vec<SupportedResources>,
        dry_run: bool,
    ) -> Result<(), SkateError> {
        use crate::test_helpers::cli_cluster::config_args;
        use crate::test_helpers::tempdir::TempDir;
        let dir = TempDir::new();
        let args = config_args(&dir, None);
        let config = Config::load(Some(args.skateconfig)).unwrap();
        Apply::apply_checked_with_admin(
            nodes,
            &config,
            None,
            resources,
            dry_run,
            None,
            Arc::new(AdminSession::with_password(Some("pw".to_string().into()))),
        )
        .await
    }

    fn node_client(name: &str) -> MockNodeClient {
        MockNodeClient::new(name).with_host_info(node_state(name).host_info.unwrap())
    }

    fn calls(client: &MockNodeClient, op: &str) -> Vec<String> {
        client
            .calls()
            .into_iter()
            .filter_map(|(kind, name)| (kind == op).then_some(name))
            .collect()
    }

    #[tokio::test]
    async fn explicit_namespaces_in_later_files_and_list_items_prepare_before_secrets() {
        use crate::test_helpers::cli_cluster::Nodes;
        use crate::test_helpers::tempdir::TempDir;
        let dir = TempDir::new();
        let first = dir.path().join("first.yaml");
        let second = dir.path().join("second.yaml");
        fs::write(
            &first,
            "apiVersion: v1\nkind: Secret\nmetadata: {name: db, namespace: monitor}\n",
        )
        .unwrap();
        fs::write(
            &second,
            r#"apiVersion: v1
kind: List
items:
  - apiVersion: v1
    kind: Secret
    metadata: {name: tls, namespace: monitor}
  - apiVersion: v1
    kind: Namespace
    metadata:
      name: monitor
      annotations:
        admission.skate.io/grants: "hostPID: true"
"#,
        )
        .unwrap();
        let resources = read_manifests(vec![
            first.to_string_lossy().to_string(),
            second.to_string_lossy().to_string(),
        ])
        .unwrap();
        let nodes = Nodes::new(vec![node_client("n1"), node_client("n2")]);
        apply_to(&nodes, resources, false).await.unwrap();
        for node in &nodes.current {
            let ops = node.calls();
            let namespace = ops
                .iter()
                .position(|(op, arg)| op == "mutate_namespace" && arg == "admin monitor")
                .unwrap();
            let secret = ops
                .iter()
                .position(|(op, _)| op == "apply_resource")
                .unwrap();
            assert!(namespace < secret, "{ops:?}");
            assert_eq!(calls(node, "mutate_namespace"), ["admin monitor"]);
        }
    }

    #[tokio::test]
    async fn secret_first_use_is_deploy_only_and_includes_cordoned_nodes() {
        use crate::node_client::NodeClient;
        use crate::test_helpers::cli_cluster::Nodes;
        let mut cordoned = node_state("n2").host_info.unwrap();
        cordoned.system_info.as_mut().unwrap().cordoned = true;
        let nodes = Nodes::new(vec![
            node_client("n1"),
            MockNodeClient::new("n2").with_host_info(cordoned),
        ]);
        let resources = vec![secret("db", "new")];
        apply_to(&nodes, resources.clone(), true).await.unwrap();
        assert!(
            nodes
                .current
                .iter()
                .all(|node| calls(node, "mutate_namespace").is_empty())
        );
        apply_to(&nodes, resources, false).await.unwrap();
        for node in &nodes.current {
            assert_eq!(calls(node, "mutate_namespace"), ["deploy new"]);
            let records = node.namespace_inventory(None).await.unwrap();
            assert_eq!(records.len(), 1);
            assert!(!crate::namespaces::protected(&records[0]));
        }
    }

    #[tokio::test]
    async fn incomplete_namespace_activation_skips_its_dependents_and_allows_independent_work() {
        use crate::test_helpers::cli_cluster::Nodes;
        let resources = vec![
            SupportedResources::Namespace(grant_namespace("monitor")),
            secret("skip", "monitor"),
            secret("keep", "web"),
        ];
        let nodes = Nodes::new(vec![
            node_client("n1"),
            node_client("n2").ignoring_namespace_write("monitor"),
        ]);
        let error = apply_to(&nodes, resources, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("n2: expected active revision"), "{error}");
        for node in &nodes.current {
            let applied = calls(node, "apply_resource");
            assert_eq!(applied.len(), 1, "{applied:?}");
            assert!(applied[0].contains("name: keep"), "{applied:?}");
        }
        let error = apply_to(&nodes, vec![secret("skip", "monitor")], false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("n2: missing"), "{error}");
        assert!(
            nodes
                .current
                .iter()
                .all(|node| calls(node, "apply_resource").len() == 1)
        );
    }

    #[tokio::test]
    async fn offline_or_failed_admin_preflight_stops_revocation_before_writes() {
        use crate::test_helpers::cli_cluster::Nodes;
        let row = namespace_record(&grant_namespace("monitor"));
        let n1 = node_client("n1").with_namespaces(vec![row.clone()]);
        let n2 = node_client("n2")
            .with_namespaces(vec![row])
            .failing_namespace_admin("sudo rejected the password");
        let plain = SupportedResources::Namespace(k8s_openapi::api::core::v1::Namespace {
            metadata: ObjectMeta {
                name: Some("monitor".into()),
                ..Default::default()
            },
            ..Default::default()
        });
        for (clients, missing) in [
            (vec![n1.clone()], true),
            (vec![n1.clone(), n2.clone()], false),
        ] {
            let nodes = Nodes::new(clients);
            let error = apply_to(&nodes, vec![plain.clone()], false)
                .await
                .unwrap_err()
                .to_string();
            let expected = if missing {
                "no connection"
            } else {
                "sudo rejected the password"
            };
            assert!(error.contains("n2") && error.contains(expected), "{error}");
        }
        assert!(calls(&n1, "mutate_namespace").is_empty());
        assert!(calls(&n2, "mutate_namespace").is_empty());
    }

    #[tokio::test]
    async fn offline_node_allows_synchronized_namespaces_but_not_new_ones() {
        use crate::test_helpers::cli_cluster::Nodes;
        let plain = k8s_openapi::api::core::v1::Namespace {
            metadata: ObjectMeta {
                name: Some("web".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let n1 = node_client("n1").with_namespaces(vec![namespace_record(&plain)]);
        // n2 is configured but has no connection.
        let nodes = Nodes::new(vec![n1.clone()]);
        if let Err(error) = apply_to(&nodes, vec![secret("db", "web")], false).await {
            assert!(!error.to_string().contains("Namespace web"), "{error}");
        }
        assert!(calls(&n1, "mutate_namespace").is_empty());

        let error = apply_to(&nodes, vec![secret("db", "fresh")], false)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Namespace fresh") && error.contains("no connection"),
            "{error}"
        );
        assert!(calls(&n1, "mutate_namespace").is_empty());
    }

    #[tokio::test]
    async fn explicit_admin_repair_converges_above_both_copies_and_is_idempotent() {
        use crate::node_client::NodeClient;
        use crate::test_helpers::cli_cluster::Nodes;
        let desired = grant_namespace("monitor");
        let mut different = desired.clone();
        different.metadata.generation = Some(7);
        different
            .metadata
            .annotations
            .as_mut()
            .unwrap()
            .insert(crate::namespaces::GRANTS.into(), "hostIPC: true".into());
        let nodes = Nodes::new(vec![
            node_client("n1").with_namespaces(vec![namespace_record(&desired)]),
            node_client("n2").with_namespaces(vec![namespace_record(&different)]),
        ]);
        assert!(
            apply_to(&nodes, vec![secret("db", "monitor")], false)
                .await
                .is_err()
        );
        let resources = vec![
            secret("db", "monitor"),
            SupportedResources::Namespace(desired.clone()),
        ];
        apply_to(&nodes, resources.clone(), false).await.unwrap();
        apply_to(&nodes, resources, false).await.unwrap();
        for node in &nodes.current {
            assert_eq!(calls(node, "mutate_namespace"), ["admin monitor"]);
            let copy = node.namespace_inventory(None).await.unwrap().pop().unwrap();
            assert_eq!(copy.generation, 8);
            assert_eq!(copy.manifest_hash, crate::namespaces::revision(&desired));
        }
    }

    async fn apply_with_session(
        nodes: &crate::test_helpers::cli_cluster::Nodes,
        resources: Vec<SupportedResources>,
        dry_run: bool,
        session: AdminSession,
    ) -> Result<(), SkateError> {
        use crate::test_helpers::cli_cluster::config_args;
        use crate::test_helpers::tempdir::TempDir;
        let dir = TempDir::new();
        let args = config_args(&dir, None);
        let config = Config::load(Some(args.skateconfig)).unwrap();
        Apply::apply_checked_with_admin(
            nodes,
            &config,
            None,
            resources,
            dry_run,
            None,
            Arc::new(session),
        )
        .await
    }

    /// An admin transport that answers every sudo command successfully.
    fn sudo_transport() -> crate::test_helpers::ssh_mocks::MockTransport {
        let t = crate::test_helpers::ssh_mocks::MockTransport::default();
        for _ in 0..16 {
            t.push_events(crate::admin_session::testing::sudo_ok(""));
        }
        t
    }

    fn ops(client: &MockNodeClient) -> Vec<String> {
        client.calls().into_iter().map(|(op, _)| op).collect()
    }

    #[tokio::test]
    async fn a_grant_change_prompts_for_the_password_once_across_all_nodes() {
        use crate::admin_session::testing::ScriptedPrompt;
        use crate::test_helpers::cli_cluster::Nodes;
        let transports = [sudo_transport(), sudo_transport()];
        let nodes = Nodes::new(vec![
            node_client("n1").with_admin_transport(transports[0].clone()),
            node_client("n2").with_admin_transport(transports[1].clone()),
        ]);
        let prompt = ScriptedPrompt::new(&["pw"]);
        apply_with_session(
            &nodes,
            vec![SupportedResources::Namespace(grant_namespace("monitor"))],
            false,
            prompt.session(),
        )
        .await
        .unwrap();
        assert_eq!(prompt.prompts().len(), 1, "{:?}", prompt.prompts());
        for (node, t) in nodes.current.iter().zip(&transports) {
            assert_eq!(calls(node, "mutate_namespace"), ["admin monitor"]);
            // the admin preflight, the write and the activation check all used sudo
            let commands: Vec<_> = t.calls().into_iter().map(|c| c.command).collect();
            assert!(
                commands
                    .iter()
                    .any(|c| c.contains("skatelet admin mutate-namespace-v1")),
                "{commands:?}"
            );
            assert!(
                commands
                    .iter()
                    .filter(|c| c.contains("skatelet admin namespace-inventory-v1"))
                    .count()
                    >= 2,
                "{commands:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_secret_in_a_granted_namespace_keeps_its_grants_without_sudo() {
        use crate::admin_session::testing::ScriptedPrompt;
        use crate::node_client::NodeClient;
        use crate::test_helpers::cli_cluster::Nodes;
        let row = namespace_record(&grant_namespace("monitor"));
        let nodes = Nodes::new(vec![
            node_client("n1").with_namespaces(vec![row.clone()]),
            node_client("n2").with_namespaces(vec![row.clone()]),
        ]);
        // no answers: any password prompt fails the apply
        let prompt = ScriptedPrompt::new(&[]);
        apply_with_session(
            &nodes,
            vec![secret("db", "monitor")],
            false,
            prompt.session(),
        )
        .await
        .unwrap();
        assert!(prompt.prompts().is_empty(), "{:?}", prompt.prompts());
        assert!(
            nodes
                .current
                .iter()
                .any(|node| !calls(node, "apply_resource").is_empty())
        );
        for node in &nodes.current {
            assert!(calls(node, "mutate_namespace").is_empty());
            assert_eq!(
                calls(node, "namespace_inventory"),
                ["deploy"],
                "{:?}",
                node.calls()
            );
            let copy = node.namespace_inventory(None).await.unwrap().pop().unwrap();
            assert_eq!(copy.generation, row.generation);
            assert_eq!(copy.manifest_hash, row.manifest_hash);
            assert!(crate::namespaces::protected(&copy));
        }
    }

    #[tokio::test]
    async fn a_node_without_the_namespace_protocol_fails_preflight_before_any_write() {
        use crate::test_helpers::cli_cluster::Nodes;
        let explicit = k8s_openapi::api::core::v1::Namespace {
            metadata: ObjectMeta {
                name: Some("fresh".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        for resources in [
            vec![secret("db", "fresh")],
            vec![
                secret("db", "fresh"),
                SupportedResources::Namespace(explicit),
            ],
        ] {
            let nodes = Nodes::new(vec![
                node_client("n1"),
                node_client("n2").failing_namespace_inventory(
                    "invalid or unsupported request: unknown variant `namespace-inventory-v1`",
                ),
            ]);
            let error = apply_to(&nodes, resources, false)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("n2: failed to read Namespace inventory")
                    && error.contains("unsupported request"),
                "{error}"
            );
            for node in &nodes.current {
                let ops = ops(node);
                for write in ["mutate_namespace", "apply_resource", "remove_resource"] {
                    assert!(!ops.contains(&write.to_string()), "{ops:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn namespace_checks_and_writes_run_under_the_write_lease() {
        use crate::test_helpers::cli_cluster::Nodes;
        let explicit = k8s_openapi::api::core::v1::Namespace {
            metadata: ObjectMeta {
                name: Some("web".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let resources = vec![secret("db", "web"), SupportedResources::Namespace(explicit)];
        let nodes = Nodes::new(vec![node_client("n1"), node_client("n2")]);
        apply_to(&nodes, resources.clone(), true).await.unwrap();
        for node in &nodes.current {
            let ops = ops(node);
            assert!(!ops.contains(&"take_write_lease".to_string()), "{ops:?}");
            assert!(!ops.contains(&"mutate_namespace".to_string()), "{ops:?}");
        }
        let nodes = Nodes::new(vec![node_client("n1"), node_client("n2")]);
        apply_to(&nodes, resources, false).await.unwrap();
        for node in &nodes.current {
            let ops = ops(node);
            let lease = ops.iter().position(|op| op == "take_write_lease").unwrap();
            let inventory = ops
                .iter()
                .position(|op| op == "namespace_inventory")
                .unwrap();
            let mutate = ops.iter().position(|op| op == "mutate_namespace").unwrap();
            assert!(lease < inventory && inventory < mutate, "{ops:?}");
            assert_eq!(
                ops.iter().filter(|op| *op == "take_write_lease").count(),
                1,
                "{ops:?}"
            );
        }
    }

    #[tokio::test]
    async fn apply_invalid_names_fails_before_connecting() {
        let cases = vec![
            cronjob("backup\nExecStartPre=/bin/sh", "default"),
            cronjob("backup", "Default"),
            service("web/../../etc", "default"),
            service("Web", "default"),
            service("web app", "default"),
            service(&"a".repeat(64), "default"),
            service("web", &"a".repeat(64)),
        ];
        for case in cases {
            let res = apply(vec![case.clone()]).await;
            assert!(res.is_err(), "{:?} should fail", case);
        }
    }

    #[tokio::test]
    async fn apply_invalid_name_among_valid_fails_before_connecting() {
        let res = apply(vec![service("web", "default"), service("Web", "default")]).await;
        assert!(res.is_err());
    }

    fn pod(name: &str) -> SupportedResources {
        let yaml = format!(
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: {}\n  namespace: default\nspec:\n  containers:\n  - name: c\n    image: busybox\n",
            name
        );
        let v: Value = serde_yaml::from_str(&yaml).unwrap();
        SupportedResources::try_from(&v).unwrap().fixup().unwrap()
    }

    async fn schedule_on(
        client: MockNodeClient,
        objects: Vec<SupportedResources>,
    ) -> Result<(), SkateError> {
        let conns = NodeClients {
            clients: vec![Box::new(client)],
        };
        let mut state = ClusterState {
            cluster_name: "test".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![node_state("node-1")],
        };
        schedule_resources(&DefaultScheduler::new(), &conns, &mut state, objects, false).await
    }

    #[tokio::test]
    async fn apply_fails_when_a_node_rejects_a_resource() {
        let client = MockNodeClient::new("node-1").rejecting_apply("name: denied");
        let res = schedule_on(client.clone(), vec![pod("allowed"), pod("denied")]).await;
        let err = res
            .expect_err("a rejected resource must fail apply")
            .to_string();
        assert!(err.contains("1 operation(s) failed"), "{err}");
        assert!(err.contains("denied"), "{err}");
        // the other resource was still applied
        let applied = client
            .calls()
            .into_iter()
            .filter(|(op, _)| op == "apply_resource")
            .count();
        assert_eq!(applied, 2);
    }

    #[tokio::test]
    async fn apply_succeeds_when_every_resource_is_accepted() {
        let client = MockNodeClient::new("node-1");
        schedule_on(client.clone(), vec![pod("a"), pod("b")])
            .await
            .unwrap();
        let applied = client
            .calls()
            .into_iter()
            .filter(|(op, _)| op == "apply_resource")
            .count();
        assert_eq!(applied, 2);
    }

    #[tokio::test]
    #[should_panic(expected = "implement me")]
    async fn apply_valid_names_reaches_connect() {
        let _ = apply(vec![
            service("web", "default"),
            cronjob("backup", "default"),
        ])
        .await;
    }

    #[test]
    fn homeassistant_example_parses() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/examples/homeassistant/homeassistant.yaml"
        );
        let resources = read_manifests(vec![path.to_string()]).unwrap();
        assert_eq!(resources.len(), 5);
        for r in resources {
            let r = r.fixup().unwrap();
            crate::validation::validate_resource_names(&r).unwrap();
        }
    }

    #[test]
    fn prometheus_example_parses() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/examples/prometheus/prometheus.yaml"
        );
        let resources = read_manifests(vec![path.to_string()]).unwrap();
        assert_eq!(resources.len(), 13);
        for r in resources {
            let r = r.fixup().unwrap();
            crate::validation::validate_resource_names(&r).unwrap();
        }
    }

    #[test]
    fn postgres_example_parses() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/examples/postgres/postgres.yaml"
        );
        let resources = read_manifests(vec![path.to_string()]).unwrap();
        assert_eq!(resources.len(), 3);
        for r in resources {
            let r = r.fixup().unwrap();
            crate::validation::validate_resource_names(&r).unwrap();
        }
    }

    #[test]
    fn postgres_cluster_example_parses() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/examples/postgres/postgres-cluster.yaml"
        );
        let resources = read_manifests(vec![path.to_string()]).unwrap();
        assert_eq!(resources.len(), 4);
        for r in resources {
            let r = r.fixup().unwrap();
            crate::validation::validate_resource_names(&r).unwrap();
        }
    }

    #[test]
    fn read_manifests_expands_list_items() {
        let yaml = r#"apiVersion: v1
kind: List
items:
  - apiVersion: v1
    kind: Service
    metadata:
      name: web
      namespace: default
  - apiVersion: v1
    kind: Service
    metadata:
      name: api
      namespace: default
"#;
        let path = std::env::temp_dir().join(format!(
            "skate-read-manifests-list-{}-{}.yaml",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::write(&path, yaml).unwrap();
        let result = read_manifests(vec![path.to_string_lossy().to_string()]);
        let _ = fs::remove_file(&path);
        let resources = result.unwrap();
        assert_eq!(resources.len(), 2);
        assert!(
            resources
                .iter()
                .all(|r| matches!(r, SupportedResources::Service(_)))
        );
    }

    #[test]
    fn resources_from_document_rejects_nested_list() {
        let value: Value =
            serde_yaml::from_str("kind: List\nitems:\n  - kind: List\n    items: []\n").unwrap();
        assert!(resources_from_document(&value).is_err());
    }
}
