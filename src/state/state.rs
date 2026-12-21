use crate::config::Config;
use crate::get::lister::NameFilters;
use crate::object_list_item::ObjectListItem;
use anyhow::anyhow;
use itertools::Itertools;
use k8s_openapi::api::apps::v1::{DaemonSet, Deployment};
use k8s_openapi::api::core::v1::{
    Node as K8sNode, NodeAddress, NodeSpec, NodeStatus as K8sNodeStatus,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::fmt::Display;
use strum_macros::Display;
use tabled::Tabled;

use crate::node_client::HostInfo;
use crate::skatelet::SystemInfo;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::database::tombstone::Tombstone;
use crate::skatelet::system::podman::{PodmanPodInfo, PodmanPodStatus};
use crate::state::state::NodeStatus::{Healthy, Unhealthy, Unknown};
use crate::storage::PinnedRegion;
use crate::supported_resources::SupportedResources;
use crate::util::{SkateLabels, metadata_name, tabled_display_option};

#[derive(Serialize, Deserialize, Clone, Debug, Display, PartialEq, Default)]
pub enum NodeStatus {
    #[default]
    Unknown,
    Healthy,
    Unhealthy,
}

#[derive(Tabled, Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[tabled(rename_all = "UPPERCASE")]
pub struct NodeState {
    pub node_name: String,
    pub status: NodeStatus,
    #[tabled(display("tabled_display_option"))]
    pub message: Option<String>,
    #[tabled(skip)]
    pub host_info: Option<HostInfo>,
}

impl From<&NodeState> for K8sNode {
    fn from(val: &NodeState) -> Self {
        let mut metadata = ObjectMeta::default();
        let mut spec = NodeSpec::default();
        let mut status = K8sNodeStatus::default();

        metadata.name = Some(val.node_name.clone());
        metadata.namespace = Some("default".to_string());
        metadata.uid = Some(val.node_name.clone());

        status.phase = match val.status {
            Unknown => Some("Pending".to_string()),
            Healthy => Some("Ready".to_string()),
            Unhealthy => Some("Pending".to_string()),
        };

        spec.unschedulable = Some(!val.schedulable());

        let sys_info = val.host_info.as_ref().and_then(|h| h.system_info.clone());

        (
            status.capacity,
            status.allocatable,
            status.addresses,
            metadata.labels,
        ) = match sys_info {
            Some(si) => (
                Some(BTreeMap::<String, Quantity>::from([
                    ("cpu".to_string(), Quantity(format!("{}", si.num_cpus))),
                    (
                        "memory".to_string(),
                        Quantity(format!("{} Mib", si.total_memory_mib)),
                    ),
                ])),
                (Some(BTreeMap::<String, Quantity>::from([
                    (
                        "cpu".to_string(),
                        Quantity(format!(
                            "{}",
                            (si.num_cpus as f32) * (100.00 - si.cpu_usage) / 100.0
                        )),
                    ),
                    (
                        "memory".to_string(),
                        Quantity(format!("{} Mib", si.total_memory_mib - si.used_memory_mib)),
                    ),
                ]))),
                ({
                    let mut addresses = vec![NodeAddress {
                        address: si.hostname.clone(),
                        type_: "Hostname".to_string(),
                    }];
                    if let Some(ip) = si.internal_ip_address {
                        addresses.push(NodeAddress {
                            address: ip,
                            type_: "InternalIP".to_string(),
                        })
                    }
                    Some(addresses)
                }),
                Some(BTreeMap::<String, String>::from([
                    (SkateLabels::Arch.to_string(), si.platform.arch.clone()),
                    (SkateLabels::Nodename.to_string(), val.node_name.clone()),
                    (SkateLabels::Hostname.to_string(), si.hostname.clone()),
                ])),
            ),
            None => (None, None, None, None),
        };

        K8sNode {
            metadata,
            spec: Some(spec),
            status: Some(status),
        }
    }
}

impl NodeState {
    /// scores the node for scheduling based on free memory and cpu
    pub fn system_info(&self) -> Option<&SystemInfo> {
        self.host_info.as_ref().and_then(|h| h.system_info.as_ref())
    }
    pub fn filter_pods(&self, f: &dyn Fn(&PodmanPodInfo) -> bool) -> Vec<PodmanPodInfo> {
        self.host_info
            .as_ref()
            .and_then(|h| {
                h.system_info.clone().and_then(|i| {
                    i.pods
                        .map(|p| p.clone().into_iter().filter(|p| f(p)).collect::<Vec<_>>())
                })
            })
            .unwrap_or_default()
    }

    pub fn reconcile_object_creation(
        &mut self,
        object: &SupportedResources,
    ) -> Result<ReconciledResult, Box<dyn Error>> {
        match object {
            SupportedResources::Pod(pod) => {
                self.reconcile_pod_creation(&PodmanPodInfo::from((*pod).clone()))
            }
            // This is a no-op since the only thing that happens when during the Deployment's ScheduledOperation is that we write the manifest to file for future reference
            // The state change is all done by the Pods' scheduled operations
            SupportedResources::Deployment(_) => {
                /* nothing to do */
                Ok(ReconciledResult::default())
            }
            SupportedResources::DaemonSet(_) | SupportedResources::StatefulSet(_) => {
                /* nothing to do */
                Ok(ReconciledResult::default())
            }
            _ => self.reconcile_resource_creation(object),
        }
    }

    pub fn reconcile_object_deletion(
        &mut self,
        object: &SupportedResources,
    ) -> Result<crate::state::state::ReconciledResult, Box<dyn Error>> {
        match object {
            SupportedResources::Pod(pod) => {
                self.reconcile_pod_deletion(&PodmanPodInfo::from((*pod).clone()))
            }
            SupportedResources::Deployment(deployment) => {
                self.reconcile_deployment_deletion(deployment)
            }
            SupportedResources::DaemonSet(daemonset) => {
                self.reconcile_daemonset_deletion(daemonset)
            }
            _ => self.reconcile_resource_deletion(object),
        }
    }

    fn reconcile_resource_deletion(
        &mut self,
        object: &SupportedResources,
    ) -> Result<ReconciledResult, Box<dyn Error>> {
        self.host_info.as_mut().and_then(|hi| {
            hi.system_info.as_mut().and_then(|si| {
                Some(
                    si.resources
                        .iter()
                        .filter(|r| r.resource_type == object.into())
                        .collect::<Vec<_>>(),
                )
            })
        });
        Ok(ReconciledResult::removed())
    }

    fn reconcile_resource_creation(
        &mut self,
        object: &SupportedResources,
    ) -> Result<ReconciledResult, Box<dyn Error>> {
        self.host_info.as_mut().and_then(|hi| {
            hi.system_info.as_mut().and_then(|si| {
                if let Ok(mut resource) = ObjectListItem::try_from(object) {
                    // the new version replaces the one the node reported, and keeps its
                    // creation time as the node does
                    let replaced = si.resources.iter().find(|r| {
                        r.resource_type == resource.resource_type && r.name == resource.name
                    });
                    resource.created_at = replaced
                        .map(|r| r.created_at)
                        .unwrap_or_else(chrono::Local::now);
                    si.resources.retain(|r| {
                        r.resource_type != resource.resource_type || r.name != resource.name
                    });
                    si.resources.push(resource)
                }
                Some(si)
            })
        });

        Ok(ReconciledResult::added())
    }

    fn reconcile_pod_creation(
        &mut self,
        pod: &PodmanPodInfo,
    ) -> Result<ReconciledResult, Box<dyn Error>> {
        self.host_info.as_mut().and_then(|hi| {
            hi.system_info.as_mut().and_then(|si| {
                si.pods.as_mut().map(|pods| {
                    let mut pod = pod.clone();
                    pod.status = PodmanPodStatus::Created;
                    pods.push(pod);
                })
            })
        });

        Ok(ReconciledResult::added())
    }

    fn reconcile_pod_deletion(
        &mut self,
        pod: &PodmanPodInfo,
    ) -> Result<ReconciledResult, Box<dyn Error>> {
        self.host_info.as_mut().and_then(|hi| {
            hi.system_info.as_mut().and_then(|si| {
                si.pods
                    .as_mut()
                    .map(|pods| pods.retain(|p| p.name != pod.name))
            })
        });

        Ok(ReconciledResult::removed())
    }

    fn reconcile_daemonset_deletion(
        &mut self,
        daemonset: &DaemonSet,
    ) -> Result<ReconciledResult, Box<dyn Error>> {
        let name = metadata_name(daemonset).to_string();
        self.host_info.as_mut().and_then(|hi| {
            hi.system_info.as_mut().and_then(|si| {
                si.pods.as_mut().map(|pods| {
                    pods.iter()
                        .filter(|p| !p.daemonset().is_empty() && p.daemonset() != name)
                })
            })
        });
        Ok(ReconciledResult::removed())
    }

    fn reconcile_deployment_deletion(
        &mut self,
        deployment: &Deployment,
    ) -> Result<ReconciledResult, Box<dyn Error>> {
        let name = metadata_name(deployment).to_string();
        self.host_info.as_mut().and_then(|hi| {
            hi.system_info.as_mut().and_then(|si| {
                si.pods.as_mut().map(|pods| {
                    pods.iter()
                        .filter(|p| !p.deployment().is_empty() && p.deployment() != name)
                })
            })
        });
        Ok(ReconciledResult::removed())
    }

    /// Whether DaemonSet pods run here: the node is schedulable, or cordoned and otherwise
    /// healthy. DaemonSets tolerate cordons, as in Kubernetes, so a drained node keeps its
    /// DNS and ingress.
    pub fn runs_daemonsets(&self) -> bool {
        if self.schedulable() {
            return true;
        }
        match &self.host_info {
            Some(hi) => match hi.healthy() {
                Ok(()) => false,
                Err(errs) => errs
                    .iter()
                    .all(|e| e == crate::node_client::CORDONED_MESSAGE),
            },
            None => false,
        }
    }

    // whether we can schedule workloads on this node
    pub fn schedulable(&self) -> bool {
        if self.status != Healthy {
            return false;
        }

        self.host_info
            .as_ref()
            .and_then(|hi| hi.system_info.as_ref().map(|si| !si.cordoned))
            .unwrap_or(true)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ClusterState {
    pub cluster_name: String,
    /// The cluster's pinned ID region, from the config. PVC UID bases come from it.
    #[serde(default)]
    pub pinned_region: Option<PinnedRegion>,
    /// Each node's probed transfer rate in bytes per second, from the config.
    #[serde(default)]
    pub node_rates: BTreeMap<String, u64>,
    pub nodes: Vec<NodeState>,
}

#[derive(Default)]
pub struct ReconciledResult {
    pub removed: usize,
    pub added: usize,
    pub updated: usize,
}
impl ReconciledResult {
    fn removed() -> ReconciledResult {
        ReconciledResult {
            removed: 1,
            added: 0,
            updated: 0,
        }
    }
    fn added() -> ReconciledResult {
        ReconciledResult {
            removed: 0,
            added: 1,
            updated: 0,
        }
    }
    fn updated() -> ReconciledResult {
        ReconciledResult {
            removed: 0,
            added: 0,
            updated: 1,
        }
    }
}

/// Unwraps an Option, returning the value if it is Some, or continuing the loop if it is None.
macro_rules! unwrap_or_continue {
    ($opt: expr) => {
        match $opt {
            Some(v) => v,
            None => {
                continue;
            }
        }
    };
}

#[cfg(test)]
impl ClusterState {
    /// This state as a refresh limited to `scope` would report it: what the skatelet
    /// leaves out is dropped (openspec change `scoped-refresh`, D5).
    pub(crate) fn scoped(&self, scope: &crate::skatelet::protocol::InfoScope) -> ClusterState {
        let mut state = self.clone();
        for node in &mut state.nodes {
            let Some(host) = node.host_info.as_mut() else {
                continue;
            };
            if !scope.host {
                host.podman_version = None;
                host.ovs_version = None;
            }
            let Some(si) = host.system_info.as_mut() else {
                continue;
            };
            si.resources.retain(|r| scope.includes(&r.resource_type));
            if !scope.pods {
                si.pods = None;
            }
            if !scope.host {
                si.total_memory_mib = 0;
                si.used_memory_mib = 0;
                si.total_swap_mib = 0;
                si.used_swap_mib = 0;
                si.num_cpus = 0;
                si.cpu_freq_mhz = 0;
                si.cpu_usage = 0.0;
                si.cpu_brand = String::new();
                si.cpu_vendor_id = String::new();
                si.root_disk = None;
                si.internal_ip_address = None;
            }
        }
        state
    }
}

impl ClusterState {
    #[allow(unused)]
    pub fn reconcile_node(&mut self, node: &HostInfo) -> Result<ReconciledResult, Box<dyn Error>> {
        let pos = self
            .nodes
            .iter_mut()
            .find_position(|n| n.node_name == node.node_name);

        let result = match pos {
            Some((p, _obj)) => {
                self.nodes[p] = (*node).clone().into();
                ReconciledResult::updated()
            }
            None => {
                self.nodes.push((*node).clone().into());
                ReconciledResult::added()
            }
        };

        Ok(result)
    }

    pub fn reconcile_object_creation(
        &mut self,
        object: &SupportedResources,
        node_name: &str,
    ) -> Result<ReconciledResult, Box<dyn Error>> {
        let node = self
            .nodes
            .iter_mut()
            .find(|n| n.node_name == node_name)
            .ok_or(anyhow!("node not found: {}", node_name))?;
        node.reconcile_object_creation(object)
    }

    pub fn reconcile_object_deletion(
        &mut self,
        object: &SupportedResources,
        node_name: &str,
    ) -> Result<ReconciledResult, Box<dyn Error>> {
        let node = self
            .nodes
            .iter_mut()
            .find(|n| n.node_name == node_name)
            .ok_or(anyhow!("node not found: {}", node_name))?;
        node.reconcile_object_deletion(object)
    }

    /// The estimated rate from `source` to `target` from probes: the slower of the two
    /// nodes' rates, since a node's own link is usually the bottleneck.
    pub fn probed_rate(&self, source: &str, target: &str) -> Option<u64> {
        let rate = |n: &str| self.node_rates.get(n).copied();
        Some(rate(source)?.min(rate(target)?))
    }

    pub fn reconcile_all_nodes(
        &mut self,
        cluster_name: &str,
        config: &Config,
        host_info: &[HostInfo],
    ) -> Result<ReconciledResult, Box<dyn Error>> {
        let cluster = config.active_cluster(Some(cluster_name.to_string()))?;
        self.pinned_region = cluster.pinned_id_region;
        self.node_rates = cluster
            .nodes
            .iter()
            .filter_map(|n| Some((n.name.clone(), n.transfer_rate.as_ref()?.rate)))
            .filter(|(_, r)| *r > 0)
            .collect();

        let state_hosts: HashSet<String> = self.nodes.iter().map(|n| n.node_name.clone()).collect();

        let config_hosts: HashSet<String> = cluster.nodes.iter().map(|n| n.name.clone()).collect();

        let new = &config_hosts - &state_hosts;
        let orphaned = &state_hosts - &config_hosts;

        self.nodes = self
            .nodes
            .iter()
            .filter_map(|n| match orphaned.contains(&n.node_name) {
                false => Some(n.clone()),
                true => None,
            })
            .collect();

        let mut new_nodes: Vec<NodeState> = config
            .active_cluster(Some(cluster_name.to_string()))?
            .nodes
            .iter()
            .filter_map(|n| match new.contains(&n.name) {
                true => Some(NodeState {
                    node_name: n.name.clone(),
                    status: Unknown,
                    message: None,
                    host_info: None,
                }),
                false => None,
            })
            .collect();

        self.nodes.append(&mut new_nodes);

        let mut updated = 0;
        // now that we have our list, go through and mark them healthy or unhealthy
        self.nodes = self
            .nodes
            .iter()
            .map(|node| {
                let mut node = node.clone();
                match host_info.iter().find(|h| h.node_name == node.node_name) {
                    Some(info) => {
                        updated += 1;
                        (node.status, node.message) = info.status_and_message();
                        node.host_info = Some(info.clone())
                    }
                    None => {
                        node.status = Unknown;
                    }
                };
                node
            })
            .collect();

        Ok(ReconciledResult {
            removed: orphaned.len(),
            added: new.len(),
            updated,
        })
    }

    pub fn filter_pods(
        &self,
        f: &dyn Fn(&PodmanPodInfo) -> bool,
    ) -> Vec<(PodmanPodInfo, &NodeState)> {
        let res: Vec<_> = self
            .nodes
            .iter()
            .flat_map(|n| {
                n.filter_pods(&|p| f(p))
                    .into_iter()
                    .map(|p| (p, n))
                    .collect::<Vec<_>>()
            })
            .collect();
        res
    }

    pub fn locate_pods(&self, name: &str, namespace: &str) -> Vec<(PodmanPodInfo, &NodeState)> {
        // the pod manifest name is what podman will use to name the pod, thus has the namespace in it as a suffix
        self.filter_pods(&|p| {
            p.name == format!("{}.{}", name, namespace) && p.namespace() == namespace
        })
    }

    pub fn locate_deployment_pods(
        &self,
        name: &str,
        namespace: &str,
    ) -> Vec<(PodmanPodInfo, &NodeState)> {
        let name = name
            .strip_prefix(format!("{}.", namespace).as_str())
            .unwrap_or(name);
        self.filter_pods(&|p| p.deployment() == name && p.namespace() == namespace)
    }

    /// The pods of StatefulSet `name` in `namespace`, on every node.
    pub fn locate_statefulset_pods(
        &self,
        name: &str,
        namespace: &str,
    ) -> Vec<(PodmanPodInfo, &NodeState)> {
        self.filter_pods(&|p| p.statefulset() == name && p.namespace() == namespace)
    }

    // the catalogue is the list of 'applied' resources.
    // does not include pods created due to another resource being applied
    pub fn catalogue_mut(
        &mut self,
        filter_node: Option<&str>,
        filter_types: &[ResourceType],
    ) -> Vec<MutCatalogueItem<'_>> {
        let deleted: HashSet<String> = match filter_node {
            Some(_) => HashSet::new(),
            None => self
                .deleted_copies(filter_types, None)
                .iter()
                .map(|d| catalogue_key(d.object))
                .collect(),
        };
        self.nodes
            .iter_mut()
            .filter(|n| filter_node.is_none() || n.node_name == filter_node.unwrap())
            .filter_map(|n| {
                n.host_info.as_mut().and_then(|hi| {
                    hi.system_info
                        .as_mut()
                        .map(|si| extract_mut_catalog(&n.node_name, si, filter_types))
                })
            })
            .flatten()
            .filter(|x| !deleted.contains(&catalogue_key(x.object)))
            // sort by time descending
            .sorted_by(|a, b| a.object.updated_at.cmp(&b.object.updated_at))
            // will ignore duplicates,
            .unique_by(|x| format!("{}-{}", x.object.resource_type, x.object.name))
            .collect()
    }

    pub fn catalogue(
        &self,
        filter_node: Option<&str>,
        filter_types: &[ResourceType],
        namespace: Option<&str>,
        name: Option<&str>,
    ) -> Vec<CatalogueItem<'_, '_, '_, '_>> {
        self.catalogue_warning(filter_node, filter_types, namespace, name, true)
    }

    pub fn quiet_catalogue(
        &self,
        filter_types: &[ResourceType],
        namespace: Option<&str>,
        name: Option<&str>,
    ) -> Vec<CatalogueItem<'_, '_, '_, '_>> {
        self.catalogue_warning(None, filter_types, namespace, name, false)
    }

    fn catalogue_warning(
        &self,
        filter_node: Option<&str>,
        filter_types: &[ResourceType],
        namespace: Option<&str>,
        name: Option<&str>,
        warn: bool,
    ) -> Vec<CatalogueItem<'_, '_, '_, '_>> {
        let (live, deleted) = self.split_copies(filter_node, filter_types, namespace, name);
        if warn {
            for d in &deleted {
                eprintln!("WARNING: {}", d);
            }
        }
        live.into_values()
            .filter_map(|c| Self::catalogue_item(c, warn))
            .collect()
    }

    pub fn deleted_copies(
        &self,
        filter_types: &[ResourceType],
        namespace: Option<&str>,
    ) -> Vec<DeletedCopy<'_, '_>> {
        self.split_copies(None, filter_types, namespace, None).1
    }

    pub fn tombstone_floor(&self, kind: &ResourceType, namespace: &str, name: &str) -> i64 {
        self.tombstones()
            .filter(|t| t.matches(kind, namespace, name))
            .map(|t| t.generation)
            .max()
            .unwrap_or_default()
    }

    pub fn tombstones(&self) -> impl Iterator<Item = &Tombstone> {
        self.nodes
            .iter()
            .filter_map(|n| n.host_info.as_ref()?.system_info.as_ref())
            .flat_map(|si| si.tombstones.iter())
    }

    #[allow(clippy::type_complexity)]
    fn split_copies(
        &self,
        filter_node: Option<&str>,
        filter_types: &[ResourceType],
        namespace: Option<&str>,
        name: Option<&str>,
    ) -> (
        HashMap<String, Vec<(&ObjectListItem, &NodeState)>>,
        Vec<DeletedCopy<'_, '_>>,
    ) {
        let mut floors: HashMap<String, &Tombstone> = HashMap::new();
        for t in self.tombstones() {
            if t.resource_type == ResourceType::Namespace {
                continue;
            }
            let key = format!(
                "{}-{}",
                t.resource_type,
                crate::util::NamespacedName::new(&t.name, &t.namespace)
            );
            match floors.get(&key) {
                Some(f) if f.generation >= t.generation => {}
                _ => {
                    floors.insert(key, t);
                }
            }
        }

        let mut copies: HashMap<String, Vec<(&ObjectListItem, &NodeState)>> = HashMap::new();
        for node in &self.nodes {
            if filter_node.is_some() && node.node_name != filter_node.unwrap_or_default() {
                continue;
            }

            let si = node
                .host_info
                .as_ref()
                .and_then(|hi| hi.system_info.as_ref());
            let si = unwrap_or_continue!(si);

            for object in extract_catalog(si, filter_types, namespace, name) {
                copies
                    .entry(catalogue_key(object))
                    .or_default()
                    .push((object, node));
            }
        }

        let mut deleted = vec![];
        if filter_node.is_some() {
            return (copies, deleted);
        }
        copies.retain(|key, c| {
            let Some(tombstone) = floors.get(key) else {
                return true;
            };
            if c.iter().any(|(o, _)| o.generation > tombstone.generation) {
                return true;
            }
            let mut nodes: Vec<&NodeState> = vec![];
            for (_, node) in c.iter() {
                push_unique(&mut nodes, node);
            }
            deleted.push(DeletedCopy {
                object: c[0].0,
                nodes,
                tombstone,
            });
            false
        });
        deleted.sort_by_key(|d| catalogue_key(d.object));
        (copies, deleted)
    }

    fn catalogue_item<'o, 'n>(
        copies: Vec<(&'o ObjectListItem, &'n NodeState)>,
        warn: bool,
    ) -> Option<CatalogueItem<'o, 'o, 'n, 'n>> {
        let top = copies.iter().map(|(o, _)| o.generation).max()?;
        let first = copies[0].0;
        if first.resource_type == ResourceType::Namespace
            && copies
                .iter()
                .any(|(r, _)| !crate::namespaces::same_copy(first, r))
        {
            if warn {
                eprintln!(
                    "WARNING: Namespace {} differs across {}. Reapply a reviewed manifest with admin access.",
                    first.name.name,
                    copies.iter().map(|(_, n)| &n.node_name).join(", ")
                );
            }
            return None;
        }
        let name = copies[0].0.name.to_string();

        let mut groups: Vec<(&'o ObjectListItem, Vec<&'n NodeState>)> = vec![];
        let mut unhashed: Vec<(&'o ObjectListItem, &'n NodeState)> = vec![];
        for &(object, node) in copies.iter().filter(|(o, _)| o.generation == top) {
            if object.manifest_hash.is_empty() {
                unhashed.push((object, node));
                continue;
            }
            match groups
                .iter_mut()
                .find(|(o, _)| o.manifest_hash == object.manifest_hash)
            {
                Some((newest, nodes)) => {
                    if object.updated_at > newest.updated_at {
                        *newest = object;
                    }
                    push_unique(nodes, node);
                }
                None => groups.push((object, vec![node])),
            }
        }

        let latest = groups
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| {
                a.0.updated_at
                    .cmp(&b.0.updated_at)
                    .then_with(|| a.0.manifest_hash.cmp(&b.0.manifest_hash))
            })
            .map(|(i, _)| i);

        let (object, mut nodes) = match latest {
            Some(i) => groups.remove(i),
            None => (unhashed[0].0, vec![]),
        };
        for (_, node) in &unhashed {
            push_unique(&mut nodes, node);
        }

        if warn && !groups.is_empty() {
            let sides = std::iter::once(&nodes)
                .chain(groups.iter().map(|(_, n)| n))
                .map(|n| n.iter().map(|n| n.node_name.to_string()).join(", "))
                .join(" and ");
            eprintln!(
                "WARNING: {}: {} differs between {} at generation {}; it was probably applied from two places at once. Apply it again to make the nodes agree",
                name, object.resource_type, sides, top,
            );
        }

        let mut conflict: Vec<ConflictingResource> = groups
            .into_iter()
            .map(|(object, nodes)| ConflictingResource {
                object,
                nodes,
                reason: ConflictReason::Diverged,
            })
            .collect();

        let mut lesser: Vec<ConflictingResource> = vec![];
        for &(older, node) in copies.iter().filter(|(o, _)| o.generation < top) {
            match lesser
                .iter_mut()
                .find(|c| c.object.generation == older.generation)
            {
                Some(c) => push_unique(&mut c.nodes, node),
                None => lesser.push(ConflictingResource {
                    object: older,
                    nodes: vec![node],
                    reason: ConflictReason::LesserVersion,
                }),
            }
        }
        for c in lesser.iter().filter(|_| warn) {
            eprintln!(
                "WARNING: {}: resource on {} has generation {} when latest is {}",
                name,
                c.nodes.iter().map(|n| n.node_name.to_string()).join(", "),
                c.object.generation,
                top
            );
        }
        conflict.extend(lesser);

        Some(CatalogueItem {
            object,
            conflict,
            nodes,
        })
    }
}

fn catalogue_key(object: &ObjectListItem) -> String {
    format!("{}-{}", object.resource_type, object.name)
}

pub struct DeletedCopy<'a, 'b> {
    pub object: &'a ObjectListItem,
    pub nodes: Vec<&'b NodeState>,
    pub tombstone: &'a Tombstone,
}

impl Display for DeletedCopy<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {} was deleted{} at {} but is still on {}; run skate delete again, or apply it to bring it back",
            self.object.name,
            self.object.resource_type,
            match self.tombstone.deleted_by.is_empty() {
                true => String::new(),
                false => format!(" by {}", self.tombstone.deleted_by),
            },
            self.tombstone.deleted_at.format("%Y-%m-%d %H:%M UTC"),
            self.nodes
                .iter()
                .map(|n| n.node_name.to_string())
                .join(", "),
        )
    }
}

