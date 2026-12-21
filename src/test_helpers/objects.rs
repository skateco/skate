use crate::node_client::HostInfo;
use crate::skate::{Distribution, Platform};
use crate::skatelet::SystemInfo;
use crate::skatelet::system::DiskInfo;
use crate::state::state::NodeState;
use crate::state::state::NodeStatus::Healthy;
use crate::util::{NamespacedName, SkateLabels};
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use std::collections::BTreeMap;

/// A machine id for test node `name`: 32 hex digits, distinct per name.
pub fn machine_id(name: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let h = |salt: u8| {
        let mut s = DefaultHasher::new();
        (salt, name).hash(&mut s);
        s.finish()
    };
    format!("{:016x}{:016x}", h(0), h(1))
}

#[allow(unused)]
pub fn node_state(name: &str) -> NodeState {
    NodeState {
        node_name: name.to_string(),
        status: Healthy,
        message: None,
        host_info: Some(HostInfo {
            node_name: name.to_string(),
            hostname: name.to_string(),
            machine_id: machine_id(name),
            platform: Platform {
                arch: "x86_84".to_string(),
                distribution: Distribution::Ubuntu,
            },
            skatelet_version: Some("1.0.0".to_string()),
            system_info: Some(SystemInfo {
                platform: Platform {
                    arch: "x86_84".to_string(),
                    distribution: Distribution::Ubuntu,
                },
                total_memory_mib: 1000,
                used_memory_mib: 0,
                total_swap_mib: 0,
                used_swap_mib: 0,
                num_cpus: 1,
                root_disk: Some(DiskInfo {
                    available_space_mib: 30_000,
                    total_space_mib: 40_000,
                    disk_kind: "ssd".to_string(),
                }),
                pods: None,
                resources: vec![],
                tombstones: vec![],
                routes: None,
                features: vec![
                    crate::scheduler::NODE_PORTS_FEATURE.to_string(),
                    crate::scheduler::INGRESS_TRANSPORT_FEATURE.to_string(),
                    crate::ingress_access::FEATURE.to_string(),
                ],
                cpu_freq_mhz: 2,
                cpu_usage: 0.0,
                cpu_brand: "Intel".to_string(),
                cpu_vendor_id: "".to_string(),
                internal_ip_address: None,
                hostname: name.to_string(),
                cordoned: false,
            }),
            podman_version: Some("3.6.0".to_string()),
            ovs_version: Some("1.0.0".to_string()),
            os_name: None,
        }),
    }
}

pub trait WithPod {
    #[allow(unused)]
    fn with_pod(self, pod: &Pod) -> Self;
}

impl WithPod for NodeState {
    fn with_pod(self, pod: &Pod) -> Self {
        let mut node = self.clone();
        if node.host_info.is_none() {
            node.host_info = Some(HostInfo::default())
        }
        let hi = node.host_info.as_mut().unwrap();
        if hi.system_info.is_none() {
            hi.system_info = Some(SystemInfo::default());
        }

        let si = hi.system_info.as_mut().unwrap();
        si.pods = Some(
            [
                si.pods.clone().unwrap_or_default(),
                vec![pod.clone().into()],
            ]
            .concat(),
        );
        node
    }
}

impl From<NamespacedName> for ObjectMeta {
    fn from(ns_name: NamespacedName) -> Self {
        ObjectMeta {
            name: Some(ns_name.name.clone()),
            namespace: Some(ns_name.namespace.clone()),
            labels: Some(BTreeMap::from([
                (SkateLabels::Name.to_string(), ns_name.name),
                (SkateLabels::Namespace.to_string(), ns_name.namespace),
            ])),
            ..Default::default()
        }
    }
}

/// A StatefulSet manifest: `name` in `ns` with `replicas` pods of one busybox container,
/// and `extra` (YAML at the indent of `spec`'s keys, eg `  podManagementPolicy: Parallel\n`)
/// appended to its spec.
#[cfg(test)]
pub fn statefulset_yaml(name: &str, ns: &str, replicas: u32, extra: &str) -> String {
    format!(
        "apiVersion: apps/v1\nkind: StatefulSet\nmetadata: {{name: {name}, namespace: {ns}}}\nspec:\n  replicas: {replicas}\n  selector: {{}}\n  template:\n    spec:\n      containers:\n      - {{name: app, image: busybox}}\n{extra}"
    )
}

/// The hash `calc_k8s_resource_hash` gives `r`.
#[cfg(test)]
pub fn resource_hash(r: &crate::supported_resources::SupportedResources) -> String {
    use crate::supported_resources::SupportedResources as R;
    use crate::util::calc_k8s_resource_hash as h;
    match r.clone() {
        R::Pod(x) => h(x),
        R::Deployment(x) => h(x),
        R::DaemonSet(x) => h(x),
        R::StatefulSet(x) => h(x),
        R::Ingress(x) => h(x),
        R::CronJob(x) => h(x),
        R::Secret(x) => h(x),
        R::ConfigMap(x) => h(x),
        R::Service(x) => h(x),
        R::ClusterIssuer(x) => h(x),
        R::Namespace(x) => h(x),
        R::PersistentVolumeClaim(x) => h(x),
        R::IngressClass(x) => h(x),
        R::StorageClass(x) => h(x),
    }
}

#[cfg(test)]
fn meta_mut(r: &mut crate::supported_resources::SupportedResources) -> &mut ObjectMeta {
    use crate::supported_resources::SupportedResources as R;
    match r {
        R::Pod(x) => &mut x.metadata,
        R::Deployment(x) => &mut x.metadata,
        R::DaemonSet(x) => &mut x.metadata,
        R::StatefulSet(x) => &mut x.metadata,
        R::Ingress(x) => &mut x.metadata,
        R::CronJob(x) => &mut x.metadata,
        R::Secret(x) => &mut x.metadata,
        R::ConfigMap(x) => &mut x.metadata,
        R::Service(x) => &mut x.metadata,
        R::ClusterIssuer(x) => &mut x.metadata,
        R::Namespace(x) => &mut x.metadata,
        R::PersistentVolumeClaim(x) => &mut x.metadata,
        R::IngressClass(x) => &mut x.metadata,
        R::StorageClass(x) => &mut x.metadata,
    }
}

/// The record the scheduler stores for `yaml` as applied: fixed up, with a generation and
/// the `skate.io/hash` label. `annotate` runs before hashing, as the scheduler's PVC state
/// annotations do.
#[cfg(test)]
pub fn stored_record(
    yaml: &str,
    annotate: impl FnOnce(&mut ObjectMeta),
) -> crate::object_list_item::ObjectListItem {
    let v: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
    let mut r = crate::supported_resources::SupportedResources::try_from(&v)
        .unwrap()
        .fixup()
        .unwrap();
    meta_mut(&mut r).generation = Some(1);
    annotate(meta_mut(&mut r));
    let hash = resource_hash(&r);
    meta_mut(&mut r)
        .labels
        .get_or_insert_default()
        .insert(SkateLabels::Hash.to_string(), hash);
    let mut item = crate::object_list_item::ObjectListItem::try_from(&r).unwrap();
    // nodes store the bare manifest, not the tagged `SupportedResources` enum
    item.manifest = Some(crate::api::manifest::to_manifest(&r).unwrap());
    item
}

#[cfg(test)]
pub fn class_records() -> Vec<crate::object_list_item::ObjectListItem> {
    crate::ingress_access::defaults()
        .iter()
        .map(|class| stored_record(&serde_yaml::to_string(class).unwrap(), |_| {}))
        .collect()
}
