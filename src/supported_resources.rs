use crate::node_client::NodeClients;
use crate::object_list_item::ObjectListItem;
use crate::skatelet::database::resource::ResourceType;
use crate::spec::cert::ClusterIssuer;
use crate::state::state::NodeState;
use crate::util::{NamespacedName, SkateLabels, metadata_name};
use anyhow::anyhow;
use k8s_openapi::Resource;
use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, StatefulSet};
use k8s_openapi::api::batch::v1::CronJob;
use k8s_openapi::api::core::v1::{
    ConfigMap, Namespace, PersistentVolumeClaim, Pod, PodSpec, PodTemplateSpec, Secret, Service,
};
use k8s_openapi::api::networking::v1::{Ingress, IngressClass};
use k8s_openapi::api::storage::v1::StorageClass;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use serde::{Deserialize, Serialize};
use serde_yaml::Value;
use std::collections::HashMap;
use std::error::Error;
use strum_macros::Display;

/// The namespace StorageClasses are recorded under. They are cluster-scoped.
pub const STORAGE_CLASS_NAMESPACE: &str = "skate";

#[derive(Debug, PartialEq, Serialize, Deserialize, Display, Clone)]
pub enum SupportedResources {
    #[strum(serialize = "Pod")]
    Pod(Pod),
    #[strum(serialize = "Deployment")]
    Deployment(Deployment),
    #[strum(serialize = "DaemonSet")]
    DaemonSet(DaemonSet),
    #[strum(serialize = "StatefulSet")]
    StatefulSet(StatefulSet),
    #[strum(serialize = "Ingress")]
    Ingress(Ingress),
    #[strum(serialize = "IngressClass")]
    IngressClass(IngressClass),
    #[strum(serialize = "CronJob")]
    CronJob(CronJob),
    #[strum(serialize = "Secret")]
    Secret(Secret),
    #[strum(serialize = "ConfigMap")]
    ConfigMap(ConfigMap),
    #[strum(serialize = "Service")]
    Service(Service),
    #[strum(serialize = "ClusterIssuer")]
    ClusterIssuer(ClusterIssuer),
    #[strum(serialize = "Namespace")]
    Namespace(Namespace),
    #[strum(serialize = "PersistentVolumeClaim")]
    PersistentVolumeClaim(PersistentVolumeClaim),
    #[strum(serialize = "StorageClass")]
    StorageClass(StorageClass),
}

impl Into<ResourceType> for &SupportedResources {
    fn into(self) -> ResourceType {
        match self {
            SupportedResources::Pod(_) => ResourceType::Pod,
            SupportedResources::Deployment(_) => ResourceType::Deployment,
            SupportedResources::DaemonSet(_) => ResourceType::DaemonSet,
            SupportedResources::StatefulSet(_) => ResourceType::StatefulSet,
            SupportedResources::Ingress(_) => ResourceType::Ingress,
            SupportedResources::CronJob(_) => ResourceType::CronJob,
            SupportedResources::Secret(_) => ResourceType::Secret,
            SupportedResources::ConfigMap(_) => ResourceType::ConfigMap,
            SupportedResources::Service(_) => ResourceType::Service,
            SupportedResources::ClusterIssuer(_) => ResourceType::ClusterIssuer,
            SupportedResources::Namespace(_) => ResourceType::Namespace,
            SupportedResources::PersistentVolumeClaim(_) => ResourceType::PersistentVolumeClaim,
            SupportedResources::IngressClass(_) => ResourceType::IngressClass,
            SupportedResources::StorageClass(_) => ResourceType::StorageClass,
        }
    }
}

impl TryFrom<&ObjectListItem> for SupportedResources {
    type Error = Box<dyn Error>;

    fn try_from(value: &ObjectListItem) -> Result<SupportedResources, Self::Error> {
        if value.manifest.is_none() {
            return Err(anyhow!("manifest was empty").into());
        }
        SupportedResources::try_from(value.manifest.as_ref().unwrap())
    }
}

impl TryFrom<&Value> for SupportedResources {
    type Error = Box<dyn Error>;

    fn try_from(value: &Value) -> Result<Self, Self::Error> {
        let api_version_key = Value::String("apiVersion".to_owned());
        let kind_key = Value::String("kind".to_owned());

        let api_version = value.get(&api_version_key).and_then(Value::as_str);
        let kind = value.get(&kind_key).and_then(Value::as_str);
        match (api_version, kind) {
            (Some(api_version), Some(kind)) => {
                if api_version == Namespace::API_VERSION && kind == Namespace::KIND {
                    let ns: Namespace = serde::Deserialize::deserialize(value)?;
                    crate::namespaces::validate(&ns)?;
                    Ok(Self::Namespace(ns))
                } else if api_version == Pod::API_VERSION && kind == Pod::KIND {
                    let pod: Pod = serde::Deserialize::deserialize(value)?;
                    Ok(SupportedResources::Pod(pod))
                } else if api_version == Deployment::API_VERSION && kind == Deployment::KIND {
                    let deployment: Deployment = serde::Deserialize::deserialize(value)?;
                    Ok(SupportedResources::Deployment(deployment))
                } else if api_version == DaemonSet::API_VERSION && kind == DaemonSet::KIND {
                    let daemonset: DaemonSet = serde::Deserialize::deserialize(value)?;
                    Ok(SupportedResources::DaemonSet(daemonset))
                } else if api_version == StatefulSet::API_VERSION && kind == StatefulSet::KIND {
                    let sts: StatefulSet = serde::Deserialize::deserialize(value)?;
                    Ok(SupportedResources::StatefulSet(sts))
                } else if api_version == Ingress::API_VERSION && kind == Ingress::KIND {
                    let ingress: Ingress = serde::Deserialize::deserialize(value)?;
                    Ok(SupportedResources::Ingress(ingress))
                } else if api_version == CronJob::API_VERSION && kind == CronJob::KIND {
                    let cronjob: CronJob = serde::Deserialize::deserialize(value)?;
                    Ok(SupportedResources::CronJob(cronjob))
                } else if api_version == Secret::API_VERSION && kind == Secret::KIND {
                    let secret: Secret = serde::Deserialize::deserialize(value)?;
                    Ok(SupportedResources::Secret(secret))
                } else if api_version == ConfigMap::API_VERSION && kind == ConfigMap::KIND {
                    let configmap: ConfigMap = serde::Deserialize::deserialize(value)?;
                    Ok(SupportedResources::ConfigMap(configmap))
                } else if api_version == Service::API_VERSION && kind == Service::KIND {
                    let service: Service = serde::Deserialize::deserialize(value)?;
                    Ok(SupportedResources::Service(service))
                } else if api_version == ClusterIssuer::API_VERSION && kind == ClusterIssuer::KIND {
                    let clusterissuer: ClusterIssuer = serde::Deserialize::deserialize(value)?;
                    Ok(SupportedResources::ClusterIssuer(clusterissuer))
                } else if api_version == PersistentVolumeClaim::API_VERSION
                    && kind == PersistentVolumeClaim::KIND
                {
                    let pvc: PersistentVolumeClaim = serde::Deserialize::deserialize(value)?;
                    Ok(SupportedResources::PersistentVolumeClaim(pvc))
                } else if api_version == IngressClass::API_VERSION && kind == IngressClass::KIND {
                    Ok(SupportedResources::IngressClass(
                        serde::Deserialize::deserialize(value)?,
                    ))
                } else if api_version == StorageClass::API_VERSION && kind == StorageClass::KIND {
                    let class: StorageClass = serde::Deserialize::deserialize(value)?;
                    Ok(SupportedResources::StorageClass(class))
                } else {
                    Err(anyhow!(format!(
                        "unsupported resource: version {}, kind {}",
                        api_version, kind
                    ))
                    .into())
                }
            }
            _ => Err(anyhow!("resource missing 'kind' and 'apiVersion' fields").into()),
        }
    }
}

impl SupportedResources {
    pub fn name(&self) -> NamespacedName {
        match self {
            SupportedResources::Pod(r) => metadata_name(r),
            SupportedResources::Deployment(r) => metadata_name(r),
            SupportedResources::DaemonSet(r) => metadata_name(r),
            SupportedResources::StatefulSet(r) => metadata_name(r),
            SupportedResources::Ingress(r) => metadata_name(r),
            SupportedResources::CronJob(r) => metadata_name(r),
            SupportedResources::Secret(s) => metadata_name(s),
            SupportedResources::ConfigMap(c) => metadata_name(c),
            SupportedResources::Service(s) => metadata_name(s),
            SupportedResources::ClusterIssuer(c) => metadata_name(c),
            SupportedResources::Namespace(n) => {
                NamespacedName::new(n.metadata.name.as_deref().unwrap_or_default(), "")
            }
            SupportedResources::PersistentVolumeClaim(p) => metadata_name(p),
            SupportedResources::IngressClass(c) => metadata_name(c),
            SupportedResources::StorageClass(c) => metadata_name(c),
        }
    }