fn push_unique<'n>(nodes: &mut Vec<&'n NodeState>, node: &'n NodeState) {
    if !nodes.iter().any(|n| std::ptr::eq(*n, node)) {
        nodes.push(node);
    }
}

fn extract_mut_catalog<'a>(
    n: &str,
    si: &'a mut SystemInfo,
    filter_types: &[ResourceType],
) -> Vec<MutCatalogueItem<'a>> {
    let all_types = filter_types.is_empty();

    si.resources
        .iter_mut()
        .filter(|c| all_types || filter_types.contains(&c.resource_type))
        .map(|o| MutCatalogueItem {
            object: o,
            node: n.to_string(),
        })
        .collect()
}

fn extract_catalog<'a>(
    si: &'a SystemInfo,
    filter_types: &[ResourceType],
    namespace: Option<&str>,
    name: Option<&str>,
) -> Vec<&'a ObjectListItem> {
    let all_types = filter_types.is_empty();

    (&si.resources)
        .into_iter()
        .filter(|c| all_types || filter_types.contains(&c.resource_type))
        .filter(|c| c.matches_ns_name(name.unwrap_or_default(), namespace.unwrap_or_default()))
        .collect()
}

// holds references to a resource
pub struct MutCatalogueItem<'a> {
    pub object: &'a mut ObjectListItem,
    #[allow(unused)]
    pub node: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictReason {
    LesserVersion,
    Diverged,
}

