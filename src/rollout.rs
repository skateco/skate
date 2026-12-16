use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::refresh::{Refresh, RefreshDeps};
use crate::skate::ConfigFileArgs;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::InfoScope;
use anyhow::anyhow;
use clap::{Args, Subcommand};
use dialoguer::Confirm;
use itertools::Itertools;
use std::error::Error;
use std::ffi::OsString;
use std::str::FromStr;

#[derive(Debug, Args)]
pub struct RolloutArgs {
    #[command(flatten)]
    config: ConfigFileArgs,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    #[command(long_about = "Resource rollout will be restarted")]
    Restart(RestartArgs),
}

#[derive(Debug, Args)]
pub struct RestartArgs {
    #[command(flatten)]
    pub config: ConfigFileArgs,
    #[arg(long, long_help = "Will not affect the cluster if set to true")]
    pub dry_run: bool,
    pub resource: ResourceArg,
    #[arg(long, short, global = true, long_help = "Namespace of the resource.", default_value_t = String::from("default"))]
    namespace: String,
    #[arg(long, short, long_help = "Answer yes to confirmation")]
    pub yes: bool,
}

pub trait RolloutDeps: With<dyn SshManager> {}

pub struct Rollout<D: RolloutDeps + RefreshDeps> {
    pub deps: D,
}

impl<D: RolloutDeps + RefreshDeps> Rollout<D> {
    pub async fn rollout(&self, global_args: RolloutArgs) -> Result<(), SkateError> {
        match global_args.command {
            Commands::Restart(args) => {
                let mut args = args;
                args.config = global_args.config;
                self.restart(args).await
            }
        }
    }

    pub async fn restart(&self, args: RestartArgs) -> Result<(), SkateError> {
        let (resource_type, name) = args.resource.parse()?;
        crate::api::restartable(&resource_type)?;

        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let cluster = config.active_cluster(args.config.context.clone())?;

        let mgr = self.deps.get();
        let (conns, _) = mgr.cluster_connect(cluster).await;
        let conns = conns.ok_or("failed to get cluster connections".to_string())?;

        let scope = InfoScope::placing(std::slice::from_ref(&resource_type));
        let lease = crate::write_lease::WriteLease::unless_dry_run(
            &conns,
            "skate rollout restart",
            args.dry_run,
        )
        .await?;
        let state =
            &mut Refresh::<D>::refreshed_state(&cluster.name, &conns, &config, &scope).await?;

        let targets =
            crate::api::restart_targets(state, &resource_type, &args.namespace, name.as_deref())?;

        println!("{} {} resources found\n", targets.len(), resource_type);
        for t in &targets {
            println!("{}", t)
        }

        if !args.dry_run && !args.yes {
            let confirmation = Confirm::new()
                .with_prompt(format!(
                    "Are you sure you want to redeploy these {} resources?",
                    targets.len()
                ))
                .wait_for_newline(true)
                .interact()
                .unwrap();

            if !confirmation {
                return Ok(());
            }
        }

        crate::api::restart(
            &conns,
            state,
            &resource_type,
            &targets,
            args.dry_run,
            lease.as_ref().map(|l| l.watch()),
        )
        .await
    }
}

#[derive(Clone, Debug)]
pub struct ResourceArg(String);

impl From<OsString> for ResourceArg {
    fn from(value: OsString) -> Self {
        ResourceArg(value.into_string().unwrap())
    }
}

