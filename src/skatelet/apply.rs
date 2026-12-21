use clap::{Args, Subcommand};

use std::io;

use crate::controllers::clusterissuer::ClusterIssuerController;
use crate::controllers::configmap::{ConfigMapController, resolve_configmaps};
use crate::controllers::cronjob::CronjobController;
use crate::controllers::daemonset::DaemonSetController;
use crate::controllers::deployment::DeploymentController;
use crate::controllers::ingress::IngressController;
use crate::controllers::pod::PodController;
use crate::controllers::pvc::{PvcController, StorageClassController};
use crate::controllers::secret::SecretController;
use crate::controllers::service::ServiceController;
use crate::controllers::statefulset::StatefulSetController;
use crate::deps::{With, WithDB, WithPolicy};
use crate::errors::SkateError;
use crate::exec::ShellExec;
use crate::skatelet::VAR_PATH;
use crate::supported_resources::SupportedResources;
use crate::validation::validate_resource_names;
use serde::Deserialize;
use std::io::Read;

#[derive(Debug, Args)]
pub struct ApplyArgs {
    #[arg(
        short,
        long,
        long_help(
            "Delete previously applied objects that are not in the set passed to the current invocation."
        )
    )]
    prune: bool,
    #[command(subcommand)]
    command: StdinCommand,
}

#[derive(Debug, Subcommand, Clone)]
pub enum StdinCommand {
    #[command(name = "-", about = "feed manifest yaml via stdin")]
    Stdin {},
}

pub trait ApplyDeps: With<dyn ShellExec> + WithDB + WithPolicy {}

pub async fn apply<D: ApplyDeps>(deps: D, apply_args: ApplyArgs) -> Result<(), SkateError> {
    let manifest = match apply_args.command {
        StdinCommand::Stdin {} => {
            let mut stdin = io::stdin();
            let mut buffer = String::new();
            stdin.read_to_string(&mut buffer)?;
            buffer
        }
    };

    let objects = parse_resources(&manifest)?;
    if objects.len() != 1 {
        return Err(format!("expected one resource, got {}", objects.len()).into());
    }
    apply_supported_resource(deps, &objects[0]).await
}

/// Parses every YAML document in `manifest` as a `SupportedResources` in the form the
/// client sends (already fixed up). Empty documents are skipped. Shared by `skatelet
/// apply`, `skatelet delete -` and the gateway so they all read manifests the same way.
pub(crate) fn parse_resources(manifest: &str) -> Result<Vec<SupportedResources>, SkateError> {
    let mut resources = vec![];
    for document in serde_yaml::Deserializer::from_str(manifest) {
        let value = serde_yaml::Value::deserialize(document)
            .map_err(|e| anyhow::anyhow!(e).context("failed to read manifest document"))?;
        if value.is_null() {
            continue;
        }
        let resource: SupportedResources = serde_yaml::from_value(value)
            .map_err(|e| anyhow::anyhow!(e).context("failed to deserialize manifest"))?;
        resources.push(resource);
    }
    Ok(resources)
}

