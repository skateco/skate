//! Finds the manifest a running Pod came from, for `skate get pods -o yaml|json`
//! (openspec `export-pod-spec-yaml`).
//!
//! A standalone Pod resolves to its stored Pod record; a Pod with a workload label to that
//! workload's stored Pod template. Either is used only while current: the record's hash
//! equals the Pod's `skate.io/hash`, or the workload's `skate.io/template-hash` annotation
//! equals the Pod's label of the same name.

use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::system::podman::PodmanPodInfo;
use crate::state::state::ClusterState;
use crate::supported_resources::SupportedResources;
use crate::util::SkateLabels;
use k8s_openapi::api::core::v1::{Pod, PodTemplateSpec};
use serde_json::{Map, Value};

/// The workload kinds a Pod can be generated from, with their label.
const OWNERS: [(SkateLabels, ResourceType); 4] = [
    (SkateLabels::Deployment, ResourceType::Deployment),
    (SkateLabels::Statefulset, ResourceType::StatefulSet),
    (SkateLabels::Daemonset, ResourceType::DaemonSet),
    (SkateLabels::Cronjob, ResourceType::CronJob),
];

fn label(pod: &PodmanPodInfo, l: SkateLabels) -> Option<&String> {
    pod.labels.get(&l.to_string()).filter(|v| !v.is_empty())
}

/// The current source of `pod` in its stored form (as applied, after skate's fixup),
/// projected to a Pod named after the running one. `Err` says why there is none.
pub(crate) fn resolve_source(state: &ClusterState, pod: &PodmanPodInfo) -> Result<Pod, String> {
    let ns = pod.namespace();
    let name = pod.name();
    for (owner_label, resource_type) in OWNERS {
        if let Some(owner) = label(pod, owner_label) {
            let template = workload_template(state, pod, &resource_type, owner, &ns)?;
            return Ok(project(template.metadata, template.spec, &name, &ns));
        }
    }
    let stored = standalone_record(state, pod, &name, &ns)?;
    Ok(project(Some(stored.metadata), stored.spec, &name, &ns))
}

fn workload_template(
    state: &ClusterState,
    pod: &PodmanPodInfo,
    resource_type: &ResourceType,
    owner: &str,
    ns: &str,
) -> Result<PodTemplateSpec, String> {
    let kind = resource_type.to_string().to_lowercase();
    let items = state.catalogue(
        None,
        std::slice::from_ref(resource_type),
        Some(ns),
        Some(owner),
    );
    let item = items
        .iter()
        .find(|i| i.object.name.name == owner)
        .ok_or(format!("{kind} {owner}.{ns} is not stored"))?;
    let resource = SupportedResources::try_from(item.object).map_err(|e| e.to_string())?;
    let (meta, template) = match resource {
        SupportedResources::Deployment(d) => (d.metadata, d.spec.map(|s| s.template)),
        SupportedResources::DaemonSet(d) => (d.metadata, d.spec.map(|s| s.template)),
        SupportedResources::StatefulSet(s) => (s.metadata, s.spec.map(|s| s.template)),
        SupportedResources::CronJob(c) => (
            c.metadata,
            c.spec.and_then(|s| s.job_template.spec).map(|s| s.template),
        ),
        _ => (Default::default(), None),
    };
    let key = SkateLabels::TemplateHash.to_string();
    let stored_hash = meta.annotations.as_ref().and_then(|a| a.get(&key));
    let pod_hash = label(pod, SkateLabels::TemplateHash);
    match (stored_hash, pod_hash) {
        (Some(s), Some(p)) if s == p => {}
        (Some(_), Some(_)) => {
            return Err(format!(
                "it was created from an older template of {kind} {owner}.{ns}"
            ));
        }
        _ => {
            return Err(format!(
                "it can't be matched to the template of {kind} {owner}.{ns}: re-apply the {kind} with this skate version"
            ));
        }
    }
    template.ok_or(format!("{kind} {owner}.{ns} has no pod template"))
}

