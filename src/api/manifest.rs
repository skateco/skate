//! Manifests as the user applied them (openspec `get-all-applyable-yaml`, design D2), for
//! `skate get --neat` and the UI's detail pages.
use crate::supported_resources::SupportedResources;

/// The manifest `get -o yaml|json` prints for a stored record: the one the user applied,
/// without what `apply` added. If the record doesn't parse, it prints as stored, with a
/// warning on stderr.
pub(crate) fn export_manifest(manifest: &serde_yaml::Value) -> serde_yaml::Value {
    match try_export_manifest(manifest) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("warning: printing a stored manifest as is: {e}");
            manifest.clone()
        }
    }
}

/// The manifest as the user applied it, or why the stored record couldn't be turned back
/// into one.
pub(crate) fn try_export_manifest(
    manifest: &serde_yaml::Value,
) -> Result<serde_yaml::Value, String> {
    SupportedResources::try_from(manifest)
        .map_err(|e| e.to_string())
        .and_then(|r| to_manifest(&r.unfixup()).map_err(|e| e.to_string()))
}

/// A stored record as `get -o yaml|json` prints it without `--neat`: as stored, but with
/// Pod and Secret names and Secret references in the form the user wrote, so applying it
/// again doesn't qualify them twice. Anything that doesn't parse prints as is.
pub(crate) fn printable_record(record: &serde_yaml::Value) -> serde_yaml::Value {
    SupportedResources::try_from(record)
        .ok()
        .and_then(|r| to_manifest(&r.unqualify_names()).ok())
        .unwrap_or_else(|| record.clone())
}

pub(crate) fn to_manifest(r: &SupportedResources) -> Result<serde_yaml::Value, serde_yaml::Error> {
    match r {
        SupportedResources::Pod(x) => serde_yaml::to_value(x),
        SupportedResources::Deployment(x) => serde_yaml::to_value(x),
        SupportedResources::DaemonSet(x) => serde_yaml::to_value(x),
        SupportedResources::StatefulSet(x) => serde_yaml::to_value(x),
        SupportedResources::Ingress(x) => serde_yaml::to_value(x),
        SupportedResources::CronJob(x) => serde_yaml::to_value(x),
        SupportedResources::Secret(x) => serde_yaml::to_value(x),
        SupportedResources::ConfigMap(x) => serde_yaml::to_value(x),
        SupportedResources::Service(x) => serde_yaml::to_value(x),
        SupportedResources::ClusterIssuer(x) => serde_yaml::to_value(x),
        SupportedResources::Namespace(x) => serde_yaml::to_value(x),
        SupportedResources::PersistentVolumeClaim(x) => serde_yaml::to_value(x),
        SupportedResources::IngressClass(x) => serde_yaml::to_value(x),
        SupportedResources::StorageClass(x) => serde_yaml::to_value(x),
    }
}