    pub fn metadata_mut(&mut self) -> &mut ObjectMeta {
        match self {
            SupportedResources::Pod(x) => &mut x.metadata,
            SupportedResources::Deployment(x) => &mut x.metadata,
            SupportedResources::DaemonSet(x) => &mut x.metadata,
            SupportedResources::StatefulSet(x) => &mut x.metadata,
            SupportedResources::Ingress(x) => &mut x.metadata,
            SupportedResources::CronJob(x) => &mut x.metadata,
            SupportedResources::Secret(x) => &mut x.metadata,
            SupportedResources::ConfigMap(x) => &mut x.metadata,
            SupportedResources::Service(x) => &mut x.metadata,
            SupportedResources::ClusterIssuer(x) => &mut x.metadata,
            SupportedResources::Namespace(x) => &mut x.metadata,
            SupportedResources::PersistentVolumeClaim(x) => &mut x.metadata,
            SupportedResources::IngressClass(x) => &mut x.metadata,
            SupportedResources::StorageClass(x) => &mut x.metadata,
        }
    }

    pub async fn pre_remove_hook(
        &self,
        _node: &NodeState,
        _conns: &NodeClients,
    ) -> Result<(), Box<dyn Error>> {
        match self {
            SupportedResources::Pod(_pod) => {
                // Pod cleanup is performed by the node's delete handler, where the
                // DNS and IPVS state live.
                Ok(())
            }
            _ => Ok(()),
        }
    }

    // whether there's host network set
    pub fn host_network(&self) -> bool {
        match self {
            SupportedResources::Pod(p) => p
                .clone()
                .spec
                .unwrap_or_default()
                .host_network
                .unwrap_or_default(),
            SupportedResources::Deployment(d) => d
                .clone()
                .spec
                .unwrap_or_default()
                .template
                .spec
                .unwrap_or_default()
                .host_network
                .unwrap_or_default(),
            SupportedResources::DaemonSet(d) => d
                .clone()
                .spec
                .unwrap_or_default()
                .template
                .spec
                .unwrap_or_default()
                .host_network
                .unwrap_or_default(),
            SupportedResources::StatefulSet(d) => d
                .spec
                .as_ref()
                .and_then(|s| s.template.spec.as_ref())
                .and_then(|s| s.host_network)
                .unwrap_or_default(),
            SupportedResources::Ingress(_) => false,
            SupportedResources::CronJob(c) => c
                .clone()
                .spec
                .unwrap_or_default()
                .job_template
                .spec
                .unwrap_or_default()
                .template
                .spec
                .unwrap_or_default()
                .host_network
                .unwrap_or_default(),
            SupportedResources::Secret(_) => false,
            SupportedResources::ConfigMap(_) => false,
            SupportedResources::Service(_) => false,
            SupportedResources::ClusterIssuer(_) => false,
            SupportedResources::Namespace(_) => false,
            SupportedResources::PersistentVolumeClaim(_) => false,
            SupportedResources::IngressClass(_) => false,
            SupportedResources::StorageClass(_) => false,
        }
    }
    /// Rewrites every Secret reference in `spec` from `<name>` to `<name>.<ns>`, the name
    /// skate stores the Secret under on each node, so that a pod can only reach Secrets of
    /// its own namespace. Covers env `secretKeyRef` and `envFrom` `secretRef` in containers
    /// and initContainers, and `secret` volumes. Skatelet's admission rejects any reference
    /// that isn't of this form.
    ///
    /// Not idempotent: `fixup` runs exactly once per resource, in `skate apply`.
    fn fixup_pod_spec(spec: &mut PodSpec, ns: &str) {
        let qualify = |name: &mut String| *name = format!("{}.{}", name, ns);

        let containers = spec
            .containers
            .iter_mut()
            .chain(spec.init_containers.iter_mut().flatten());
        for container in containers {
            for e in container.env.iter_mut().flatten() {
                if let Some(key_ref) = e
                    .value_from
                    .as_mut()
                    .and_then(|v| v.secret_key_ref.as_mut())
                {
                    qualify(&mut key_ref.name);
                }
            }
            for e in container.env_from.iter_mut().flatten() {
                if let Some(secret_ref) = e.secret_ref.as_mut() {
                    qualify(&mut secret_ref.name);
                }
            }
        }
        for volume in spec.volumes.iter_mut().flatten() {
            if let Some(name) = volume.secret.as_mut().and_then(|s| s.secret_name.as_mut()) {
                qualify(name);
            }
        }
    }

    fn fixup_pod_template(
        mut template: PodTemplateSpec,
        ns: &str,
    ) -> Result<PodTemplateSpec, Box<dyn Error>> {
        if let Some(spec) = template.spec.as_mut() {
            Self::fixup_pod_spec(spec, ns);
        }
        Ok(template)
    }

    fn fixup_metadata(
        meta: ObjectMeta,
        extra_labels: Option<HashMap<String, String>>,
    ) -> Result<ObjectMeta, Box<dyn Error>> {
        let mut meta = meta.clone();
        let ns = meta.namespace.clone().unwrap_or("default".to_string());
        let name = meta.name.clone().unwrap();

        // labels apply to both pods and containers
        let mut labels = meta.labels.unwrap_or_default();
        labels.insert(SkateLabels::Name.to_string(), name.clone());
        labels.insert(SkateLabels::Namespace.to_string(), ns.clone());

        if let Some(extra_labels) = extra_labels {
            labels.extend(extra_labels)
        };
        meta.labels = Some(labels);

        let mut annotations = meta.annotations.unwrap_or_default();
        annotations.insert("io.skate".to_string(), "true".to_string());
        meta.annotations = Some(annotations);

        Ok(meta)
    }