fn standalone_record(
    state: &ClusterState,
    pod: &PodmanPodInfo,
    name: &str,
    ns: &str,
) -> Result<Pod, String> {
    let hash = label(pod, SkateLabels::Hash).ok_or("it has no skate.io/hash label")?;
    // every node's copy, since records of a pod that moved may linger on its old node
    let record = state
        .nodes
        .iter()
        .filter_map(|n| n.host_info.as_ref()?.system_info.as_ref())
        .flat_map(|si| si.resources.iter())
        .find(|r| {
            r.resource_type == ResourceType::Pod
                && r.name.name == name
                && r.name.namespace == ns
                && &r.manifest_hash == hash
        })
        .ok_or("it has no stored manifest matching the running pod")?;
    match SupportedResources::try_from(record).map_err(|e| e.to_string())? {
        SupportedResources::Pod(p) => Ok(p),
        _ => Err("its stored record is not a pod".to_string()),
    }
}

fn project(
    meta: Option<k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta>,
    spec: Option<k8s_openapi::api::core::v1::PodSpec>,
    name: &str,
    ns: &str,
) -> Pod {
    let mut meta = meta.unwrap_or_default();
    // qualified like a stored pod, so unfixup treats both alike
    meta.name = Some(format!("{name}.{ns}"));
    meta.namespace = Some(ns.to_string());
    if let Some(labels) = meta.labels.as_mut() {
        labels.retain(|k, _| !k.starts_with("nodeselector/"));
    }
    meta.generation = None;
    Pod {
        metadata: meta,
        spec,
        status: None,
    }
}

/// The Pod as the user declared it, for `--neat`: the current source without skate's
/// additions, so `skate apply` accepts it.
pub(crate) fn neat_pod(state: &ClusterState, pod: &PodmanPodInfo) -> Result<Pod, String> {
    match SupportedResources::Pod(resolve_source(state, pod)?).unfixup() {
        SupportedResources::Pod(p) => Ok(p),
        _ => unreachable!(),
    }
}

/// The Pod as it runs: the runtime-observed spec, with whatever the runtime doesn't
/// report filled in from the current source. Runtime values win; containers are matched
/// by name, and a container on only one side is kept.
pub(crate) fn live_pod(state: &ClusterState, pod: &PodmanPodInfo) -> Pod {
    let live: Pod = pod.into();
    match resolve_source(state, pod) {
        Ok(source) => merge(live, &source),
        Err(_) => live,
    }
}

