use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::object_list_item::ObjectListItem;
use crate::refresh::{Refresh, RefreshDeps};
use crate::scheduler::DefaultScheduler;
use crate::skate::ConfigFileArgs;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::system::podman::PodmanPodInfo;
use crate::state::state::ClusterState;
use crate::supported_resources::SupportedResources;
use crate::util::{NamespacedName, SkateLabels};
use anyhow::anyhow;
use clap::{Args, Subcommand};
use dialoguer::Confirm;
use itertools::Itertools;
use serde_yaml::Value;
use std::error::Error;
use std::ffi::OsString;
use std::ops::Deref;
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

    fn taint_manifest(mut v: Value) -> Value {
        v["metadata"]["labels"][SkateLabels::Hash.to_string().as_str()] = Value::from("");
        v
    }

    pub async fn restart(&self, args: RestartArgs) -> Result<(), SkateError> {
        let (resource_type, name) = args.resource.parse()?;

        match resource_type {
            ResourceType::Deployment => {}
            ResourceType::DaemonSet => {}
            _ => return Err("resource type not supported".to_string().into()),
        }

        let config = Config::load(Some(args.config.skateconfig.clone()))?;

        let cluster = config.active_cluster(config.current_context.clone())?;

        let mgr = self.deps.get();
        let (conns, _) = mgr.cluster_connect(cluster).await;

        let conns = conns.ok_or("failed to get cluster connections".to_string())?;

        let state = &mut Refresh::<D>::refreshed_state(&cluster.name, &conns, &config).await?;

        let mut catalogue = state.catalogue_mut(None, &[]);

        let resources = catalogue
            .iter_mut()
            .filter_map(|item| {
                if selected(
                    &*item.object,
                    &resource_type,
                    &args.namespace,
                    name.as_deref(),
                ) {
                    let deserialized = SupportedResources::try_from(item.object.deref()).ok();
                    // invalidate current state hash
                    item.object.manifest_hash = "".to_string();
                    // invalidate current state hash
                    item.object.manifest = item.object.manifest.clone().map(Self::taint_manifest);
                    deserialized
                } else {
                    None
                }
            })
            .collect_vec();

        let names = resources.iter().map(|s| s.name().clone()).collect_vec();

        taint_pods(
            state,
            |o| NamespacedName {
                name: o
                    .labels
                    .get(&format!(
                        "skate.io/{}",
                        resource_type.to_string().to_ascii_lowercase()
                    ))
                    .unwrap_or(&"".to_string())
                    .clone(),
                namespace: o
                    .labels
                    .get(&SkateLabels::Namespace.to_string())
                    .unwrap_or(&"".to_string())
                    .clone(),
            },
            names,
        );

        if resources.is_empty() {
            return Err("No resources found".to_string().into());
        }

        if !resources.is_empty() {
            println!("{} {} resources found\n", resources.len(), resource_type);
            for r in &resources {
                println!("{}", r.name())
            }

            if !args.dry_run && !args.yes {
                let confirmation = Confirm::new()
                    .with_prompt(format!(
                        "Are you sure you want to redeploy these {} resources?",
                        resources.len()
                    ))
                    .wait_for_newline(true)
                    .interact()
                    .unwrap();

                if !confirmation {
                    return Ok(());
                }
            }

            let scheduler = DefaultScheduler::new();

            crate::apply::schedule_resources(&scheduler, &conns, state, resources, args.dry_run)
                .await?;
        }

        Ok(())
    }
}
fn taint_pods(
    state: &mut ClusterState,
    name_selector: impl Fn(&PodmanPodInfo) -> NamespacedName,
    names: Vec<NamespacedName>,
) {
    state.nodes.iter_mut().for_each(|n| {
        if let Some(hi) = n.host_info.as_mut() {
            if let Some(si) = hi.system_info.as_mut() {
                if let Some(v) = &mut si.pods {
                    v.iter_mut()
                        .filter(|item| names.contains(&name_selector(item)))
                        .for_each(|item| {
                            item.labels
                                .insert(SkateLabels::Hash.to_string(), "".to_string());
                        });
                }
            };
        }
    })
}

/// Whether `restart` targets `object`: the right type, in `namespace`, and named `name`
/// when one was given.
fn selected(
    object: &ObjectListItem,
    resource_type: &ResourceType,
    namespace: &str,
    name: Option<&str>,
) -> bool {
    &object.resource_type == resource_type
        && object.manifest.is_some()
        && object.name.namespace == namespace
        && name.is_none_or(|n| object.name.name == n)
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
    use crate::test_helpers::objects::{WithPod, node_state};
    use k8s_openapi::api::core::v1::Pod;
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
        use crate::test_helpers::cli_cluster::{Nodes, config_args};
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
