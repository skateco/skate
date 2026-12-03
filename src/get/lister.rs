use crate::get::GetObjectArgs;
use crate::object_list_item::ObjectListItem;
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::ClusterState;
use crate::supported_resources::SupportedResources;
use std::marker::PhantomData;
use tabled::Tabled;

pub(crate) trait NameFilters {
    fn id(&self) -> String {
        self.name()
    }
    fn name(&self) -> String;
    fn namespace(&self) -> String;

    fn matches_ns_name(&self, name: &str, ns: &str) -> bool {
        let ns = match ns.is_empty() {
            true => "",
            false => ns,
        };

        if !ns.is_empty() && self.namespace() != ns {
            return false;
        }

        if !name.is_empty() && (self.id() != name && self.name() != name) {
            return false;
        }

        if ns.is_empty() && name.is_empty() && self.namespace() == "skate" {
            return false;
        }
        true
    }
}

impl NameFilters for &ObjectListItem {
    fn id(&self) -> String {
        self.name.to_string()
    }
    fn name(&self) -> String {
        self.name.name.clone()
    }

    fn namespace(&self) -> String {
        self.name.namespace.clone()
    }
}

pub(crate) trait Lister<T> {
    fn list(
        &self,
        resource_type: ResourceType,
        filters: &GetObjectArgs,
        state: &ClusterState,
    ) -> Vec<T>
    where
        T: Tabled + NameFilters;
}

pub struct ResourceLister<T: Tabled + NameFilters + From<ObjectListItem>> {
    inner: PhantomData<T>,
}

impl<T: Tabled + NameFilters + From<ObjectListItem>> ResourceLister<T> {
    pub fn new() -> Self {
        ResourceLister { inner: PhantomData }
    }
}
impl<T: Tabled + NameFilters + From<ObjectListItem>> Lister<T> for ResourceLister<T> {
    fn list(
        &self,
        resource_type: ResourceType,
        filters: &GetObjectArgs,
        state: &ClusterState,
    ) -> Vec<T> {
        let ns = filters.namespace.clone().unwrap_or_default();
        let id = filters.id.clone().unwrap_or("".to_string());

        let resources = state
            .catalogue(None, &[resource_type.clone()], Some(&ns), Some(&id))
            .into_iter()
            .map(|r| r.object.clone().into())
            .collect();

        resources
    }
}

/// The manifest `get -o yaml|json` prints for a stored record: the one the user applied,
/// without what `apply` added (openspec `get-all-applyable-yaml`, design D2). If the record
/// doesn't parse, it prints as stored, with a warning on stderr.
pub(crate) fn export_manifest(manifest: &serde_yaml::Value) -> serde_yaml::Value {
    let exported = SupportedResources::try_from(manifest)
        .and_then(|r| to_manifest(&r.unfixup()).map_err(Into::into));
    match exported {
        Ok(v) => v,
        Err(e) => {
            eprintln!("warning: printing a stored manifest as is: {e}");
            manifest.clone()
        }
    }
}

pub(crate) fn to_manifest(r: &SupportedResources) -> Result<serde_yaml::Value, serde_yaml::Error> {
    match r {
        SupportedResources::Pod(x) => serde_yaml::to_value(x),
        SupportedResources::Deployment(x) => serde_yaml::to_value(x),
        SupportedResources::DaemonSet(x) => serde_yaml::to_value(x),
        SupportedResources::Ingress(x) => serde_yaml::to_value(x),
        SupportedResources::CronJob(x) => serde_yaml::to_value(x),
        SupportedResources::Secret(x) => serde_yaml::to_value(x),
        SupportedResources::ConfigMap(x) => serde_yaml::to_value(x),
        SupportedResources::Service(x) => serde_yaml::to_value(x),
        SupportedResources::ClusterIssuer(x) => serde_yaml::to_value(x),
        SupportedResources::Namespace(x) => serde_yaml::to_value(x),
        SupportedResources::PersistentVolumeClaim(x) => serde_yaml::to_value(x),
        SupportedResources::StorageClass(x) => serde_yaml::to_value(x),
    }
}