fn to_map<T: serde::Serialize>(v: &T) -> Map<String, Value> {
    match serde_json::to_value(v) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// Copies every field of `source` that `live` lacks.
fn fill(live: &mut Map<String, Value>, source: &Map<String, Value>) {
    for (k, v) in source {
        if live.get(k).is_none_or(Value::is_null) {
            live.insert(k.clone(), v.clone());
        }
    }
}

pub(crate) fn merge(live: Pod, source: &Pod) -> Pod {
    let mut out = to_map(&live);
    let source_map = to_map(source);

    for key in ["metadata", "spec"] {
        let src = source_map.get(key).and_then(Value::as_object).cloned();
        let Some(src) = src else { continue };
        let entry = out
            .entry(key.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        let Some(dst) = entry.as_object_mut() else {
            continue;
        };
        if key == "spec" {
            merge_containers(dst, &src);
        }
        fill(dst, &src);
    }

    serde_json::from_value(Value::Object(out)).unwrap_or(live)
}

fn merge_containers(live_spec: &mut Map<String, Value>, source_spec: &Map<String, Value>) {
    let source: Vec<Map<String, Value>> = source_spec
        .get("containers")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|c| c.as_object().cloned()).collect())
        .unwrap_or_default();
    let mut live: Vec<Map<String, Value>> = live_spec
        .get("containers")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|c| c.as_object().cloned()).collect())
        .unwrap_or_default();
    let name = |c: &Map<String, Value>| c.get("name").cloned();

    for c in live.iter_mut() {
        if let Some(src) = source.iter().find(|s| name(s) == name(c)) {
            fill(c, src);
        }
    }
    for src in &source {
        if !live.iter().any(|c| name(c) == name(src)) {
            live.push(src.clone());
        }
    }
    live_spec.insert(
        "containers".to_string(),
        Value::Array(live.into_iter().map(Value::Object).collect()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object_list_item::ObjectListItem;
    use crate::skatelet::system::podman::{
        ContainerRuntimeSpec, PodmanContainerInfo, PodmanPodStatus,
    };
    use crate::test_helpers::objects::node_state;
    use crate::util::{NamespacedName, hash_k8s_resource};
    use chrono::Local;
    use std::collections::BTreeMap;

    fn fixed(yaml: &str) -> SupportedResources {
        let v: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        SupportedResources::try_from(&v).unwrap().fixup().unwrap()
    }

    fn record(r: &SupportedResources) -> ObjectListItem {
        let manifest = crate::api::manifest::to_manifest(r).unwrap();
        let (meta, resource_type) = match r {
            SupportedResources::Pod(p) => (p.metadata.clone(), ResourceType::Pod),
            SupportedResources::Deployment(d) => (d.metadata.clone(), ResourceType::Deployment),
            SupportedResources::StatefulSet(s) => (s.metadata.clone(), ResourceType::StatefulSet),
            SupportedResources::CronJob(c) => (c.metadata.clone(), ResourceType::CronJob),
            _ => unreachable!(),
        };
        let labels = meta.labels.unwrap_or_default();
        ObjectListItem {
            resource_type,
            name: NamespacedName::new(&labels["skate.io/name"], &labels["skate.io/namespace"]),
            manifest_hash: labels.get("skate.io/hash").cloned().unwrap_or_default(),
            manifest: Some(manifest),
            generation: meta.generation.unwrap_or(1),
            updated_at: Local::now(),
            created_at: Local::now(),
        }
    }

    fn state_with(resources: Vec<ObjectListItem>) -> ClusterState {
        let mut node = node_state("node-1");
        node.host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources = resources;
        ClusterState {
            cluster_name: "test".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![node],
        }
    }

    fn running(
        podman_name: &str,
        labels: &[(&str, &str)],
        containers: Vec<(&str, Option<ContainerRuntimeSpec>)>,
    ) -> PodmanPodInfo {
        PodmanPodInfo {
            id: "id".to_string(),
            name: podman_name.to_string(),
            status: PodmanPodStatus::Running,
            created: Local::now(),
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<BTreeMap<_, _>>(),
            containers: Some(
                containers
                    .into_iter()
                    .map(|(name, runtime)| PodmanContainerInfo {
                        id: name.to_string(),
                        names: format!("{podman_name}-{name}"),
                        status: "running".to_string(),
                        restart_count: Some(0),
                        runtime,
                    })
                    .chain(std::iter::once(PodmanContainerInfo {
                        id: "infra".to_string(),
                        names: "0123abcd-infra".to_string(),
                        status: "running".to_string(),
                        restart_count: Some(0),
                        runtime: Some(ContainerRuntimeSpec {
                            infra: true,
                            ..Default::default()
                        }),
                    }))
                    .collect(),
            ),
        }
    }

    fn runtime(image: &str) -> Option<ContainerRuntimeSpec> {
        Some(ContainerRuntimeSpec {
            image: Some(image.to_string()),
            command: Some(vec!["/bin/sh".to_string(), "-c".to_string()]),
            args: Some(vec!["sleep 1".to_string()]),
            working_dir: Some("/app".to_string()),
            infra: false,
            health: None,
        })
    }

    const POD: &str = "apiVersion: v1\nkind: Pod\nmetadata:\n  name: app\n  namespace: web\n  labels: {team: a}\nspec:\n  restartPolicy: Always\n  containers:\n  - name: app\n    image: busybox\n    resources: {requests: {cpu: 100m}}\n    env:\n    - name: PASSWORD\n      valueFrom: {secretKeyRef: {name: db, key: password}}\n";

    /// A stored standalone pod and the matching running pod.
    fn standalone(runtime: Option<ContainerRuntimeSpec>) -> (ClusterState, PodmanPodInfo) {
        let mut r = fixed(POD);
        let SupportedResources::Pod(p) = &mut r else {
            unreachable!()
        };
        let hash = hash_k8s_resource(p);
        let state = state_with(vec![record(&r)]);
        let pod = running(
            "app.web",
            &[
                ("skate.io/name", "app"),
                ("skate.io/namespace", "web"),
                ("skate.io/hash", &hash),
                ("team", "a"),
            ],
            vec![("app", runtime)],
        );
        (state, pod)
    }

    fn container(pod: &Pod) -> k8s_openapi::api::core::v1::Container {
        let containers = &pod.spec.as_ref().unwrap().containers;
        assert_eq!(containers.len(), 1, "{containers:?}");
        containers[0].clone()
    }

    #[test]
    fn live_view_reports_runtime_fields_and_fills_the_rest_from_the_source() {
        let (state, pod) = standalone(runtime("docker.io/library/nginx:1"));
        let live = live_pod(&state, &pod);
        let c = container(&live);
        // runtime wins
        assert_eq!(c.image.as_deref(), Some("docker.io/library/nginx:1"));
        assert_eq!(c.command, Some(vec!["/bin/sh".into(), "-c".into()]));
        assert_eq!(c.args, Some(vec!["sleep 1".into()]));
        assert_eq!(c.working_dir.as_deref(), Some("/app"));
        // filled from the source
        assert!(c.resources.is_some());
        assert_eq!(
            live.spec.as_ref().unwrap().restart_policy.as_deref(),
            Some("Always")
        );
        // env only ever comes from the source, as references
        let env = c.env.unwrap();
        assert_eq!(env[0].name, "PASSWORD");
        assert!(env[0].value.is_none());
        assert!(env[0].value_from.is_some());
        // runtime metadata kept
        assert_eq!(live.metadata.uid.as_deref(), Some("id"));
        assert!(live.status.is_some());
    }

    #[test]
    fn live_view_without_a_source_is_runtime_only() {
        let (_, pod) = standalone(runtime("nginx"));
        let live = live_pod(&state_with(vec![]), &pod);
        let c = container(&live);
        assert_eq!(c.image.as_deref(), Some("nginx"));
        assert!(c.resources.is_none());
        assert!(c.env.is_none());
    }

    #[test]
    fn live_view_from_an_older_skatelet_comes_from_the_source() {
        let (state, pod) = standalone(None);
        let live = live_pod(&state, &pod);
        let c = container(&live);
        assert_eq!(c.name, "app");
        assert_eq!(c.image.as_deref(), Some("busybox"));
        assert!(c.resources.is_some());
    }

    #[test]
    fn neat_standalone_pod_is_the_applied_manifest() {
        let (state, pod) = standalone(runtime("nginx"));
        let neat = neat_pod(&state, &pod).unwrap();
        let expected: Pod = serde_yaml::from_str(POD).unwrap();
        assert_eq!(neat, expected);
    }

    #[test]
    fn stale_or_missing_standalone_record_is_unavailable() {
        let (state, mut pod) = standalone(runtime("nginx"));
        pod.labels
            .insert("skate.io/hash".to_string(), "other".to_string());
        assert!(neat_pod(&state, &pod).is_err());
        let (_, pod) = standalone(runtime("nginx"));
        assert!(neat_pod(&state_with(vec![]), &pod).is_err());
    }

    const DEPLOYMENT: &str = "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: api, namespace: web}\nspec:\n  replicas: 2\n  selector: {}\n  template:\n    metadata:\n      labels: {app: api}\n    spec:\n      containers:\n      - name: app\n        image: busybox\n        env:\n        - name: PASSWORD\n          valueFrom: {secretKeyRef: {name: db, key: password}}\n";

    fn deployment(template_hash: Option<&str>) -> ObjectListItem {
        let mut r = fixed(DEPLOYMENT);
        if let (SupportedResources::Deployment(d), Some(h)) = (&mut r, template_hash) {
            d.metadata
                .annotations
                .get_or_insert_with(Default::default)
                .insert("skate.io/template-hash".to_string(), h.to_string());
        }
        record(&r)
    }

    fn deployment_pod(template_hash: Option<&str>) -> PodmanPodInfo {
        let mut labels = vec![
            ("skate.io/name", "dpl-api-0"),
            ("skate.io/namespace", "web"),
            ("skate.io/deployment", "api"),
            ("skate.io/replica", "0"),
            ("app", "api"),
        ];
        if let Some(h) = template_hash {
            labels.push(("skate.io/template-hash", h));
        }
        running("dpl-api-0.web", &labels, vec![("app", runtime("busybox"))])
    }

    #[test]
    fn neat_statefulset_pod_is_its_template_as_a_pod() {
        let mut r = fixed(
            &crate::test_helpers::objects::statefulset_yaml("db", "web", 2, "").replace(
                "    spec:\n",
                "    metadata: {labels: {app: db}}\n    spec:\n",
            ),
        );
        if let SupportedResources::StatefulSet(s) = &mut r {
            s.metadata
                .annotations
                .get_or_insert_with(Default::default)
                .insert("skate.io/template-hash".to_string(), "t1".to_string());
        }
        let state = state_with(vec![record(&r)]);
        let pod = running(
            "sts-db-1.web",
            &[
                ("skate.io/name", "sts-db-1"),
                ("skate.io/namespace", "web"),
                ("skate.io/statefulset", "db"),
                ("skate.io/replica", "1"),
                ("skate.io/template-hash", "t1"),
                ("app", "db"),
            ],
            vec![("app", runtime("busybox"))],
        );
        let neat = neat_pod(&state, &pod).unwrap();
        assert_eq!(neat.metadata.name.as_deref(), Some("sts-db-1"));
        assert_eq!(
            neat.metadata.labels,
            Some(BTreeMap::from([("app".to_string(), "db".to_string())]))
        );
        // its source is the StatefulSet: a pod of another template has none
        let mut stale = pod.clone();
        stale
            .labels
            .insert("skate.io/template-hash".to_string(), "t0".to_string());
        let err = neat_pod(&state, &stale).unwrap_err();
        assert!(err.contains("statefulset db.web"), "{err}");
    }

    #[test]
    fn neat_workload_pod_is_its_template_as_a_pod() {
        let state = state_with(vec![deployment(Some("t1"))]);
        let neat = neat_pod(&state, &deployment_pod(Some("t1"))).unwrap();
        let yaml = serde_yaml::to_string(&neat).unwrap();
        assert!(!yaml.contains("skate.io"), "{yaml}");
        assert!(!yaml.contains("io.skate"), "{yaml}");
        assert_eq!(neat.metadata.name.as_deref(), Some("dpl-api-0"));
        assert_eq!(neat.metadata.namespace.as_deref(), Some("web"));
        assert_eq!(
            neat.metadata.labels,
            Some(BTreeMap::from([("app".to_string(), "api".to_string())]))
        );
        let c = container(&neat);
        // the Secret reference is unqualified again
        let secret = c.env.unwrap()[0]
            .value_from
            .clone()
            .unwrap()
            .secret_key_ref
            .unwrap();
        assert_eq!(secret.name, "db");
        assert!(neat.status.is_none());
    }

    #[test]
    fn workload_pod_from_an_older_or_unknown_template_is_unavailable() {
        let state = state_with(vec![deployment(Some("t2"))]);
        let err = neat_pod(&state, &deployment_pod(Some("t1"))).unwrap_err();
        assert!(err.contains("older template"), "{err}");
        assert!(neat_pod(&state, &deployment_pod(None)).is_err());
        let unstamped = state_with(vec![deployment(None)]);
        assert!(neat_pod(&unstamped, &deployment_pod(Some("t1"))).is_err());
        assert!(neat_pod(&state_with(vec![]), &deployment_pod(Some("t1"))).is_err());
        // the live view still works, from the runtime alone
        let live = live_pod(&state, &deployment_pod(Some("t1")));
        assert!(container(&live).env.is_none());
    }

    #[test]
    fn cronjob_pod_resolves_to_its_job_template() {
        let mut r = fixed(
            "apiVersion: batch/v1\nkind: CronJob\nmetadata: {name: backup, namespace: web}\nspec:\n  schedule: \"0 * * * *\"\n  jobTemplate:\n    spec:\n      template:\n        spec:\n          restartPolicy: Never\n          containers:\n          - {name: app, image: busybox}\n",
        );
        if let SupportedResources::CronJob(c) = &mut r {
            c.metadata
                .annotations
                .get_or_insert_with(Default::default)
                .insert("skate.io/template-hash".to_string(), "t".to_string());
        }
        let state = state_with(vec![record(&r)]);
        let pod = running(
            "backup.web",
            &[
                ("skate.io/name", "backup"),
                ("skate.io/namespace", "web"),
                ("skate.io/cronjob", "backup"),
                ("skate.io/template-hash", "t"),
            ],
            vec![("app", None)],
        );
        let neat = neat_pod(&state, &pod).unwrap();
        assert_eq!(neat.metadata.name.as_deref(), Some("backup"));
        assert_eq!(neat.spec.unwrap().restart_policy.as_deref(), Some("Never"));
    }
}
