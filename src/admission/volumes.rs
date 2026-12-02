// PVC volumes (openspec add-local-storage-class D5). `skate apply` rewrites a pod's
// `claimName` to its PVC's podman volume, `skate-<namespace>_<claim>[_<ordinal>]`, and
// podman resolves a claimName against every volume on the node. Only volumes of the
// pod's own namespace are admitted. A claimName without `_` can't be a skate volume (no
// Kubernetes name contains `_`) and is a bare volume, as before PVCs.

use crate::storage::parse_volume_name;
use k8s_openapi::api::core::v1::Pod;

/// Returns a message for every `persistentVolumeClaim.claimName` in `pod` that names
/// another namespace's volume, or isn't a well-formed skate volume name.
pub fn check(pod: &Pod, namespace: &str) -> Vec<String> {
    let Some(spec) = pod.spec.as_ref() else {
        return vec![];
    };
    spec.volumes
        .iter()
        .flatten()
        .enumerate()
        .filter_map(|(i, v)| {
            let name = &v.persistent_volume_claim.as_ref()?.claim_name;
            if !name.contains('_') {
                return None;
            }
            let reason = match parse_volume_name(name) {
                Some((ns, _, _)) if ns == namespace => return None,
                Some((ns, _, _)) => format!("refers to namespace {:?}", ns),
                None => "is not a skate volume name".to_string(),
            };
            Some(format!(
                "spec.volumes[{}].persistentVolumeClaim.claimName {:?} {}",
                i, name, reason
            ))
        })
        .collect()
}
