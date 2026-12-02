use crate::get::GetObjectArgs;
use crate::get::lister::{Lister, NameFilters};
use crate::get::pod_source::{live_pod, neat_pod};
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::system::podman::PodmanPodInfo;
use crate::state::state::ClusterState;
use crate::util::{SkateLabels, age};
use k8s_openapi::api::core::v1::Pod;
use serde::Serialize;
use tabled::Tabled;

pub(crate) struct PodLister {}

impl NameFilters for &PodmanPodInfo {
    fn id(&self) -> String {
        self.id.clone()
    }
    fn name(&self) -> String {
        self.labels
            .get(&SkateLabels::Name.to_string())
            .cloned()
            .unwrap_or("".to_string())
    }

    fn namespace(&self) -> String {
        self.labels
            .get(&SkateLabels::Namespace.to_string())
            .cloned()
            .unwrap_or("".to_string())
    }
}

#[derive(Tabled, Serialize)]
#[tabled(rename_all = "UPPERCASE")]
pub struct PodListItem {
    #[serde(skip)]
    pub namespace: String,
    #[serde(skip)]
    pub name: String,
    #[serde(skip)]
    pub ready: String,
    #[serde(skip)]
    pub status: String,
    #[serde(skip)]
    pub restarts: String,
    #[serde(skip)]
    pub age: String,
    #[tabled(skip)]
    #[serde(flatten)]
    pub manifest: serde_yaml::Value,
}

impl PodListItem {
    /// A row for `pod`, serializing as `manifest`.
    pub(crate) fn new(pod: &PodmanPodInfo, manifest: &Pod) -> Self {
        let num_containers = pod.containers.clone().unwrap_or_default().len();
        let healthy_containers = pod
            .containers
            .clone()
            .unwrap_or_default()
            .iter()
            .filter(|c| matches!(c.status.as_str(), "running"))
            .collect::<Vec<_>>()
            .len();
        let restarts = pod
            .containers
            .clone()
            .unwrap_or_default()
            .iter()
            .map(|c| c.restart_count.unwrap_or_default())
            .reduce(|a, c| a + c)
            .unwrap_or_default();

        PodListItem {
            namespace: pod.namespace(),
            name: pod.name(),
            ready: format!("{}/{}", healthy_containers, num_containers),
            status: pod.status.to_string(),
            restarts: restarts.to_string(),
            age: age(pod.created),
            manifest: serde_yaml::to_value(manifest).unwrap_or(serde_yaml::Value::Null),
        }
    }
}

impl NameFilters for PodListItem {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn namespace(&self) -> String {
        self.namespace.to_string()
    }
}

/// The pods `args` selects, across every node.
fn matching_pods<'a>(args: &GetObjectArgs, state: &'a ClusterState) -> Vec<&'a PodmanPodInfo> {
    let name = args.id.clone().unwrap_or_default();
    let namespace = args.namespace.clone().unwrap_or_default();
    state
        .nodes
        .iter()
        .filter_map(|n| n.host_info.as_ref()?.system_info.as_ref()?.pods.as_ref())
        .flatten()
        .filter(|p| p.matches_ns_name(&name, &namespace))
        .collect()
}

/// The `--neat` manifests of the pods `args` selects, and an error line for each pod
/// whose original manifest is unavailable (never its live view in its place).
pub(crate) fn neat_pods(args: &GetObjectArgs, state: &ClusterState) -> (Vec<Pod>, Vec<String>) {
    let mut pods = vec![];
    let mut unavailable = vec![];
    for pod in matching_pods(args, state) {
        match neat_pod(state, pod) {
            Ok(p) => pods.push(p),
            Err(reason) => unavailable.push(format!(
                "original manifest unavailable for pod {}.{}: {}",
                pod.name(),
                pod.namespace(),
                reason
            )),
        }
    }
    (pods, unavailable)
}