impl ResourceArg {
    pub fn parse(&self) -> Result<(ResourceType, Option<String>), Box<dyn Error>> {
        let parts = self.0.splitn(2, "/").collect_vec();
        if parts.is_empty() || parts.len() > 2 {
            return Err(anyhow!("invalid resource format").into());
        }

        let resource = parts[0];

        let name = if parts.len() == 2 {
            parts.last().map(|s| s.to_string())
        } else {
            None
        };

        let resource = ResourceType::from_str(resource)?;

        Ok((resource, name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::actions::{selected, taint_pods};
    use crate::object_list_item::ObjectListItem;
    use crate::state::state::ClusterState;
    use crate::test_helpers::objects::{WithPod, node_state};
    use crate::util::{NamespacedName, SkateLabels};
    use k8s_openapi::api::core::v1::Pod;
    use serde_yaml::Value;
    use std::collections::BTreeMap;

    fn ns_name(name: &str, namespace: &str) -> NamespacedName {
        NamespacedName {
            name: name.to_string(),
            namespace: namespace.to_string(),
        }
    }

    fn deployment(name: &str, namespace: &str) -> ObjectListItem {
        ObjectListItem {
            resource_type: ResourceType::Deployment,
            name: ns_name(name, namespace),
            manifest: Some(Value::Null),
            ..Default::default()
        }
    }

    #[test]
    fn selected_filters_by_type_namespace_and_name() {
        let reader = deployment("reader", "test-configmap");
        let dt = ResourceType::Deployment;
        assert!(selected(&reader, &dt, "test-configmap", Some("reader")));
        assert!(selected(&reader, &dt, "test-configmap", None));
        assert!(!selected(&reader, &dt, "test-configmap", Some("nginx")));
        assert!(!selected(&reader, &dt, "default", None));
        assert!(!selected(
            &reader,
            &ResourceType::DaemonSet,
            "test-configmap",
            None
        ));
        let no_manifest = ObjectListItem {
            manifest: None,
            ..reader
        };
        assert!(!selected(&no_manifest, &dt, "test-configmap", None));
    }

    fn pod(deployment: &str, namespace: &str) -> Pod {
        Pod {
            metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
                name: Some(format!("dpl-{deployment}-0")),
                labels: Some(BTreeMap::from([
                    ("skate.io/deployment".to_string(), deployment.to_string()),
                    (SkateLabels::Namespace.to_string(), namespace.to_string()),
                    (SkateLabels::Hash.to_string(), "abc".to_string()),
                ])),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn taint_pods_taints_every_named_resource_and_nothing_else() {
        let mut state = ClusterState {
            nodes: vec![
                node_state("n1")
                    .with_pod(&pod("a", "x"))
                    .with_pod(&pod("b", "x"))
                    .with_pod(&pod("c", "x")),
            ],
            ..Default::default()
        };
        taint_pods(
            &mut state,
            |p| {
                ns_name(
                    &p.labels["skate.io/deployment"],
                    &p.labels["skate.io/namespace"],
                )
            },
            vec![ns_name("a", "x"), ns_name("b", "x")],
        );
        let hashes: BTreeMap<_, _> = state.nodes[0]
            .host_info
            .as_ref()
            .unwrap()
            .system_info
            .as_ref()
            .unwrap()
            .pods
            .as_ref()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p.name.clone(),
                    p.labels[&SkateLabels::Hash.to_string()].clone(),
                )
            })
            .collect();
        assert_eq!(
            hashes,
            BTreeMap::from([
                ("dpl-a-0".to_string(), "".to_string()),
                ("dpl-b-0".to_string(), "".to_string()),
                ("dpl-c-0".to_string(), "abc".to_string()),
            ])
        );
    }

    /// Pins what `skate rollout restart` reschedules (openspec change
    /// `web-ui-api-actions`, design D5).
    mod pinned {
        use super::*;
        use crate::node_client::HostInfo;
        use crate::test_helpers::cli_cluster::{Nodes, OTHER, config_args};
        use crate::test_helpers::objects::stored_record;
        use crate::test_helpers::ssh_mocks::MockNodeClient;
        use crate::test_helpers::tempdir::TempDir;

        fn deployment_yaml(name: &str, namespace: &str) -> String {
            format!(
                "apiVersion: apps/v1
kind: Deployment
metadata:
  name: {name}
  namespace: {namespace}
spec:
  replicas: 1
  selector:
    matchLabels: {{app: {name}}}
  template:
    metadata:
      labels: {{app: {name}}}
    spec:
      containers:
      - name: c
        image: nginx
"
            )
        }

        /// A host holding Deployments `shop/web`, `shop/api` and `other/web`.
        fn host() -> HostInfo {
            let mut host = node_state("n").host_info.unwrap();
            let resources = &mut host.system_info.as_mut().unwrap().resources;
            for (name, ns) in [("web", "shop"), ("api", "shop"), ("web", "other")] {
                resources.push(stored_record(&deployment_yaml(name, ns), |_| {}));
            }
            host
        }

        fn restart_args(dir: &TempDir, resource: &str, dry_run: bool) -> RestartArgs {
            RestartArgs {
                config: config_args(dir, None),
                dry_run,
                resource: ResourceArg(resource.into()),
                namespace: "shop".into(),
                yes: true,
            }
        }

        /// The `namespace/name` of each Deployment the nodes were sent, in order.
        fn applied(nodes: &Nodes) -> Vec<String> {
            nodes
                .current
                .iter()
                .flat_map(|n| n.calls())
                .filter(|(op, _)| op == "apply_resource")
                .filter_map(|(_, manifest)| {
                    let v: serde_yaml::Value = serde_yaml::from_str(&manifest).ok()?;
                    (v["kind"].as_str()? == "Deployment").then(|| {
                        format!(
                            "{}/{}",
                            v["metadata"]["namespace"].as_str().unwrap_or_default(),
                            v["metadata"]["name"].as_str().unwrap_or_default()
                        )
                    })
                })
                .collect()
        }

        async fn restart(resource: &str, dry_run: bool) -> (Nodes, Result<(), SkateError>) {
            let dir = TempDir::new();
            let nodes = Nodes::new(vec![
                MockNodeClient::new("n1").with_host_info(host()),
                MockNodeClient::new("n2"),
            ]);
            let rollout = Rollout {
                deps: nodes.clone(),
            };
            let result = rollout.restart(restart_args(&dir, resource, dry_run)).await;
            (nodes, result)
        }

        /// The names of Pods the nodes were sent.
        fn pods(nodes: &Nodes) -> Vec<String> {
            nodes
                .current
                .iter()
                .flat_map(|n| n.calls())
                .filter(|(op, m)| op == "apply_resource" && m.starts_with("!Pod"))
                .map(|(_, m)| {
                    let v: serde_yaml::Value = serde_yaml::from_str(&m).unwrap();
                    v["metadata"]["name"].as_str().unwrap().to_string()
                })
                .collect()
        }

        #[tokio::test]
        async fn a_named_restart_reschedules_that_deployment_on_every_node() {
            let (nodes, result) = restart("deployment/web", false).await;
            result.unwrap();
            assert_eq!(applied(&nodes), vec!["shop/web", "shop/web"]);
            assert_eq!(pods(&nodes), vec!["dpl-web-0.shop"]);
        }

        #[tokio::test]
        async fn an_unnamed_restart_reschedules_every_one_in_the_namespace() {
            let (nodes, result) = restart("deployment", false).await;
            result.unwrap();
            let mut applied = applied(&nodes);
            applied.sort();
            applied.dedup();
            assert_eq!(applied, vec!["shop/api", "shop/web"]);
        }

        #[tokio::test]
        async fn a_dry_run_sends_nothing() {
            let (nodes, result) = restart("deployment/web", true).await;
            result.unwrap();
            assert!(applied(&nodes).is_empty());
            assert!(pods(&nodes).is_empty());
        }

        #[tokio::test]
        async fn restart_honours_context() {
            let dir = TempDir::new();
            let mut nodes = Nodes::new(vec![MockNodeClient::new("n1").with_host_info(host())]);
            nodes.other = vec![
                MockNodeClient::new("o1").with_host_info(host()),
                MockNodeClient::new("o2"),
            ];
            let rollout = Rollout {
                deps: nodes.clone(),
            };
            let mut args = restart_args(&dir, "deployment/web", false);
            args.config = config_args(&dir, Some(OTHER));
            rollout.restart(args).await.unwrap();
            assert_eq!(nodes.connected(), vec![OTHER]);
            assert!(nodes.current[0].calls().is_empty());
            assert!(
                nodes.other[0]
                    .calls()
                    .iter()
                    .any(|(op, m)| op == "apply_resource" && m.starts_with("!Deployment")),
                "{:?}",
                nodes.other[0].calls()
            );
        }

        #[tokio::test]
        async fn a_statefulset_restart_replaces_its_pods_from_the_highest_ordinal_down() {
            use crate::skatelet::system::podman::{
                ContainerRuntimeSpec, PodmanContainerInfo, PodmanPodInfo, PodmanPodStatus,
            };
            let mut host = node_state("n1").host_info.unwrap();
            let si = host.system_info.as_mut().unwrap();
            si.resources.push(stored_record(
                &crate::test_helpers::objects::statefulset_yaml("db", "shop", 2, ""),
                |_| {},
            ));
            si.pods = Some(
                (0..2)
                    .map(|n| PodmanPodInfo {
                        id: format!("id{n}"),
                        name: format!("sts-db-{n}.shop"),
                        status: PodmanPodStatus::Running,
                        created: chrono::Local::now(),
                        labels: [
                            ("skate.io/name".to_string(), format!("sts-db-{n}")),
                            ("skate.io/namespace".to_string(), "shop".to_string()),
                            ("skate.io/statefulset".to_string(), "db".to_string()),
                            ("skate.io/replica".to_string(), n.to_string()),
                            ("skate.io/hash".to_string(), "old".to_string()),
                        ]
                        .into(),
                        containers: Some(vec![PodmanContainerInfo {
                            id: format!("c{n}"),
                            names: format!("sts-db-{n}.shop-app"),
                            status: "running".into(),
                            restart_count: None,
                            runtime: Some(ContainerRuntimeSpec::default()),
                        }]),
                    })
                    .collect(),
            );
            let dir = TempDir::new();
            let nodes = Nodes::new(vec![
                MockNodeClient::new("n1").with_host_info(host),
                MockNodeClient::new("n2"),
            ]);
            let rollout = Rollout {
                deps: nodes.clone(),
            };
            rollout
                .restart(restart_args(&dir, "statefulset/db", false))
                .await
                .unwrap();
            assert_eq!(pods(&nodes), vec!["sts-db-1.shop", "sts-db-0.shop"]);
        }

        #[tokio::test]
        async fn a_missing_or_unsupported_resource_fails() {
            let (nodes, result) = restart("deployment/nope", false).await;
            let err = result.unwrap_err().to_string();
            assert!(err.contains("No resources found"), "{err}");
            assert!(applied(&nodes).is_empty());
            let (_, result) = restart("cronjob/web", false).await;
            let err = result.unwrap_err().to_string();
            assert!(err.contains("resource type not supported"), "{err}");
        }
    }
}