pub(crate) async fn apply_supported_resource<D: ApplyDeps>(
    deps: D,
    object: &SupportedResources,
) -> Result<(), SkateError> {
    validate_resource_names(object)?;
    let namespace = object.name().namespace;
    let mut live_namespaces = std::collections::BTreeMap::new();
    if !matches!(object, SupportedResources::Namespace(_)) {
        let db = deps.get_db();
        for name in super::gateway::resource_namespaces(object) {
            if let Some(policy) = super::namespaces::check_live(&db, &name).await? {
                live_namespaces.insert(name, policy);
            }
        }
    }

    let execer = With::<dyn ShellExec>::get;
    // Check admission before any controller stores or starts the resource.
    let policy = || deps.get_policy(&namespace);

    match object {
        SupportedResources::Deployment(deployment) => {
            let pod_controller = PodController::new(execer(&deps));
            let ctrl = DeploymentController::new(deps.get_db(), execer(&deps), pod_controller);
            let admission = match live_namespaces.get(&namespace) {
                Some(policy) => policy,
                None => &policy().await?,
            };
            ctrl.apply(deployment, admission).await?;
        }
        SupportedResources::StatefulSet(sts) => {
            let pod_controller = PodController::new(execer(&deps));
            let ctrl = StatefulSetController::new(deps.get_db(), execer(&deps), pod_controller);
            let admission = match live_namespaces.get(&namespace) {
                Some(policy) => policy,
                None => &policy().await?,
            };
            ctrl.apply(sts, admission).await?;
        }
        SupportedResources::DaemonSet(daemonset) => {
            let pod_controller = PodController::new(execer(&deps));
            let ctrl = DaemonSetController::new(deps.get_db(), execer(&deps), pod_controller);
            let admission = match live_namespaces.get(&namespace) {
                Some(policy) => policy,
                None => &policy().await?,
            };
            ctrl.apply(daemonset, admission).await?;
        }
        SupportedResources::Pod(pod) => {
            let admission = match live_namespaces.get(&namespace) {
                Some(policy) => policy,
                None => &policy().await?,
            };
            // admit before looking anything up, so a rejected pod fails on admission
            crate::admission::admit_resource(admission, object).map_err(|e| anyhow::anyhow!(e))?;
            let ns = pod.metadata.namespace.clone().unwrap_or_default();
            let configmaps = resolve_configmaps(&deps.get_db(), pod.spec.as_ref(), &ns).await?;
            let ctrl = PodController::new(execer(&deps));
            ctrl.apply(pod, admission, &configmaps)?;
            crate::controllers::pod::store_standalone_pod(&deps.get_db(), pod).await?;
        }
        SupportedResources::Secret(secret) => {
            let ctrl = SecretController::new(execer(&deps));
            let admission = match live_namespaces.get(&namespace) {
                Some(policy) => policy,
                None => &policy().await?,
            };
            ctrl.apply(secret, admission)?;
        }
        SupportedResources::ConfigMap(configmap) => {
            ConfigMapController::new(deps.get_db())
                .apply(configmap)
                .await?;
        }
        SupportedResources::IngressClass(class) => {
            IngressController::new(deps.get_db(), execer(&deps))
                .apply_class(class)
                .await?;
        }
        SupportedResources::Ingress(ingress) => {
            let ctrl = IngressController::new(deps.get_db(), execer(&deps));
            ctrl.apply(ingress).await?;
        }
        SupportedResources::CronJob(cron) => {
            let ctrl = CronjobController::new(deps.get_db(), execer(&deps));
            let admission = match live_namespaces.get(&namespace) {
                Some(policy) => policy,
                None => &policy().await?,
            };
            ctrl.apply(cron, admission).await?;
        }
        SupportedResources::Service(service) => {
            let ctrl = ServiceController::new(deps.get_db(), execer(&deps), VAR_PATH);
            ctrl.apply(service).await?;
        }
        SupportedResources::ClusterIssuer(issuer) => {
            let ingress_ctrl = IngressController::new(deps.get_db(), execer(&deps));
            let ctrl = ClusterIssuerController::new(deps.get_db(), ingress_ctrl);
            ctrl.apply(issuer).await?;
        }
        SupportedResources::Namespace(_) => {
            return Err("use the versioned Namespace operation".to_string().into());
        }
        SupportedResources::PersistentVolumeClaim(pvc) => {
            PvcController::new(deps.get_db(), execer(&deps))
                .apply(pvc)
                .await?;
        }
        SupportedResources::StorageClass(class) => {
            StorageClassController::new(deps.get_db())
                .apply(class)
                .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::Policy;
    use crate::skatelet::database::resource::{ResourceType, get_resource};
    use crate::test_helpers::deps::TestDeps;

    impl ApplyDeps for TestDeps {}

    fn resource(yaml: &str) -> SupportedResources {
        let v: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        SupportedResources::try_from(&v).unwrap().fixup().unwrap()
    }

    fn no_grants() -> Policy {
        Policy::defaults_only("/etc/skate/policy.yaml")
    }

    const PRIVILEGED_POD: &str = r#"
apiVersion: v1
kind: Pod
metadata:
  name: app
  namespace: web
spec:
  containers:
  - name: app
    image: busybox
    securityContext:
      privileged: true
"#;

    const PRIVILEGED_TEMPLATE: &str = r#"
  template:
    metadata:
      labels: {app: app}
    spec:
      containers:
      - name: app
        image: busybox
        securityContext:
          privileged: true
"#;

    #[tokio::test]
    async fn rejected_pod_never_reaches_podman() {
        let deps = TestDeps::new(Some(no_grants())).await;
        let err = apply_supported_resource(deps.clone(), &resource(PRIVILEGED_POD))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("privileged"), "{}", msg);
        assert!(msg.contains("\"web\""), "{}", msg);
        assert!(msg.contains("/etc/skate/policy.yaml"), "{}", msg);
        assert!(deps.exec.calls().is_empty(), "{:?}", deps.exec.calls());
    }

    #[tokio::test]
    async fn admitted_pod_is_played() {
        let deps = TestDeps::new(Some(no_grants())).await;
        let yaml = PRIVILEGED_POD.replace("privileged: true", "privileged: false");
        apply_supported_resource(deps.clone(), &resource(&yaml))
            .await
            .unwrap();
        let calls = deps.exec.podman_calls();
        assert_eq!(calls.len(), 1, "{:?}", calls);
        assert!(calls[0].starts_with("podman play kube "), "{:?}", calls);
    }

    #[tokio::test]
    async fn applied_pod_is_stored_as_applied() {
        let deps = TestDeps::new(Some(no_grants())).await;
        let yaml = PRIVILEGED_POD.replace("privileged: true", "privileged: false");
        let mut pod = resource(&yaml);
        let SupportedResources::Pod(p) = &mut pod else {
            unreachable!()
        };
        crate::util::hash_k8s_resource(p);
        // what the scheduler adds after hashing
        p.metadata.labels.as_mut().unwrap().insert(
            "nodeselector/skate.io/nodename".to_string(),
            "n1".to_string(),
        );
        apply_supported_resource(deps.clone(), &pod).await.unwrap();
        let stored = get_resource(&deps.db, &ResourceType::Pod, "app", "web")
            .await
            .unwrap()
            .expect("pod record");
        let stored_pod: k8s_openapi::api::core::v1::Pod =
            serde_json::from_value(stored.manifest).unwrap();
        let labels = stored_pod.metadata.labels.clone().unwrap();
        assert!(!labels.keys().any(|k| k.starts_with("nodeselector/")));
        assert_eq!(stored.hash, labels["skate.io/hash"]);
        assert_eq!(stored_pod.metadata.name.as_deref(), Some("app.web"));

        // re-applying a changed pod replaces the record
        let mut changed = resource(&yaml.replace("busybox", "nginx"));
        let SupportedResources::Pod(c) = &mut changed else {
            unreachable!()
        };
        crate::util::hash_k8s_resource(c);
        apply_supported_resource(deps.clone(), &changed)
            .await
            .unwrap();
        let stored = get_resource(&deps.db, &ResourceType::Pod, "app", "web")
            .await
            .unwrap()
            .unwrap();
        assert!(stored.manifest.to_string().contains("nginx"));
    }

    #[tokio::test]
    async fn workload_pods_are_not_stored() {
        let deps = TestDeps::new(Some(no_grants())).await;
        let yaml = PRIVILEGED_POD
            .replace("privileged: true", "privileged: false")
            .replace(
                "namespace: web\n",
                "namespace: web\n  labels: {skate.io/deployment: app}\n",
            );
        apply_supported_resource(deps.clone(), &resource(&yaml))
            .await
            .unwrap();
        let stored = get_resource(&deps.db, &ResourceType::Pod, "app", "web")
            .await
            .unwrap();
        assert!(stored.is_none());
    }

    const CONFIGMAP: &str = "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: app-config, namespace: web}\ndata: {LOG_LEVEL: debug}\n";

    /// A deployment pod in `web` using ConfigMap `app-config` through envFrom and a volume.
    const CONFIGMAP_POD: &str = r#"
apiVersion: v1
kind: Pod
metadata:
  name: dpl-app-1
  namespace: web
  labels: {skate.io/deployment: app}
spec:
  containers:
  - name: app
    image: busybox
    envFrom:
    - configMapRef: {name: app-config}
    volumeMounts:
    - {name: conf, mountPath: /etc/app}
  volumes:
  - name: conf
    configMap: {name: app-config}
"#;

    #[tokio::test]
    async fn configmap_is_stored_without_podman() {
        let deps = TestDeps::new(Some(no_grants())).await;
        apply_supported_resource(deps.clone(), &resource(CONFIGMAP))
            .await
            .unwrap();
        assert!(deps.exec.calls().is_empty(), "{:?}", deps.exec.calls());
        assert!(
            get_resource(&deps.db, &ResourceType::ConfigMap, "app-config", "web")
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn pod_plays_with_its_configmaps() {
        let deps = TestDeps::new(Some(no_grants())).await;
        apply_supported_resource(deps.clone(), &resource(CONFIGMAP))
            .await
            .unwrap();
        apply_supported_resource(deps.clone(), &resource(CONFIGMAP_POD))
            .await
            .unwrap();
        let calls = deps.exec.podman_calls();
        assert_eq!(calls.len(), 1, "{:?}", calls);
        // referenced twice, handed over once
        assert_eq!(
            calls[0].matches("--configmap /tmp/skate-cm-").count(),
            1,
            "{}",
            calls[0]
        );
    }

    #[tokio::test]
    async fn pod_with_missing_configmap_never_reaches_podman() {
        let deps = TestDeps::new(Some(no_grants())).await;
        let err = apply_supported_resource(deps.clone(), &resource(CONFIGMAP_POD))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("\"app-config\" not found in namespace \"web\""),
            "{err}"
        );
        assert!(deps.exec.calls().is_empty(), "{:?}", deps.exec.calls());
    }

    #[tokio::test]
    async fn pod_rejected_when_policy_cannot_load() {
        let deps = TestDeps::new(None).await;
        let yaml = PRIVILEGED_POD.replace("privileged: true", "privileged: false");
        assert!(
            apply_supported_resource(deps.clone(), &resource(&yaml))
                .await
                .is_err()
        );
        assert!(deps.exec.calls().is_empty());
    }

    #[tokio::test]
    async fn rejected_deployment_template_is_not_stored() {
        let deps = TestDeps::new(Some(no_grants())).await;
        let yaml = format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: app\n  namespace: web\nspec:\n  replicas: 1\n  selector: {{}}\n{}",
            PRIVILEGED_TEMPLATE
        );
        let err = apply_supported_resource(deps.clone(), &resource(&yaml))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("privileged"), "{}", err);
        assert!(deps.exec.calls().is_empty());
        let stored = get_resource(&deps.db, &ResourceType::Deployment, "app", "web")
            .await
            .unwrap();
        assert!(stored.is_none());
    }

    #[tokio::test]
    async fn rejected_daemonset_template_is_not_stored() {
        let deps = TestDeps::new(Some(no_grants())).await;
        let yaml = format!(
            "apiVersion: apps/v1\nkind: DaemonSet\nmetadata:\n  name: agent\n  namespace: web\nspec:\n  selector: {{}}\n{}",
            PRIVILEGED_TEMPLATE
        );
        let err = apply_supported_resource(deps.clone(), &resource(&yaml))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("privileged"), "{}", err);
        assert!(deps.exec.calls().is_empty());
        let stored = get_resource(&deps.db, &ResourceType::DaemonSet, "agent", "web")
            .await
            .unwrap();
        assert!(stored.is_none());
    }

    #[tokio::test]
    async fn rejected_cronjob_is_not_stored_or_run() {
        let deps = TestDeps::new(Some(no_grants())).await;
        let template = PRIVILEGED_TEMPLATE
            .lines()
            .map(|l| format!("      {}", l))
            .collect::<Vec<_>>()
            .join("\n");
        let yaml = format!(
            "apiVersion: batch/v1\nkind: CronJob\nmetadata:\n  name: backup\n  namespace: web\nspec:\n  schedule: \"* * * * *\"\n  jobTemplate:\n    spec:\n{}",
            template
        );
        let err = apply_supported_resource(deps.clone(), &resource(&yaml))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("privileged"), "{}", err);
        // no podman, no systemctl
        assert!(deps.exec.calls().is_empty(), "{:?}", deps.exec.calls());
        let stored = get_resource(&deps.db, &ResourceType::CronJob, "backup", "web")
            .await
            .unwrap();
        assert!(stored.is_none());
    }
}