impl Lister<PodListItem> for PodLister {
    fn list(
        &self,
        _: ResourceType,
        args: &GetObjectArgs,
        state: &ClusterState,
    ) -> Vec<PodListItem> {
        matching_pods(args, state)
            .into_iter()
            .map(|pod| PodListItem::new(pod, &live_pod(state, pod)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object_list_item::ObjectListItem;
    use crate::skate::ConfigFileArgs;
    use crate::skatelet::system::podman::{
        ContainerRuntimeSpec, PodmanContainerInfo, PodmanPodStatus,
    };
    use crate::supported_resources::SupportedResources;
    use crate::test_helpers::objects::node_state;
    use crate::util::{NamespacedName, hash_k8s_resource};
    use chrono::Local;

    fn args(id: Option<&str>) -> GetObjectArgs {
        GetObjectArgs {
            config: ConfigFileArgs {
                skateconfig: String::new(),
                context: None,
            },
            namespace: Some("web".to_string()),
            all_namespaces: false,
            neat: true,
            id: id.map(str::to_string),
            output: None,
        }
    }

    /// A running pod `name` in `web` with one container `app` running `image`, and,
    /// when `stored`, its applied manifest on the node.
    fn pod(name: &str, image: &str, stored: bool) -> (PodmanPodInfo, Option<ObjectListItem>) {
        let v: serde_yaml::Value = serde_yaml::from_str(&format!(
            "apiVersion: v1\nkind: Pod\nmetadata: {{name: {name}, namespace: web}}\nspec:\n  containers:\n  - name: app\n    image: busybox\n    resources: {{limits: {{memory: 64Mi}}}}\n"
        ))
        .unwrap();
        let SupportedResources::Pod(mut p) =
            SupportedResources::try_from(&v).unwrap().fixup().unwrap()
        else {
            unreachable!()
        };
        let hash = hash_k8s_resource(&mut p);
        let podman_name = format!("{name}.web");
        let info = PodmanPodInfo {
            id: format!("id-{name}"),
            name: podman_name.clone(),
            status: PodmanPodStatus::Running,
            created: Local::now(),
            labels: p.metadata.labels.clone().unwrap(),
            containers: Some(vec![PodmanContainerInfo {
                id: "c".to_string(),
                names: format!("{podman_name}-app"),
                status: "running".to_string(),
                restart_count: Some(1),
                runtime: Some(ContainerRuntimeSpec {
                    image: Some(image.to_string()),
                    command: Some(vec!["sleep".to_string()]),
                    ..Default::default()
                }),
            }]),
        };
        let record = stored.then(|| ObjectListItem {
            resource_type: ResourceType::Pod,
            name: NamespacedName::new(name, "web"),
            manifest_hash: hash,
            manifest: Some(serde_yaml::to_value(&p).unwrap()),
            generation: 1,
            updated_at: Local::now(),
            created_at: Local::now(),
        });
        (info, record)
    }

    fn state(pods: Vec<(PodmanPodInfo, Option<ObjectListItem>)>) -> ClusterState {
        let mut node = node_state("node-1");
        let si = node
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap();
        si.resources = pods.iter().filter_map(|(_, r)| r.clone()).collect();
        si.pods = Some(pods.into_iter().map(|(p, _)| p).collect());
        ClusterState {
            cluster_name: "test".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![node],
        }
    }

    #[test]
    fn yaml_rows_are_live_pods_and_the_table_is_unchanged() {
        let state = state(vec![pod("a", "nginx:1", true), pod("b", "redis:7", false)]);
        let mut list_args = args(None);
        list_args.neat = false;
        let rows = PodLister {}.list(ResourceType::Pod, &list_args, &state);
        assert_eq!(rows.len(), 2);

        // the table columns
        assert_eq!(rows[0].name, "a");
        assert_eq!(rows[0].namespace, "web");
        assert_eq!(rows[0].ready, "1/1");
        assert_eq!(rows[0].status, "Running");
        assert_eq!(rows[0].restarts, "1");
        let table = tabled::Table::new(&rows).to_string();
        assert!(
            table.contains("NAMESPACE") && table.contains("RESTARTS"),
            "{table}"
        );
        assert!(!table.contains("nginx"), "{table}");

        // the yaml: runtime image and command, the rest from the source when it has one
        let yaml = serde_yaml::to_string(&rows).unwrap();
        let json = serde_json::to_string(&rows).unwrap();
        assert!(json.contains("\"image\":\"nginx:1\""), "{json}");
        let a: Pod = serde_yaml::from_value(rows[0].manifest.clone()).unwrap();
        let c = &a.spec.unwrap().containers[0];
        assert_eq!(c.image.as_deref(), Some("nginx:1"));
        assert_eq!(c.command, Some(vec!["sleep".to_string()]));
        assert!(c.resources.is_some(), "{yaml}");
        let b: Pod = serde_yaml::from_value(rows[1].manifest.clone()).unwrap();
        let c = &b.spec.unwrap().containers[0];
        assert_eq!(c.image.as_deref(), Some("redis:7"));
        assert!(c.resources.is_none(), "{yaml}");
    }

    #[test]
    fn neat_returns_originals_and_names_pods_without_one() {
        let state = state(vec![pod("a", "nginx:1", true), pod("b", "redis:7", false)]);
        let (pods, unavailable) = neat_pods(&args(None), &state);
        assert_eq!(pods.len(), 1);
        assert_eq!(pods[0].metadata.name.as_deref(), Some("a"));
        // the original image, not the running one
        assert_eq!(
            pods[0].spec.as_ref().unwrap().containers[0]
                .image
                .as_deref(),
            Some("busybox")
        );
        assert_eq!(unavailable.len(), 1);
        assert!(
            unavailable[0].starts_with("original manifest unavailable for pod b.web"),
            "{unavailable:?}"
        );

        let (pods, unavailable) = neat_pods(&args(Some("b")), &state);
        assert!(pods.is_empty());
        assert_eq!(unavailable.len(), 1);
    }
}