    // TODO - do we need this? scheduler does most of this
    pub fn fixup(self) -> Result<Self, Box<dyn Error>> {
        let mut resource = self.clone();
        let resource = match resource {
            SupportedResources::Secret(ref mut s) => {
                let original_name = s.metadata.name.clone().unwrap_or("".to_string());
                if original_name.is_empty() {
                    return Err(anyhow!("metadata.name is empty").into());
                }
                if s.metadata.namespace.is_none() {
                    return Err(anyhow!("metadata.namespace is empty").into());
                }

                s.metadata = Self::fixup_metadata(s.metadata.clone(), None)?;
                s.metadata.name = Some(format!(
                    "{}.{}",
                    original_name,
                    s.metadata.namespace.clone().unwrap()
                ));
                resource
            }
            SupportedResources::ConfigMap(ref mut c) => {
                if c.metadata.name.clone().unwrap_or_default().is_empty() {
                    return Err(anyhow!("metadata.name is empty").into());
                }
                if c.metadata.namespace.is_none() {
                    return Err(anyhow!("metadata.namespace is empty").into());
                }
                Self::check_configmap_data(c)?;
                c.metadata = Self::fixup_metadata(c.metadata.clone(), None)?;
                resource
            }
            SupportedResources::CronJob(ref mut c) => {
                let original_name = c.metadata.name.clone().unwrap_or("".to_string());
                if original_name.is_empty() {
                    return Err(anyhow!("metadata.name is empty").into());
                }
                if c.metadata.namespace.is_none() {
                    return Err(anyhow!("metadata.namespace is empty").into());
                }

                let extra_labels =
                    HashMap::from([(SkateLabels::Cronjob.to_string(), original_name)]);
                c.metadata = Self::fixup_metadata(c.metadata.clone(), None)?;
                c.spec = match c.spec.clone() {
                    Some(mut spec) => {
                        match spec.job_template.spec {
                            Some(mut job_spec) => {
                                job_spec.template.metadata = {
                                    let mut meta =
                                        job_spec.template.metadata.clone().unwrap_or_default();
                                    // forward the namespace
                                    meta.namespace = c.metadata.namespace.clone();
                                    // if no name is set, set it to the cronjob name
                                    if meta.name.is_none() {
                                        meta.name = Some(c.metadata.name.clone().unwrap());
                                    }
                                    let meta = Self::fixup_metadata(meta, Some(extra_labels))?;
                                    Some(meta)
                                };

                                job_spec.template = Self::fixup_pod_template(
                                    job_spec.template.clone(),
                                    c.metadata.namespace.as_ref().unwrap(),
                                )?;
                                spec.job_template.spec = Some(job_spec);
                                Some(spec)
                            }
                            None => None,
                        }
                    }
                    None => None,
                };
                resource
            }
            SupportedResources::Ingress(ref mut i) => {
                if i.metadata.name.is_none() {
                    return Err(anyhow!("metadata.name is empty").into());
                }
                if i.metadata.namespace.is_none() {
                    return Err(anyhow!("metadata.namespace is empty").into());
                }

                let extra_labels = HashMap::from([]);

                i.metadata = Self::fixup_metadata(i.metadata.clone(), Some(extra_labels))?;
                resource
            }
            SupportedResources::Pod(ref mut p) => {
                if p.metadata.name.is_none() {
                    return Err(anyhow!("metadata.name is empty").into());
                }
                if p.metadata.namespace.is_none() {
                    return Err(anyhow!("metadata.namespace is empty").into());
                }
                p.metadata = Self::fixup_metadata(p.metadata.clone(), None)?;
                // set name to be name.namespace
                p.metadata.name = Some(format!("{}", metadata_name(p)));
                let ns = metadata_name(p).namespace;
                if let Some(spec) = p.spec.as_mut() {
                    Self::fixup_pod_spec(spec, &ns);
                }
                resource
            }
            SupportedResources::Deployment(ref mut d) => {
                let original_name = d.metadata.name.clone().unwrap_or("".to_string());
                if original_name.is_empty() {
                    return Err(anyhow!("metadata.name is empty").into());
                }
                if d.metadata.namespace.is_none() {
                    return Err(anyhow!("metadata.namespace is empty").into());
                }

                let extra_labels =
                    HashMap::from([(SkateLabels::Deployment.to_string(), original_name.clone())]);
                d.metadata = Self::fixup_metadata(d.metadata.clone(), Some(extra_labels.clone()))?;

                d.spec = match d.spec.clone() {
                    Some(mut spec) => {
                        spec.template.metadata = {
                            let mut meta = spec.template.metadata.clone().unwrap_or_default();
                            // forward the namespace
                            meta.namespace = d.metadata.namespace.clone();
                            if meta.name.clone().unwrap_or_default().is_empty() {
                                meta.name = Some(original_name.clone());
                            }
                            let meta = Self::fixup_metadata(meta, Some(extra_labels))?;
                            Some(meta)
                        };

                        spec.template = Self::fixup_pod_template(
                            spec.template.clone(),
                            d.metadata.namespace.as_ref().unwrap(),
                        )?;
                        Some(spec)
                    }
                    None => None,
                };
                resource
            }
            SupportedResources::DaemonSet(ref mut ds) => {
                let original_name = ds.metadata.name.clone().unwrap_or("".to_string());
                if original_name.is_empty() {
                    return Err(anyhow!("metadata.name is empty").into());
                }
                if ds.metadata.namespace.is_none() {
                    return Err(anyhow!("metadata.namespace is empty").into());
                }

                let extra_labels =
                    HashMap::from([(SkateLabels::Daemonset.to_string(), original_name.clone())]);
                ds.metadata = Self::fixup_metadata(ds.metadata.clone(), None)?;
                ds.spec = match ds.spec.clone() {
                    Some(mut spec) => {
                        spec.template.metadata = {
                            let mut meta = spec.template.metadata.clone().unwrap_or_default();
                            // forward the namespace
                            meta.namespace = ds.metadata.namespace.clone();
                            if meta.name.clone().unwrap_or_default().is_empty() {
                                meta.name = Some(original_name.clone());
                            }
                            let meta = Self::fixup_metadata(meta, Some(extra_labels))?;
                            Some(meta)
                        };

                        spec.template = Self::fixup_pod_template(
                            spec.template.clone(),
                            ds.metadata.namespace.as_ref().unwrap(),
                        )?;
                        Some(spec)
                    }
                    None => None,
                };
                resource
            }
            SupportedResources::StatefulSet(ref mut sts) => {
                let original_name = sts.metadata.name.clone().unwrap_or("".to_string());
                if original_name.is_empty() {
                    return Err(anyhow!("metadata.name is empty").into());
                }
                if sts.metadata.namespace.is_none() {
                    return Err(anyhow!("metadata.namespace is empty").into());
                }
                for warning in Self::check_statefulset(sts)? {
                    eprintln!("WARNING: {}", warning);
                }

                let extra_labels =
                    HashMap::from([(SkateLabels::Statefulset.to_string(), original_name.clone())]);
                sts.metadata =
                    Self::fixup_metadata(sts.metadata.clone(), Some(extra_labels.clone()))?;
                if let Some(spec) = sts.spec.as_mut() {
                    let mut meta = spec.template.metadata.clone().unwrap_or_default();
                    // forward the namespace
                    meta.namespace = sts.metadata.namespace.clone();
                    if meta.name.clone().unwrap_or_default().is_empty() {
                        meta.name = Some(original_name.clone());
                    }
                    spec.template.metadata = Some(Self::fixup_metadata(meta, Some(extra_labels))?);
                    spec.template = Self::fixup_pod_template(
                        spec.template.clone(),
                        sts.metadata.namespace.as_ref().unwrap(),
                    )?;
                }
                resource
            }
            SupportedResources::Service(ref mut s) => {
                if s.metadata.name.is_none() {
                    return Err(anyhow!("metadata.name is empty").into());
                }
                if s.metadata.namespace.is_none() {
                    return Err(anyhow!("metadata.namespace is empty").into());
                }

                s.metadata = Self::fixup_metadata(s.metadata.clone(), None)?;
                resource
            }
            SupportedResources::ClusterIssuer(ref mut issuer) => {
                issuer.metadata = Self::fixup_metadata(issuer.metadata.clone(), None)?;
                resource
            }
            SupportedResources::Namespace(ref mut ns) => {
                crate::namespaces::validate(ns)?;
                resource
            }
            SupportedResources::PersistentVolumeClaim(ref mut pvc) => {
                if pvc.metadata.name.clone().unwrap_or_default().is_empty() {
                    return Err(anyhow!("metadata.name is empty").into());
                }
                if pvc.metadata.namespace.is_none() {
                    return Err(anyhow!("metadata.namespace is empty").into());
                }
                pvc.metadata = Self::fixup_metadata(pvc.metadata.clone(), None)?;
                resource
            }
            SupportedResources::IngressClass(ref mut class) => {
                crate::ingress_access::ranges(class)?;
                if class
                    .metadata
                    .name
                    .as_deref()
                    .unwrap_or_default()
                    .is_empty()
                {
                    return Err(anyhow!("metadata.name is empty").into());
                }
                class.metadata.namespace = Some("skate".into());
                class.metadata = Self::fixup_metadata(class.metadata.clone(), None)?;
                resource
            }
            SupportedResources::StorageClass(ref mut class) => {
                if class.metadata.name.clone().unwrap_or_default().is_empty() {
                    return Err(anyhow!("metadata.name is empty").into());
                }
                // cluster-scoped: kept with skate's own cluster config, so applying one
                // takes the admin path, like a ClusterIssuer
                class.metadata.namespace = Some(STORAGE_CLASS_NAMESPACE.to_string());
                class.metadata = Self::fixup_metadata(class.metadata.clone(), None)?;
                resource
            }
        };
        Ok(resource)
    }

    /// The replica count of a StatefulSet: 1 when unset, as in Kubernetes.
    pub fn statefulset_replicas(sts: &StatefulSet) -> i32 {
        sts.spec
            .as_ref()
            .and_then(|s| s.replicas)
            .unwrap_or(1)
            .max(0)
    }

