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
}