pub struct ConflictingResource<'a, 'b> {
    pub object: &'a ObjectListItem,
    pub nodes: Vec<&'b NodeState>,
    pub reason: ConflictReason,
}

impl Display for ConflictingResource<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} on {} has {}",
            self.object.name,
            self.nodes
                .iter()
                .map(|i| i.node_name.to_string())
                .join(", "),
            match self.reason {
                ConflictReason::LesserVersion =>
                    format!("lower generation ({}) than latest", self.object.generation),
                ConflictReason::Diverged => format!(
                    "different content at the latest generation ({})",
                    self.object.generation
                ),
            }
        )
    }
}
pub struct CatalogueItem<'a, 'b, 'c, 'd> {
    pub object: &'a ObjectListItem,
    pub conflict: Vec<ConflictingResource<'b, 'c>>,
    pub nodes: Vec<&'d NodeState>,
}

#[cfg(test)]
mod tests {
    use crate::node_client::HostInfo;
    use crate::object_list_item::ObjectListItem;
    use crate::skatelet::SystemInfo;
    use crate::skatelet::database::resource::ResourceType;
    use crate::state::state::{ClusterState, ConflictReason, NodeState, NodeStatus};
    use itertools::Itertools;

    #[test]
    fn refresh_keeps_a_route_warning_on_a_healthy_node() {
        use crate::config::{Cluster, Config, Node};
        use crate::skatelet::routes::RoutesReport;
        let config = Config {
            current_context: Some("c".into()),
            clusters: vec![Cluster {
                name: "c".into(),
                nodes: vec![Node {
                    name: "n1".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let info = HostInfo {
            node_name: "n1".into(),
            skatelet_version: Some("1.0.0".into()),
            system_info: Some(SystemInfo {
                routes: Some(RoutesReport::Missing),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut state = ClusterState {
            cluster_name: "c".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![],
        };

        state.reconcile_all_nodes("c", &config, &[info]).unwrap();

        assert_eq!(state.nodes[0].status, NodeStatus::Healthy);
        assert!(
            state.nodes[0]
                .message
                .as_deref()
                .is_some_and(|m| m.starts_with("Routes status missing")),
            "{:?}",
            state.nodes[0].message
        );
    }

    #[test]
    fn should_detect_conflicts() {
        let state = ClusterState {
            cluster_name: "test".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![
                NodeState {
                    node_name: "node1".to_string(),
                    status: NodeStatus::Healthy,
                    message: None,
                    host_info: Some(HostInfo {
                        node_name: "node1".to_string(),
                        system_info: Some(SystemInfo {
                            resources: vec![
                                ObjectListItem {
                                    name: "same-version.ns".into(),
                                    resource_type: ResourceType::Pod,
                                    generation: 1,
                                    ..Default::default()
                                },
                                ObjectListItem {
                                    name: "lesser-version.ns".into(),
                                    resource_type: ResourceType::Pod,
                                    generation: 2,
                                    ..Default::default()
                                },
                                ObjectListItem {
                                    name: "greater-version.ns".into(),
                                    resource_type: ResourceType::Pod,
                                    generation: 1,
                                    ..Default::default()
                                },
                            ],
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                },
                NodeState {
                    node_name: "node2".to_string(),
                    status: NodeStatus::Healthy,
                    message: None,
                    host_info: Some(HostInfo {
                        node_name: "node2".to_string(),
                        system_info: Some(SystemInfo {
                            resources: vec![
                                ObjectListItem {
                                    name: "same-version.ns".into(),
                                    resource_type: ResourceType::Pod,
                                    generation: 1,
                                    ..Default::default()
                                },
                                ObjectListItem {
                                    name: "lesser-version.ns".into(),
                                    resource_type: ResourceType::Pod,
                                    generation: 1,
                                    ..Default::default()
                                },
                                ObjectListItem {
                                    name: "greater-version.ns".into(),
                                    resource_type: ResourceType::Pod,
                                    generation: 2,
                                    ..Default::default()
                                },
                            ],
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                },
            ],
        };

        let same_version =
            state.catalogue(None, &[ResourceType::Pod], Some("ns"), Some("same-version"));
        assert_eq!(same_version.len(), 1);
        assert_eq!(
            same_version[0].object.name.to_string(),
            "same-version.ns".to_string()
        );
        assert_eq!(same_version[0].conflict.len(), 0);

        let lesser_version = state.catalogue(
            None,
            &[ResourceType::Pod],
            Some("ns"),
            Some("lesser-version"),
        );
        assert_eq!(lesser_version.len(), 1);
        assert_eq!(
            lesser_version[0].object.name.to_string(),
            "lesser-version.ns".to_string()
        );
        assert_eq!(lesser_version[0].object.generation, 2);
        assert_eq!(lesser_version[0].conflict.len(), 1);
        assert_eq!(
            lesser_version[0].conflict[0].object.name.to_string(),
            "lesser-version.ns".to_string()
        );
        assert_eq!(lesser_version[0].conflict[0].nodes.len(), 1);
        assert_eq!(
            lesser_version[0].conflict[0].nodes[0].node_name,
            "node2".to_string()
        );
        assert_eq!(lesser_version[0].conflict[0].object.generation, 1);

        let greater_version = state.catalogue(
            None,
            &[ResourceType::Pod],
            Some("ns"),
            Some("greater-version"),
        );
        assert_eq!(greater_version.len(), 1);
        assert_eq!(
            greater_version[0].object.name.to_string(),
            "greater-version.ns".to_string()
        );
        assert_eq!(greater_version[0].object.generation, 2);
        assert_eq!(greater_version[0].conflict.len(), 1);
        assert_eq!(
            greater_version[0].conflict[0].object.name.to_string(),
            "greater-version.ns".to_string()
        );
        assert_eq!(greater_version[0].conflict[0].nodes.len(), 1);
        assert_eq!(
            greater_version[0].conflict[0].nodes[0].node_name,
            "node1".to_string()
        );
        assert_eq!(greater_version[0].conflict[0].object.generation, 1);
    }

    fn node_with(name: &str, resources: Vec<ObjectListItem>) -> NodeState {
        NodeState {
            node_name: name.to_string(),
            status: NodeStatus::Healthy,
            message: None,
            host_info: Some(HostInfo {
                node_name: name.to_string(),
                system_info: Some(SystemInfo {
                    resources,
                    ..Default::default()
                }),
                ..Default::default()
            }),
        }
    }

    fn configmap(generation: i64, hash: &str, minutes_ago: i64) -> ObjectListItem {
        ObjectListItem {
            name: "app.ns".into(),
            resource_type: ResourceType::ConfigMap,
            generation,
            manifest_hash: hash.to_string(),
            updated_at: chrono::Local::now() - chrono::Duration::minutes(minutes_ago),
            ..Default::default()
        }
    }

    fn cluster(nodes: Vec<NodeState>) -> ClusterState {
        ClusterState {
            cluster_name: "test".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes,
        }
    }

    fn node_names(nodes: &[&NodeState]) -> Vec<String> {
        nodes.iter().map(|n| n.node_name.clone()).sorted().collect()
    }

    #[test]
    fn a_planned_copy_keeps_the_creation_time_of_the_copy_it_replaces() {
        let yaml =
            "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: app, namespace: ns}\ndata: {A: b}\n";
        let mut old = crate::test_helpers::objects::stored_record(yaml, |_| {});
        let created = chrono::Local::now() - chrono::Duration::days(3);
        old.created_at = created;
        let mut node = node_with("node1", vec![old]);
        let v: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        let mut planned = crate::supported_resources::SupportedResources::try_from(&v)
            .unwrap()
            .fixup()
            .unwrap();
        planned
            .metadata_mut()
            .labels
            .get_or_insert_default()
            .insert(
                crate::util::SkateLabels::Hash.to_string(),
                "new".to_string(),
            );
        node.reconcile_object_creation(&planned).unwrap();
        let resources = &node.system_info().unwrap().resources;
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0].manifest_hash, "new");
        assert_eq!(resources[0].created_at, created);

        let mut fresh = node_with("node2", vec![]);
        fresh.reconcile_object_creation(&planned).unwrap();
        let age = chrono::Local::now() - fresh.system_info().unwrap().resources[0].created_at;
        assert!(age < chrono::Duration::minutes(1), "{age}");
    }

    fn tombstoned(mut node: NodeState, generation: i64) -> NodeState {
        let si = node
            .host_info
            .as_mut()
            .and_then(|h| h.system_info.as_mut())
            .unwrap();
        si.tombstones
            .push(crate::skatelet::database::tombstone::Tombstone {
                resource_type: ResourceType::ConfigMap,
                namespace: "ns".to_string(),
                name: "app".to_string(),
                generation,
                deleted_at: chrono::Utc::now(),
                deleted_by: "ci".to_string(),
            });
        node
    }

    #[test]
    fn copy_at_or_below_the_tombstone_is_deleted() {
        let state = cluster(vec![
            tombstoned(node_with("node1", vec![]), 5),
            node_with("node2", vec![]),
            node_with("node3", vec![configmap(5, "old", 60)]),
        ]);
        assert!(
            state
                .catalogue(None, &[ResourceType::ConfigMap], None, None)
                .is_empty()
        );
        assert!(state.clone().catalogue_mut(None, &[]).is_empty());
        let deleted = state.deleted_copies(&[], None);
        assert_eq!(deleted.len(), 1);
        assert_eq!(node_names(&deleted[0].nodes), vec!["node3"]);
        assert_eq!(deleted[0].tombstone.generation, 5);
        assert!(
            deleted[0].to_string().contains("deleted by ci"),
            "{}",
            deleted[0]
        );
        assert!(
            deleted[0].to_string().contains("still on node3"),
            "{}",
            deleted[0]
        );
    }

    #[test]
    fn copy_above_the_tombstone_is_live_and_older_copies_are_behind() {
        let state = cluster(vec![
            tombstoned(node_with("node1", vec![configmap(6, "new", 1)]), 5),
            node_with("node3", vec![configmap(4, "old", 60)]),
        ]);
        assert!(state.deleted_copies(&[], None).is_empty());
        let items = state.catalogue(None, &[ResourceType::ConfigMap], None, None);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].object.manifest_hash, "new");
        assert_eq!(items[0].conflict[0].reason, ConflictReason::LesserVersion);
    }

    #[test]
    fn one_nodes_view_still_sees_a_deleted_copy() {
        let state = cluster(vec![
            tombstoned(node_with("node1", vec![]), 5),
            node_with("node3", vec![configmap(5, "old", 60)]),
        ]);
        assert_eq!(
            state
                .catalogue(Some("node3"), &[ResourceType::ConfigMap], None, None)
                .len(),
            1
        );
        assert_eq!(
            state.tombstone_floor(&ResourceType::ConfigMap, "ns", "app"),
            5
        );
    }

    #[test]
    fn same_generation_with_other_content_is_a_conflict() {
        let state = cluster(vec![
            node_with("node1", vec![configmap(4, "aaa", 5)]),
            node_with("node2", vec![configmap(4, "bbb", 1)]),
            node_with("node3", vec![configmap(4, "aaa", 5)]),
        ]);
        let items = state.catalogue(None, &[ResourceType::ConfigMap], Some("ns"), Some("app"));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].object.manifest_hash, "bbb");
        assert_eq!(node_names(&items[0].nodes), vec!["node2"]);
        assert_eq!(items[0].conflict.len(), 1);
        let c = &items[0].conflict[0];
        assert_eq!(c.reason, ConflictReason::Diverged);
        assert_eq!(c.object.manifest_hash, "aaa");
        assert_eq!(node_names(&c.nodes), vec!["node1", "node3"]);
    }

    #[test]
    fn diverged_latest_does_not_depend_on_node_order() {
        let state = cluster(vec![
            node_with("node1", vec![configmap(4, "new", 1)]),
            node_with("node2", vec![configmap(4, "old", 5)]),
            node_with("node3", vec![configmap(4, "new", 1)]),
        ]);
        let items = state.catalogue(None, &[ResourceType::ConfigMap], Some("ns"), Some("app"));
        assert_eq!(items[0].object.manifest_hash, "new");
        assert_eq!(node_names(&items[0].nodes), vec!["node1", "node3"]);
        assert_eq!(items[0].conflict.len(), 1);
        assert_eq!(node_names(&items[0].conflict[0].nodes), vec!["node2"]);
    }

    #[test]
    fn newer_generation_wins_over_diverged_copies() {
        let state = cluster(vec![
            node_with("node1", vec![configmap(4, "aaa", 5)]),
            node_with("node2", vec![configmap(4, "bbb", 4)]),
            node_with("node3", vec![configmap(5, "ccc", 1)]),
        ]);
        let items = state.catalogue(None, &[ResourceType::ConfigMap], Some("ns"), Some("app"));
        assert_eq!(items[0].object.generation, 5);
        assert_eq!(node_names(&items[0].nodes), vec!["node3"]);
        assert_eq!(items[0].conflict.len(), 1);
        let c = &items[0].conflict[0];
        assert_eq!(c.reason, ConflictReason::LesserVersion);
        assert_eq!(c.object.generation, 4);
        assert_eq!(node_names(&c.nodes), vec!["node1", "node2"]);
    }

    #[test]
    fn copy_without_a_hash_read_first_does_not_hide_divergence() {
        let state = cluster(vec![
            node_with("node1", vec![configmap(4, "", 9)]),
            node_with("node2", vec![configmap(4, "aaa", 5)]),
            node_with("node3", vec![configmap(4, "bbb", 1)]),
        ]);
        let items = state.catalogue(None, &[ResourceType::ConfigMap], Some("ns"), Some("app"));
        assert_eq!(items[0].object.manifest_hash, "bbb");
        assert_eq!(node_names(&items[0].nodes), vec!["node1", "node3"]);
        assert_eq!(items[0].conflict.len(), 1);
        let c = &items[0].conflict[0];
        assert_eq!(c.reason, ConflictReason::Diverged);
        assert_eq!(c.object.manifest_hash, "aaa");
        assert_eq!(node_names(&c.nodes), vec!["node2"]);
    }

    #[test]
    fn copy_without_a_hash_is_never_reported_as_diverged() {
        for order in [[0, 1, 2], [1, 0, 2], [2, 1, 0], [1, 2, 0]] {
            let all = [
                ("node1", configmap(4, "aaa", 5)),
                ("node2", configmap(4, "", 9)),
                ("node3", configmap(4, "bbb", 1)),
            ];
            let state = cluster(
                order
                    .iter()
                    .map(|&i| node_with(all[i].0, vec![all[i].1.clone()]))
                    .collect(),
            );
            let items = state.catalogue(None, &[ResourceType::ConfigMap], Some("ns"), Some("app"));
            assert_eq!(items[0].object.manifest_hash, "bbb", "{order:?}");
            assert_eq!(
                node_names(&items[0].nodes),
                vec!["node2", "node3"],
                "{order:?}"
            );
            assert_eq!(items[0].conflict.len(), 1, "{order:?}");
            assert_eq!(
                node_names(&items[0].conflict[0].nodes),
                vec!["node1"],
                "{order:?}"
            );
        }
    }

    #[test]
    fn tied_write_times_pick_the_same_latest_in_any_order() {
        let at = chrono::Local::now();
        let copy = |hash: &str| ObjectListItem {
            updated_at: at,
            ..configmap(4, hash, 0)
        };
        let a = cluster(vec![
            node_with("node1", vec![copy("aaa")]),
            node_with("node2", vec![copy("bbb")]),
        ]);
        let b = cluster(vec![
            node_with("node2", vec![copy("bbb")]),
            node_with("node1", vec![copy("aaa")]),
        ]);
        let latest = |s: &ClusterState| {
            s.catalogue(None, &[ResourceType::ConfigMap], Some("ns"), Some("app"))[0]
                .object
                .manifest_hash
                .clone()
        };
        assert_eq!(latest(&a), latest(&b));
    }

    #[test]
    fn copies_without_a_hash_do_not_diverge() {
        let state = cluster(vec![
            node_with("node1", vec![configmap(4, "", 5)]),
            node_with("node2", vec![configmap(4, "bbb", 1)]),
        ]);
        let items = state.catalogue(None, &[ResourceType::ConfigMap], Some("ns"), Some("app"));
        assert!(items[0].conflict.is_empty());
        assert_eq!(items[0].nodes.len(), 2);
    }
}