    /// Rejects what skate can't run of a StatefulSet before fixup (design D9): an
    /// `ordinals.start` other than 0, an unknown pod management policy or update strategy,
    /// names too long for the pod hostnames, PVC names and labels skate derives from it,
    /// and a pod volume that has the same name as a claim template. Returns the warnings
    /// to print, for a PVC retention policy that skate doesn't follow.
    fn check_statefulset(sts: &StatefulSet) -> Result<Vec<String>, Box<dyn Error>> {
        let name = sts.metadata.name.clone().unwrap_or_default();
        let ns = sts.metadata.namespace.clone().unwrap_or_default();
        let me = format!("StatefulSet {}/{}", ns, name);
        let Some(spec) = sts.spec.as_ref() else {
            return Ok(vec![]);
        };
        if let Some(start) = spec.ordinals.as_ref().and_then(|o| o.start)
            && start != 0
        {
            return Err(anyhow!(
                "{}: spec.ordinals.start {} isn't supported, only 0",
                me,
                start
            )
            .into());
        }
        match spec.pod_management_policy.as_deref() {
            None | Some("OrderedReady") | Some("Parallel") => {}
            Some(other) => {
                return Err(anyhow!(
                    "{}: unknown spec.podManagementPolicy {:?}, expected OrderedReady or Parallel",
                    me,
                    other
                )
                .into());
            }
        }
        match spec
            .update_strategy
            .as_ref()
            .and_then(|u| u.type_.as_deref())
        {
            None | Some("RollingUpdate") | Some("OnDelete") => {}
            Some(other) => {
                return Err(anyhow!(
                    "{}: unknown spec.updateStrategy.type {:?}, expected RollingUpdate or OnDelete",
                    me,
                    other
                )
                .into());
            }
        }

        let last = (Self::statefulset_replicas(sts) - 1).max(0);
        let hostname = format!("{}-{}", name, last);
        crate::validation::dns1123_label("metadata.name", &hostname).map_err(|e| {
            anyhow!(
                "{}: pod hostname {:?} is too long or invalid: {}",
                me,
                hostname,
                e
            )
        })?;
        crate::validation::dns1123_subdomain(
            "metadata.name",
            &format!("sts-{}-{}.{}", name, last, ns),
        )
        .map_err(|e| anyhow!("{}: {}", me, e))?;

        let volumes: Vec<&str> = spec
            .template
            .spec
            .iter()
            .flat_map(|s| s.volumes.iter().flatten())
            .map(|v| v.name.as_str())
            .collect();
        for (i, template) in spec.volume_claim_templates.iter().flatten().enumerate() {
            let field = format!("spec.volumeClaimTemplates[{}].metadata.name", i);
            let claim = template.metadata.name.clone().unwrap_or_default();
            if claim.is_empty() {
                return Err(anyhow!("{}: {} is empty", me, field).into());
            }
            // the PVC name, and the name part of the pod's `pvc.skate.io/<claim>` label
            crate::validation::dns1123_label(&field, &format!("{}-{}-{}", claim, name, last))
                .map_err(|e| anyhow!("{}: PVC name too long or invalid: {}", me, e))?;
            if volumes.contains(&claim.as_str()) {
                return Err(anyhow!(
                    "{}: spec.template.spec.volumes has a volume {:?}, which is also the name of a volume claim template",
                    me,
                    claim
                )
                .into());
            }
        }

        let mut warnings = vec![];
        if let Some(policy) = spec.persistent_volume_claim_retention_policy.as_ref() {
            for (field, value) in [
                ("whenDeleted", &policy.when_deleted),
                ("whenScaled", &policy.when_scaled),
            ] {
                if value.as_deref() == Some("Delete") {
                    warnings.push(format!(
                        "{}: spec.persistentVolumeClaimRetentionPolicy.{} Delete isn't supported, skate keeps the PVCs",
                        me, field
                    ));
                }
            }
        }
        Ok(warnings)
    }

    /// The most data a ConfigMap may hold, as in Kubernetes.
    pub const CONFIGMAP_MAX_BYTES: usize = 1024 * 1024;

    /// Rejects what skate can't hand to podman: `binaryData` (design D5) and data over
    /// [`Self::CONFIGMAP_MAX_BYTES`].
    fn check_configmap_data(c: &ConfigMap) -> Result<(), Box<dyn Error>> {
        // before fixup, so no skate labels yet
        let name = format!(
            "{}.{}",
            c.metadata.name.as_deref().unwrap_or_default(),
            c.metadata.namespace.as_deref().unwrap_or_default()
        );
        if c.binary_data.as_ref().is_some_and(|b| !b.is_empty()) {
            return Err(anyhow!(
                "ConfigMap {}: binaryData isn't supported, use data instead",
                name
            )
            .into());
        }
        let size: usize = c
            .data
            .iter()
            .flatten()
            .map(|(k, v)| k.len() + v.len())
            .sum();
        if size > Self::CONFIGMAP_MAX_BYTES {
            return Err(anyhow!(
                "ConfigMap {}: data is {} bytes, more than the {} byte limit",
                name,
                size,
                Self::CONFIGMAP_MAX_BYTES
            )
            .into());
        }
        Ok(())
    }

    /// Removes the `.<ns>` suffix `fixup` appends, only when the name ends with it, so an
    /// unqualified name (an old record) is left as is.
    fn unqualify(name: &mut String, ns: &str) {
        if let Some(stripped) = name.strip_suffix(&format!(".{}", ns)) {
            *name = stripped.to_string();
        }
    }

    /// Inverse of `fixup_pod_spec`.
    fn unfixup_pod_spec(spec: &mut PodSpec, ns: &str) {
        let containers = spec
            .containers
            .iter_mut()
            .chain(spec.init_containers.iter_mut().flatten());
        for container in containers {
            for e in container.env.iter_mut().flatten() {
                if let Some(key_ref) = e
                    .value_from
                    .as_mut()
                    .and_then(|v| v.secret_key_ref.as_mut())
                {
                    Self::unqualify(&mut key_ref.name, ns);
                }
            }
            for e in container.env_from.iter_mut().flatten() {
                if let Some(secret_ref) = e.secret_ref.as_mut() {
                    Self::unqualify(&mut secret_ref.name, ns);
                }
            }
        }
        for volume in spec.volumes.iter_mut().flatten() {
            // the scheduler binds a claim to its PVC's podman volume, `skate-<ns>_<claim>`
            if let Some(c) = volume.persistent_volume_claim.as_mut()
                && let Some((claim_ns, claim, _)) = crate::storage::parse_volume_name(&c.claim_name)
                && claim_ns == ns
            {
                c.claim_name = claim;
            }
            if let Some(name) = volume.secret.as_mut().and_then(|s| s.secret_name.as_mut()) {
                Self::unqualify(name, ns);
            }
        }
    }

    /// Inverse of `fixup_metadata` plus what the scheduler adds: drops every `skate.io/`
    /// label and annotation, the labels it puts on pods and templates (`pvc.skate.io/`,
    /// `nodeselector/`, `requests/`), the `io.skate` annotation and `generation`. Maps
    /// that end up empty become `None`.
    fn unfixup_metadata(mut meta: ObjectMeta) -> ObjectMeta {
        let is_skate = |k: &String| {
            [
                "skate.io/",
                "pvc.skate.io/",
                "nodeselector/",
                crate::spec::node_helpers::REQUESTS_LABEL_PREFIX,
            ]
            .iter()
            .any(|p| k.starts_with(p))
        };
        meta.labels = meta
            .labels
            .map(|l| l.into_iter().filter(|(k, _)| !is_skate(k)).collect())
            .filter(|l: &std::collections::BTreeMap<_, _>| !l.is_empty());
        meta.annotations = meta
            .annotations
            .map(|a| {
                a.into_iter()
                    .filter(|(k, _)| !is_skate(k) && k != "io.skate")
                    .collect()
            })
            .filter(|a: &std::collections::BTreeMap<_, _>| !a.is_empty());
        meta.generation = None;
        meta
    }

    /// Inverse of the pod template handling in `fixup`: unqualifies Secret refs, cleans the
    /// metadata, drops the forwarded namespace and the name fixup filled in (when it equals
    /// the workload's name). Metadata left empty becomes `None`; fixup treats both the same.
    fn unfixup_pod_template(
        mut template: PodTemplateSpec,
        ns: &str,
        workload_name: Option<&str>,
    ) -> PodTemplateSpec {
        if let Some(spec) = template.spec.as_mut() {
            Self::unfixup_pod_spec(spec, ns);
        }
        template.metadata = template
            .metadata
            .map(Self::unfixup_metadata)
            .and_then(|mut m| {
                m.namespace = None;
                if m.name.is_some() && m.name.as_deref() == workload_name {
                    m.name = None;
                }
                (m != ObjectMeta::default()).then_some(m)
            });
        template
    }

    /// Undoes only the `<name>.<ns>` names `fixup` gives Pods, Secrets and the Secret
    /// references in pod specs, leaving the rest of the record as stored, so `get -o yaml`
    /// output applies again.
    pub fn unqualify_names(self) -> Self {
        let mut resource = self;
        match resource {
            SupportedResources::Secret(ref mut s) => {
                let ns = s.metadata.namespace.clone().unwrap_or_default();
                if let Some(name) = s.metadata.name.as_mut() {
                    Self::unqualify(name, &ns);
                }
            }
            SupportedResources::Pod(ref mut p) => {
                let ns = p.metadata.namespace.clone().unwrap_or_default();
                if let Some(name) = p.metadata.name.as_mut() {
                    Self::unqualify(name, &ns);
                }
                if let Some(spec) = p.spec.as_mut() {
                    Self::unfixup_pod_spec(spec, &ns);
                }
            }
            SupportedResources::Deployment(ref mut d) => {
                let ns = d.metadata.namespace.clone().unwrap_or_default();
                if let Some(spec) = d.spec.as_mut().and_then(|s| s.template.spec.as_mut()) {
                    Self::unfixup_pod_spec(spec, &ns);
                }
            }
            SupportedResources::DaemonSet(ref mut ds) => {
                let ns = ds.metadata.namespace.clone().unwrap_or_default();
                if let Some(spec) = ds.spec.as_mut().and_then(|s| s.template.spec.as_mut()) {
                    Self::unfixup_pod_spec(spec, &ns);
                }
            }
            SupportedResources::StatefulSet(ref mut sts) => {
                let ns = sts.metadata.namespace.clone().unwrap_or_default();
                if let Some(spec) = sts.spec.as_mut().and_then(|s| s.template.spec.as_mut()) {
                    Self::unfixup_pod_spec(spec, &ns);
                }
            }
            SupportedResources::CronJob(ref mut c) => {
                let ns = c.metadata.namespace.clone().unwrap_or_default();
                if let Some(spec) = c
                    .spec
                    .as_mut()
                    .and_then(|s| s.job_template.spec.as_mut())
                    .and_then(|j| j.template.spec.as_mut())
                {
                    Self::unfixup_pod_spec(spec, &ns);
                }
            }
            _ => {}
        }
        resource
    }

    /// The manifest a stored record was applied as, fixed up again: what to replan the
    /// record from (reschedule, drain, a new node). Replanning the record as stored would
    /// hash what the scheduler added (a CronJob's bound claims and template hash) and
    /// recreate it every time. A Service keeps its cluster IP, so the replan keeps it.
    pub fn from_record(item: &ObjectListItem) -> Result<Self, Box<dyn Error>> {
        let stored = Self::try_from(item)?;
        let cluster_ip = match &stored {
            SupportedResources::Service(s) => s.spec.as_ref().and_then(|s| s.cluster_ip.clone()),
            _ => None,
        };
        let mut replanned = stored.unfixup().fixup()?;
        if let (SupportedResources::Service(s), Some(ip)) = (&mut replanned, cluster_ip) {
            s.spec.get_or_insert_with(Default::default).cluster_ip = Some(ip);
        }
        Ok(replanned)
    }

    /// Inverse of `fixup`: turns a stored resource back into the manifest the user applied,
    /// so it can be applied again. Also drops what the scheduler adds (`generation`, the
    /// `skate.io/hash` label, PVC `skate.io/*` annotations).
    pub fn unfixup(self) -> Self {
        let mut resource = self;
        match resource {
            SupportedResources::Secret(ref mut s) => {
                let ns = s.metadata.namespace.clone().unwrap_or_default();
                let original = s
                    .metadata
                    .labels
                    .as_ref()
                    .and_then(|l| l.get(&SkateLabels::Name.to_string()).cloned());
                match original {
                    Some(name) => s.metadata.name = Some(name),
                    None => {
                        if let Some(name) = s.metadata.name.as_mut() {
                            Self::unqualify(name, &ns);
                        }
                    }
                }
                s.metadata = Self::unfixup_metadata(s.metadata.clone());
            }
            SupportedResources::Pod(ref mut p) => {
                let ns = p.metadata.namespace.clone().unwrap_or_default();
                if let Some(name) = p.metadata.name.as_mut() {
                    Self::unqualify(name, &ns);
                }
                p.metadata = Self::unfixup_metadata(p.metadata.clone());
                if let Some(spec) = p.spec.as_mut() {
                    Self::unfixup_pod_spec(spec, &ns);
                }
            }
            SupportedResources::Deployment(ref mut d) => {
                let ns = d.metadata.namespace.clone().unwrap_or_default();
                d.metadata = Self::unfixup_metadata(d.metadata.clone());
                if let Some(spec) = d.spec.as_mut() {
                    spec.template = Self::unfixup_pod_template(
                        spec.template.clone(),
                        &ns,
                        d.metadata.name.as_deref(),
                    );
                }
            }
            SupportedResources::DaemonSet(ref mut ds) => {
                let ns = ds.metadata.namespace.clone().unwrap_or_default();
                ds.metadata = Self::unfixup_metadata(ds.metadata.clone());
                if let Some(spec) = ds.spec.as_mut() {
                    spec.template = Self::unfixup_pod_template(
                        spec.template.clone(),
                        &ns,
                        ds.metadata.name.as_deref(),
                    );
                }
            }
            SupportedResources::StatefulSet(ref mut sts) => {
                let ns = sts.metadata.namespace.clone().unwrap_or_default();
                sts.metadata = Self::unfixup_metadata(sts.metadata.clone());
                if let Some(spec) = sts.spec.as_mut() {
                    spec.template = Self::unfixup_pod_template(
                        spec.template.clone(),
                        &ns,
                        sts.metadata.name.as_deref(),
                    );
                }
            }
            SupportedResources::CronJob(ref mut c) => {
                let ns = c.metadata.namespace.clone().unwrap_or_default();
                c.metadata = Self::unfixup_metadata(c.metadata.clone());
                if let Some(job_spec) = c.spec.as_mut().and_then(|s| s.job_template.spec.as_mut()) {
                    job_spec.template = Self::unfixup_pod_template(
                        job_spec.template.clone(),
                        &ns,
                        c.metadata.name.as_deref(),
                    );
                }
            }
            SupportedResources::IngressClass(ref mut class) => {
                let key = crate::ingress_access::ANNOTATION;
                let ranges = class
                    .metadata
                    .annotations
                    .as_ref()
                    .and_then(|a| a.get(key))
                    .cloned();
                class.metadata = Self::unfixup_metadata(class.metadata.clone());
                class.metadata.namespace = None;
                if let Some(value) = ranges {
                    class
                        .metadata
                        .annotations
                        .get_or_insert_with(Default::default)
                        .insert(key.into(), value);
                }
            }
            SupportedResources::StorageClass(ref mut class) => {
                class.metadata = Self::unfixup_metadata(class.metadata.clone());
                class.metadata.namespace = None;
            }
            // ClusterIssuer keeps its namespace: the user has to set it to `skate`.
            SupportedResources::ClusterIssuer(ref mut issuer) => {
                issuer.metadata = Self::unfixup_metadata(issuer.metadata.clone());
            }
            SupportedResources::Ingress(ref mut i) => {
                i.metadata = Self::unfixup_metadata(i.metadata.clone());
            }
            SupportedResources::Service(ref mut s) => {
                s.metadata = Self::unfixup_metadata(s.metadata.clone());
                // the scheduler's, not the user's: a --neat export leaves it out
                if let Some(spec) = s.spec.as_mut() {
                    spec.cluster_ip = None;
                    spec.cluster_ips = None;
                }
            }
            SupportedResources::ConfigMap(ref mut c) => {
                c.metadata = Self::unfixup_metadata(c.metadata.clone());
            }
            SupportedResources::Namespace(ref mut n) => {
                n.metadata = Self::unfixup_metadata(n.metadata.clone());
            }
            SupportedResources::PersistentVolumeClaim(ref mut pvc) => {
                pvc.metadata = Self::unfixup_metadata(pvc.metadata.clone());
            }
        }
        resource
    }
}

impl SupportedResources {
    /// Order in which resources are scheduled within one apply: storage classes before
    /// the claims that use them, claims and secrets before the workloads that reference
    /// them, with Namespaces prepared before everything else.
    pub fn apply_rank(&self) -> u8 {
        match self {
            SupportedResources::IngressClass(_) => 5,
            SupportedResources::StorageClass(_) => 1,
            SupportedResources::PersistentVolumeClaim(_) => 2,
            SupportedResources::Secret(_) | SupportedResources::ConfigMap(_) => 3,
            SupportedResources::ClusterIssuer(_) => 4,
            SupportedResources::Service(_) => 6,
            SupportedResources::Pod(_)
            | SupportedResources::Deployment(_)
            | SupportedResources::DaemonSet(_)
            | SupportedResources::StatefulSet(_)
            | SupportedResources::CronJob(_) => 7,
            SupportedResources::Ingress(_) => 8,
            SupportedResources::Namespace(_) => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every Secret reference form skate rewrites, as a pod spec indented by `n` spaces.
    fn secret_refs_spec(n: usize) -> String {
        let spec = r#"containers:
- name: app
  image: busybox
  env:
  - name: PLAIN
    value: x
  - name: FROM_SECRET
    valueFrom:
      secretKeyRef: {name: db, key: password}
  envFrom:
  - secretRef: {name: app-env}
  - configMapRef: {name: config}
initContainers:
- name: init
  image: busybox
  env:
  - name: INIT_SECRET
    valueFrom:
      secretKeyRef: {name: init-db, key: password}
  envFrom:
  - secretRef: {name: init-env}
volumes:
- name: certs
  secret: {secretName: tls}
- name: scratch
  emptyDir: {}
"#;
        spec.lines()
            .map(|l| format!("{}{}\n", " ".repeat(n), l))
            .collect()
    }

    fn fixed_up(yaml: &str) -> SupportedResources {
        let v: Value = serde_yaml::from_str(yaml).unwrap();
        SupportedResources::try_from(&v).unwrap().fixup().unwrap()
    }

    fn assert_refs_qualified(spec: &PodSpec) {
        let c = &spec.containers[0];
        let env = c.env.as_ref().unwrap();
        assert_eq!(env[0].value.as_deref(), Some("x"));
        let key_ref = |e: &k8s_openapi::api::core::v1::EnvVar| {
            e.value_from
                .as_ref()
                .unwrap()
                .secret_key_ref
                .as_ref()
                .unwrap()
                .name
                .clone()
        };
        assert_eq!(key_ref(&env[1]), "db.web");
        let env_from = c.env_from.as_ref().unwrap();
        assert_eq!(env_from[0].secret_ref.as_ref().unwrap().name, "app-env.web");
        // configmaps aren't rewritten
        assert_eq!(env_from[1].config_map_ref.as_ref().unwrap().name, "config");

        let init = &spec.init_containers.as_ref().unwrap()[0];
        assert_eq!(key_ref(&init.env.as_ref().unwrap()[0]), "init-db.web");
        assert_eq!(
            init.env_from.as_ref().unwrap()[0]
                .secret_ref
                .as_ref()
                .unwrap()
                .name,
            "init-env.web"
        );

        let volumes = spec.volumes.as_ref().unwrap();
        assert_eq!(
            volumes[0].secret.as_ref().unwrap().secret_name.as_deref(),
            Some("tls.web")
        );
        assert!(volumes[1].secret.is_none());
    }

    #[test]
    fn parses_and_fixes_up_a_pvc() {
        let r = fixed_up(
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {name: db-data, namespace: web}\nspec:\n  accessModes: [ReadWriteOnce]\n  resources: {requests: {storage: 1Gi}}\n",
        );
        let SupportedResources::PersistentVolumeClaim(p) = &r else {
            panic!("expected a pvc")
        };
        let labels = p.metadata.labels.clone().unwrap();
        assert_eq!(labels["skate.io/name"], "db-data");
        assert_eq!(labels["skate.io/namespace"], "web");
        assert_eq!(p.metadata.name.as_deref(), Some("db-data"));
        assert_eq!(crate::storage::pvc_size(p).as_deref(), Some("1Gi"));
        assert_eq!(r.to_string(), "PersistentVolumeClaim");
        let t: ResourceType = (&r).into();
        assert_eq!(t, ResourceType::PersistentVolumeClaim);
    }

    #[test]
    fn parses_and_fixes_up_a_storage_class() {
        let r = fixed_up(
            "apiVersion: storage.k8s.io/v1\nkind: StorageClass\nmetadata:\n  name: fast\n  annotations: {storageclass.kubernetes.io/is-default-class: \"true\"}\nprovisioner: skate.io/local\n",
        );
        let SupportedResources::StorageClass(c) = &r else {
            panic!("expected a storage class")
        };
        assert_eq!(
            c.metadata.namespace.as_deref(),
            Some(STORAGE_CLASS_NAMESPACE)
        );
        assert_eq!(c.metadata.labels.clone().unwrap()["skate.io/name"], "fast");
        assert_eq!(r.to_string(), "StorageClass");
        let t: ResourceType = (&r).into();
        assert_eq!(t, ResourceType::StorageClass);
    }

    #[test]
    fn fixup_qualifies_secret_refs_in_bare_pod() {
        let r = fixed_up(&format!(
            "apiVersion: v1\nkind: Pod\nmetadata: {{name: app, namespace: web}}\nspec:\n{}",
            secret_refs_spec(2)
        ));
        let SupportedResources::Pod(p) = r else {
            panic!("expected a pod")
        };
        assert_refs_qualified(p.spec.as_ref().unwrap());
    }

    #[test]
    fn fixup_qualifies_secret_refs_in_deployment_template() {
        let r = fixed_up(&format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {{name: app, namespace: web}}\nspec:\n  selector: {{}}\n  template:\n    spec:\n{}",
            secret_refs_spec(6)
        ));
        let SupportedResources::Deployment(d) = r else {
            panic!("expected a deployment")
        };
        assert_refs_qualified(d.spec.unwrap().template.spec.as_ref().unwrap());
    }

    #[test]
    fn fixup_qualifies_secret_refs_in_daemonset_template() {
        let r = fixed_up(&format!(
            "apiVersion: apps/v1\nkind: DaemonSet\nmetadata: {{name: app, namespace: web}}\nspec:\n  selector: {{}}\n  template:\n    metadata: {{}}\n    spec:\n{}",
            secret_refs_spec(6)
        ));
        let SupportedResources::DaemonSet(d) = r else {
            panic!("expected a daemonset")
        };
        assert_refs_qualified(d.spec.unwrap().template.spec.as_ref().unwrap());
    }

    #[test]
    fn fixup_accepts_daemonset_template_without_metadata() {
        // Regression: a DaemonSet whose pod template had no `metadata` panicked in fixup
        // (Deployments and Jobs already default it).
        let r = fixed_up(
            "apiVersion: apps/v1\nkind: DaemonSet\nmetadata: {name: app, namespace: web}\nspec:\n  selector: {}\n  template:\n    spec:\n      containers:\n      - name: app\n        image: busybox\n",
        );
        let SupportedResources::DaemonSet(d) = r else {
            panic!("expected a daemonset")
        };
        let meta = d.spec.unwrap().template.metadata.unwrap();
        assert_eq!(meta.name.as_deref(), Some("app"));
        assert_eq!(meta.namespace.as_deref(), Some("web"));
    }

    #[test]
    fn fixup_qualifies_secret_refs_in_cronjob_template() {
        let r = fixed_up(&format!(
            "apiVersion: batch/v1\nkind: CronJob\nmetadata: {{name: app, namespace: web}}\nspec:\n  schedule: \"* * * * *\"\n  jobTemplate:\n    spec:\n      template:\n        spec:\n{}",
            secret_refs_spec(10)
        ));
        let SupportedResources::CronJob(c) = r else {
            panic!("expected a cronjob")
        };
        let template = c.spec.unwrap().job_template.spec.unwrap().template;
        assert_refs_qualified(template.spec.as_ref().unwrap());
    }

    fn parsed(yaml: &str) -> SupportedResources {
        let v: Value = serde_yaml::from_str(yaml).unwrap();
        SupportedResources::try_from(&v).unwrap()
    }

    fn hash(r: &SupportedResources) -> String {
        use crate::util::calc_k8s_resource_hash as h;
        match r.clone() {
            SupportedResources::Pod(x) => h(x),
            SupportedResources::Deployment(x) => h(x),
            SupportedResources::DaemonSet(x) => h(x),
            SupportedResources::StatefulSet(x) => h(x),
            SupportedResources::Ingress(x) => h(x),
            SupportedResources::CronJob(x) => h(x),
            SupportedResources::Secret(x) => h(x),
            SupportedResources::ConfigMap(x) => h(x),
            SupportedResources::Service(x) => h(x),
            SupportedResources::ClusterIssuer(x) => h(x),
            SupportedResources::Namespace(x) => h(x),
            SupportedResources::PersistentVolumeClaim(x) => h(x),
            SupportedResources::IngressClass(x) => h(x),
            SupportedResources::StorageClass(x) => h(x),
        }
    }

    /// What the scheduler adds to a fixed-up resource before storing it.
    fn scheduled(mut r: SupportedResources) -> SupportedResources {
        let meta = SupportedResources::metadata_mut(&mut r);
        meta.generation = Some(3);
        meta.labels
            .get_or_insert_default()
            .insert(SkateLabels::Hash.to_string(), "abc123".to_string());
        r
    }

    /// `unfixup(fixup(x)) == x`, and re-applying the export of a stored record yields the
    /// same hash as the stored record, so apply sees no change.
    fn assert_round_trips(yaml: &str) {
        let x = parsed(yaml);
        let fixed = x.clone().fixup().unwrap();
        assert_eq!(fixed.clone().unfixup(), x);

        let stored = scheduled(fixed);
        let reapplied = stored.clone().unfixup().fixup().unwrap();
        assert_eq!(hash(&reapplied), hash(&stored));
    }

    /// A stored record with its names unqualified, as `get -o yaml` prints it, applies
    /// again with the same names, refs and hash.
    #[test]
    fn records_with_unqualified_names_apply_again_unchanged() {
        for yaml in [
            "apiVersion: v1\nkind: Secret\nmetadata: {name: db, namespace: web}\nstringData: {password: x}\n".to_string(),
            format!(
                "apiVersion: v1\nkind: Pod\nmetadata: {{name: tool, namespace: web}}\nspec:\n{}",
                secret_refs_spec(2)
            ),
            format!(
                "apiVersion: apps/v1\nkind: Deployment\nmetadata: {{name: api, namespace: web}}\nspec:\n  selector: {{}}\n  template:\n    spec:\n{}",
                secret_refs_spec(6)
            ),
            format!(
                "apiVersion: apps/v1\nkind: DaemonSet\nmetadata: {{name: agent, namespace: web}}\nspec:\n  selector: {{}}\n  template:\n    spec:\n{}",
                secret_refs_spec(6)
            ),
            format!(
                "apiVersion: batch/v1\nkind: CronJob\nmetadata: {{name: backup, namespace: web}}\nspec:\n  schedule: \"* * * * *\"\n  jobTemplate:\n    spec:\n      template:\n        spec:\n{}",
                secret_refs_spec(10)
            ),
        ] {
            let stored = scheduled(parsed(&yaml).fixup().unwrap());
            let printed = stored.clone().unqualify_names();
            assert_ne!(printed, stored, "{yaml}");
            assert_eq!(printed.clone().unqualify_names(), printed);
            let reapplied = printed.fixup().unwrap();
            assert_eq!(hash(&reapplied), hash(&stored), "{yaml}");
        }
    }

    #[test]
    fn unfixup_round_trips_a_deployment() {
        assert_round_trips(&format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: api\n  namespace: web\n  labels: {{app: api}}\n  annotations: {{example.com/x: y}}\nspec:\n  replicas: 2\n  selector: {{matchLabels: {{app: api}}}}\n  template:\n    metadata:\n      labels: {{app: api}}\n    spec:\n{}",
            secret_refs_spec(6)
        ));
        // template without metadata: fixup fills it in, unfixup takes it all back out
        assert_round_trips(&format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {{name: api, namespace: web}}\nspec:\n  selector: {{}}\n  template:\n    spec:\n{}",
            secret_refs_spec(6)
        ));
        // a template name other than the workload's survives
        assert_round_trips(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: api, namespace: web}\nspec:\n  selector: {}\n  template:\n    metadata: {name: other}\n    spec:\n      containers:\n      - {name: app, image: busybox}\n",
        );
    }

    #[test]
    fn unfixup_round_trips_a_daemonset() {
        assert_round_trips(&format!(
            "apiVersion: apps/v1\nkind: DaemonSet\nmetadata: {{name: agent, namespace: web}}\nspec:\n  selector: {{matchLabels: {{app: agent}}}}\n  template:\n    metadata:\n      labels: {{app: agent}}\n      annotations: {{example.com/x: y}}\n    spec:\n{}",
            secret_refs_spec(6)
        ));
        assert_round_trips(
            "apiVersion: apps/v1\nkind: DaemonSet\nmetadata: {name: agent, namespace: web}\nspec:\n  selector: {}\n  template:\n    spec:\n      containers:\n      - {name: app, image: busybox}\n",
        );
    }

    #[test]
    fn unfixup_round_trips_a_cronjob() {
        assert_round_trips(&format!(
            "apiVersion: batch/v1\nkind: CronJob\nmetadata: {{name: backup, namespace: web, labels: {{app: backup}}}}\nspec:\n  schedule: \"* * * * *\"\n  jobTemplate:\n    spec:\n      template:\n        spec:\n{}",
            secret_refs_spec(10)
        ));
    }

    #[test]
    fn unfixup_round_trips_a_secret() {
        assert_round_trips(
            "apiVersion: v1\nkind: Secret\nmetadata: {name: db, namespace: web, labels: {app: api}}\ntype: Opaque\nstringData: {password: hunter2}\n",
        );
        let SupportedResources::Secret(s) = fixed_up(
            "apiVersion: v1\nkind: Secret\nmetadata: {name: db, namespace: web}\ndata: {password: aHVudGVyMg==}\n",
        )
        .unfixup() else {
            panic!("expected a secret")
        };
        assert_eq!(s.metadata.name.as_deref(), Some("db"));
    }

    #[test]
    fn configmap_parses_and_round_trips() {
        let yaml = "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: app-config, namespace: web, labels: {app: api}}\ndata: {LOG_LEVEL: debug, app.conf: \"a=1\\n\"}\n";
        assert!(matches!(parsed(yaml), SupportedResources::ConfigMap(_)));
        assert_round_trips(yaml);
        // the name stays unqualified: refs resolve per namespace on the node (design D2)
        let SupportedResources::ConfigMap(c) = fixed_up(yaml) else {
            panic!("expected a configmap")
        };
        assert_eq!(c.metadata.name.as_deref(), Some("app-config"));
        assert_eq!(
            SupportedResources::ConfigMap(c).apply_rank(),
            parsed("apiVersion: v1\nkind: Secret\nmetadata: {name: s, namespace: web}\n")
                .apply_rank()
        );
    }

    #[test]
    fn configmap_fixup_errors() {
        let fixup = |yaml: &str| parsed(yaml).fixup().unwrap_err().to_string();
        assert!(
            fixup("apiVersion: v1\nkind: ConfigMap\nmetadata: {namespace: web}\n")
                .contains("metadata.name")
        );
        assert!(
            fixup("apiVersion: v1\nkind: ConfigMap\nmetadata: {name: c}\n")
                .contains("metadata.namespace")
        );
        assert!(
            fixup("apiVersion: v1\nkind: ConfigMap\nmetadata: {name: c, namespace: web}\nbinaryData: {k: aGk=}\n")
                .contains("binaryData")
        );
        let big = "x".repeat(SupportedResources::CONFIGMAP_MAX_BYTES);
        assert!(
            fixup(&format!(
                "apiVersion: v1\nkind: ConfigMap\nmetadata: {{name: c, namespace: web}}\ndata: {{k: {}}}\n",
                big
            ))
            .contains("byte limit")
        );
    }

    #[test]
    fn unfixup_round_trips_a_service() {
        assert_round_trips(
            "apiVersion: v1\nkind: Service\nmetadata: {name: api, namespace: web, annotations: {example.com/x: y}}\nspec:\n  selector: {app: api}\n  ports:\n  - {port: 80, targetPort: 8080}\n",
        );
    }

    #[test]
    fn unfixup_drops_a_stored_services_cluster_ip() {
        let yaml = "apiVersion: v1\nkind: Service\nmetadata: {name: api, namespace: web}\nspec:\n  selector: {app: api}\n  ports:\n  - {port: 80}\n";
        let mut stored = parsed(yaml).fixup().unwrap();
        let SupportedResources::Service(ref mut svc) = stored else {
            unreachable!()
        };
        svc.spec.as_mut().unwrap().cluster_ip = Some("10.30.0.7".into());
        let exported =
            crate::api::manifest::try_export_manifest(&serde_yaml::to_value(&stored).unwrap())
                .unwrap();
        assert!(exported["spec"].get("clusterIP").is_none(), "{exported:?}");
        assert_eq!(
            parsed(&serde_yaml::to_string(&exported).unwrap()),
            parsed(yaml)
        );
    }

    #[test]
    fn from_record_keeps_a_services_cluster_ip() {
        let yaml = "apiVersion: v1\nkind: Service\nmetadata: {name: api, namespace: web}\nspec:\n  clusterIP: 10.30.0.7\n  selector: {app: api}\n  ports:\n  - {port: 80}\n";
        let item = crate::test_helpers::objects::stored_record(yaml, |_| {});
        let SupportedResources::Service(svc) = SupportedResources::from_record(&item).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(svc.spec.unwrap().cluster_ip.as_deref(), Some("10.30.0.7"));
        let exported =
            crate::api::manifest::try_export_manifest(item.manifest.as_ref().unwrap()).unwrap();
        assert!(exported["spec"].get("clusterIP").is_none(), "{exported:?}");
    }

    #[test]
    fn neat_export_keeps_a_node_port() {
        // the scheduler gave the node port: a re-apply of the export keeps it
        let yaml = "apiVersion: v1\nkind: Service\nmetadata: {name: pg, namespace: data}\nspec:\n  type: NodePort\n  selector: {app: pg}\n  ports:\n  - {port: 5432, nodePort: 30002}\n";
        let mut stored = parsed(yaml).fixup().unwrap();
        let SupportedResources::Service(ref mut svc) = stored else {
            unreachable!()
        };
        svc.spec.as_mut().unwrap().cluster_ip = Some("10.30.0.7".into());
        let exported =
            crate::api::manifest::try_export_manifest(&serde_yaml::to_value(&stored).unwrap())
                .unwrap();
        assert!(exported["spec"].get("clusterIP").is_none(), "{exported:?}");
        assert_eq!(exported["spec"]["type"], "NodePort", "{exported:?}");
        assert_eq!(
            exported["spec"]["ports"][0]["nodePort"], 30002,
            "{exported:?}"
        );
        assert_eq!(
            parsed(&serde_yaml::to_string(&exported).unwrap()),
            parsed(yaml)
        );
    }

    #[test]
    fn unfixup_round_trips_an_ingress() {
        assert_round_trips(
            "apiVersion: networking.k8s.io/v1\nkind: Ingress\nmetadata: {name: api, namespace: web}\nspec:\n  rules:\n  - host: example.com\n    http:\n      paths:\n      - path: /\n        pathType: Prefix\n        backend: {service: {name: api, port: {number: 80}}}\n",
        );
    }

    #[test]
    fn unfixup_round_trips_a_pvc() {
        let yaml = "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {name: db-data, namespace: web}\nspec:\n  accessModes: [ReadWriteOnce]\n  storageClassName: fast\n  resources: {requests: {storage: 1Gi}}\n";
        let x = parsed(yaml);
        assert_eq!(x.clone().fixup().unwrap().unfixup(), x);

        // The scheduler also annotates a stored PVC with its placement (home node, uid
        // base). Those are skate's bookkeeping, not the user's, so unfixup drops them and
        // re-applying hashes equal only once the scheduler has added them back.
        let placement = |mut r: SupportedResources| {
            let a = SupportedResources::metadata_mut(&mut r)
                .annotations
                .get_or_insert_default();
            a.insert("skate.io/home-node".into(), "node-1".into());
            a.insert("skate.io/uid-base".into(), "100000".into());
            r
        };
        let stored = placement(scheduled(x.clone().fixup().unwrap()));
        assert_eq!(stored.clone().unfixup(), x);
        let reapplied = placement(stored.clone().unfixup().fixup().unwrap());
        assert_eq!(hash(&reapplied), hash(&stored));
    }

    #[test]
    fn unfixup_round_trips_a_storage_class() {
        // fixup forces the namespace to `skate`; the user's manifest has none
        assert_round_trips(
            "apiVersion: storage.k8s.io/v1\nkind: StorageClass\nmetadata:\n  name: fast\n  annotations: {storageclass.kubernetes.io/is-default-class: \"true\"}\nprovisioner: skate.io/local\n",
        );
    }

    #[test]
    fn unfixup_round_trips_a_cluster_issuer() {
        assert_round_trips(
            "apiVersion: cert-manager.io/v1\nkind: ClusterIssuer\nmetadata: {name: letsencrypt, namespace: skate}\nspec:\n  acme: {email: ops@example.com, server: https://acme.example.com/directory}\n",
        );
        let SupportedResources::ClusterIssuer(c) = fixed_up(
            "apiVersion: cert-manager.io/v1\nkind: ClusterIssuer\nmetadata: {name: letsencrypt, namespace: skate}\nspec:\n  acme: {email: ops@example.com, server: https://acme.example.com/directory}\n",
        )
        .unfixup() else {
            panic!("expected a cluster issuer")
        };
        assert_eq!(c.metadata.namespace.as_deref(), Some("skate"));
    }

    #[test]
    fn unfixup_round_trips_a_pod() {
        assert_round_trips(&format!(
            "apiVersion: v1\nkind: Pod\nmetadata: {{name: app, namespace: web}}\nspec:\n{}",
            secret_refs_spec(2)
        ));
    }

    #[test]
    fn unfixup_keeps_unqualified_refs_and_user_metadata() {
        // An old record whose refs were never qualified, carrying user labels/annotations
        // alongside skate's.
        let stored = parsed(&format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: api\n  namespace: web\n  generation: 4\n  labels: {{app: api, skate.io/name: api, skate.io/hash: abc}}\n  annotations: {{example.com/x: y, io.skate: \"true\"}}\nspec:\n  selector: {{}}\n  template:\n    metadata:\n      name: api\n      namespace: web\n      labels: {{app: api, skate.io/deployment: api}}\n      annotations: {{example.com/x: y}}\n    spec:\n{}",
            secret_refs_spec(6)
        ));
        let want = parsed(&format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: api\n  namespace: web\n  labels: {{app: api}}\n  annotations: {{example.com/x: y}}\nspec:\n  selector: {{}}\n  template:\n    metadata:\n      labels: {{app: api}}\n      annotations: {{example.com/x: y}}\n    spec:\n{}",
            secret_refs_spec(6)
        ));
        assert_eq!(stored.unfixup(), want);

        // a ref that merely looks qualified for another namespace is left alone
        let SupportedResources::Pod(p) = parsed(
            "apiVersion: v1\nkind: Pod\nmetadata: {name: app.web, namespace: web}\nspec:\n  volumes:\n  - name: certs\n    secret: {secretName: tls.other}\n  containers:\n  - {name: app, image: busybox}\n",
        )
        .unfixup() else {
            panic!("expected a pod")
        };
        assert_eq!(p.metadata.name.as_deref(), Some("app"));
        assert_eq!(
            p.spec.unwrap().volumes.unwrap()[0]
                .secret
                .as_ref()
                .unwrap()
                .secret_name
                .as_deref(),
            Some("tls.other")
        );
    }

    // ---- StatefulSets (openspec change `statefulsets`, design D9) ----

    fn sts(replicas: u32, extra: &str) -> SupportedResources {
        parsed(&crate::test_helpers::objects::statefulset_yaml(
            "db", "web", replicas, extra,
        ))
    }

    fn sts_err(r: SupportedResources) -> String {
        r.fixup().unwrap_err().to_string()
    }

    #[test]
    fn statefulset_parses_and_fixes_up_like_a_workload() {
        let r = sts(3, "");
        assert_eq!(r.to_string(), "StatefulSet");
        assert_eq!(r.apply_rank(), 7);
        let ty: ResourceType = (&r).into();
        assert_eq!(ty, ResourceType::StatefulSet);
        let SupportedResources::StatefulSet(s) = r.fixup().unwrap() else {
            unreachable!()
        };
        let labels = s.metadata.labels.unwrap();
        assert_eq!(labels["skate.io/statefulset"], "db");
        assert_eq!(labels["skate.io/namespace"], "web");
        let template = s.spec.unwrap().template.metadata.unwrap();
        assert_eq!(template.namespace.as_deref(), Some("web"));
        assert_eq!(template.labels.unwrap()["skate.io/statefulset"], "db");
    }

    #[test]
    fn statefulset_replicas_default_to_one() {
        let SupportedResources::StatefulSet(s) = parsed(
            "apiVersion: apps/v1\nkind: StatefulSet\nmetadata: {name: db, namespace: web}\nspec:\n  selector: {}\n  template: {}\n",
        ) else {
            unreachable!()
        };
        assert_eq!(SupportedResources::statefulset_replicas(&s), 1);
    }

    #[test]
    fn statefulset_rejects_what_skate_cannot_run() {
        for (extra, field) in [
            ("  ordinals: {start: 1}\n", "spec.ordinals.start"),
            ("  podManagementPolicy: Burst\n", "spec.podManagementPolicy"),
            (
                "  updateStrategy: {type: Blue}\n",
                "spec.updateStrategy.type",
            ),
        ] {
            let err = sts_err(sts(2, extra));
            assert!(err.contains(field), "{extra}: {err}");
        }
        // accepted values
        for extra in [
            "  ordinals: {start: 0}\n",
            "  podManagementPolicy: Parallel\n",
            "  updateStrategy: {type: OnDelete}\n",
            "  serviceName: other\n",
        ] {
            assert!(sts(2, extra).fixup().is_ok(), "{extra}");
        }
    }

    #[test]
    fn statefulset_names_must_fit_hostnames_and_pvc_names() {
        let long = "a".repeat(62);
        let yaml = crate::test_helpers::objects::statefulset_yaml(&long, "web", 10, "");
        let err = sts_err(parsed(&yaml));
        assert!(err.contains("metadata.name"), "{err}");
        // the pod name `sts-<name>-<n>` is a DNS label too: 57 characters fit 9 replicas
        let yaml = crate::test_helpers::objects::statefulset_yaml(&"a".repeat(57), "web", 9, "");
        assert!(parsed(&yaml).fixup().is_ok());
        let yaml = crate::test_helpers::objects::statefulset_yaml(&"a".repeat(58), "web", 9, "");
        assert!(sts_err(parsed(&yaml)).contains("metadata.name"));

        let claims = format!(
            "  volumeClaimTemplates:\n  - metadata: {{name: {}}}\n    spec: {{accessModes: [ReadWriteOnce]}}\n",
            "d".repeat(59)
        );
        let err = sts_err(sts(2, &claims));
        assert!(
            err.contains("volumeClaimTemplates[0].metadata.name"),
            "{err}"
        );
    }

    #[test]
    fn statefulset_volume_must_not_shadow_a_claim_template() {
        let yaml = crate::test_helpers::objects::statefulset_yaml(
            "db",
            "web",
            1,
            "  volumeClaimTemplates:\n  - metadata: {name: data}\n    spec: {accessModes: [ReadWriteOnce]}\n",
        )
        .replace(
            "      containers:",
            "      volumes:\n      - {name: data, emptyDir: {}}\n      containers:",
        );
        let err = sts_err(parsed(&yaml));
        assert!(err.contains("volume claim template"), "{err}");
    }

    #[test]
    fn statefulset_retention_policy_delete_is_a_warning() {
        let SupportedResources::StatefulSet(s) = sts(
            1,
            "  persistentVolumeClaimRetentionPolicy: {whenDeleted: Delete, whenScaled: Retain}\n",
        ) else {
            unreachable!()
        };
        let warnings = SupportedResources::check_statefulset(&s).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("whenDeleted"), "{warnings:?}");
    }

    #[test]
    fn statefulset_round_trips_through_unfixup() {
        let r = sts(2, "");
        assert_eq!(
            r.clone().fixup().unwrap().unfixup(),
            r.fixup().unwrap().unfixup().fixup().unwrap().unfixup()
        );
    }
}
