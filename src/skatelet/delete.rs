use crate::controllers::pod::DELETE_CONCURRENCY;
use crate::skatelet::apply::{StdinCommand, parse_resources};
use crate::supported_resources::SupportedResources;
use crate::supported_resources::SupportedResources::{ClusterIssuer, CronJob, Ingress, Service};
use clap::{Args, Subcommand};
use k8s_openapi::api::batch::v1::CronJob as K8sCronJob;
use k8s_openapi::api::core::v1::{ConfigMap, Namespace, Pod, Secret};
use std::collections::BTreeMap;
use std::io;
use std::io::Read;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::controllers::clusterissuer::ClusterIssuerController;
use crate::controllers::configmap::ConfigMapController;
use crate::controllers::cronjob::CronjobController;
use crate::controllers::daemonset::DaemonSetController;
use crate::controllers::deployment::DeploymentController;
use crate::controllers::ingress::IngressController;
use crate::controllers::pod::PodController;
use crate::controllers::pvc::{PvcController, StorageClassController};
use crate::controllers::secret::SecretController;
use crate::controllers::service::ServiceController;
use crate::controllers::statefulset::StatefulSetController;
use crate::deps::{With, WithDB};
use crate::errors::SkateError;
use crate::exec::ShellExec;
use crate::skatelet::VAR_PATH;
use crate::skatelet::database::resource::list_resources_by_namespace;
use crate::spec;
use crate::util::SkateLabels;
use crate::validation::{validate_namespaced_name, validate_resource_names};
use k8s_openapi::api::core::v1::Service as K8sService;
use k8s_openapi::api::networking::v1::Ingress as K8sIngress;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

#[derive(Debug, Args, Clone)]
pub struct DeleteResourceArgs {
    #[arg(long, long_help = "Name of the resource.")]
    pub name: String,
    #[arg(long, long_help = "Name of the resource.")]
    pub namespace: String,
}

#[derive(Debug, Subcommand, Clone)]
pub enum DeleteResourceCommands {
    #[command(flatten)]
    StdinCommand(StdinCommand),
    Ingress(DeleteResourceArgs),
    Cronjob(DeleteResourceArgs),
    Secret(DeleteResourceArgs),
    Configmap(DeleteResourceArgs),
    Deployment(DeleteResourceArgs),
    Statefulset(DeleteResourceArgs),
    Daemonset(DeleteResourceArgs),
    Service(DeleteResourceArgs),
    Clusterissuer(DeleteResourceArgs),
    Namespace(DeleteResourceArgs),
    Persistentvolumeclaim(DeleteResourceArgs),
}

#[derive(Debug, Args, Clone)]
pub struct DeleteArgs {
    #[arg(
        short,
        long,
        long_help("Number of seconds to wait before hard killing.")
    )]
    termination_grace_period: Option<usize>,
    #[command(subcommand)]
    command: DeleteResourceCommands,
}

impl DeleteArgs {
    /// Arguments for deleting a resource by kind, name and namespace, as
    /// `skatelet delete <kind> --name <name> --namespace <namespace>` would parse them.
    pub(crate) fn named(kind: &str, name: &str, namespace: &str) -> Result<Self, String> {
        let resource_args = DeleteResourceArgs {
            name: name.to_string(),
            namespace: namespace.to_string(),
        };
        let command = match kind {
            "ingress" => DeleteResourceCommands::Ingress(resource_args),
            "cronjob" => DeleteResourceCommands::Cronjob(resource_args),
            "secret" => DeleteResourceCommands::Secret(resource_args),
            "configmap" => DeleteResourceCommands::Configmap(resource_args),
            "deployment" => DeleteResourceCommands::Deployment(resource_args),
            "statefulset" => DeleteResourceCommands::Statefulset(resource_args),
            "daemonset" => DeleteResourceCommands::Daemonset(resource_args),
            "service" => DeleteResourceCommands::Service(resource_args),
            "clusterissuer" => DeleteResourceCommands::Clusterissuer(resource_args),
            "namespace" => DeleteResourceCommands::Namespace(resource_args),
            "persistentvolumeclaim" => DeleteResourceCommands::Persistentvolumeclaim(resource_args),
            _ => return Err(format!("unsupported kind for delete: {:?}", kind)),
        };
        Ok(DeleteArgs {
            termination_grace_period: None,
            command,
        })
    }
}

pub trait DeleteDeps: With<dyn ShellExec> + WithDB + Sync {}

pub struct Deleter<D: DeleteDeps> {
    pub deps: D,
}

impl<D: DeleteDeps> Deleter<D> {
    fn execer(&self) -> Box<dyn ShellExec> {
        With::<dyn ShellExec>::get(&self.deps)
    }
    pub async fn delete(&self, args: DeleteArgs) -> Result<(), SkateError> {
        match &args.command {
            DeleteResourceCommands::StdinCommand(_) => {}
            DeleteResourceCommands::Ingress(resource_args)
            | DeleteResourceCommands::Cronjob(resource_args)
            | DeleteResourceCommands::Secret(resource_args)
            | DeleteResourceCommands::Configmap(resource_args)
            | DeleteResourceCommands::Deployment(resource_args)
            | DeleteResourceCommands::Statefulset(resource_args)
            | DeleteResourceCommands::Daemonset(resource_args)
            | DeleteResourceCommands::Service(resource_args)
            | DeleteResourceCommands::Clusterissuer(resource_args)
            | DeleteResourceCommands::Namespace(resource_args)
            | DeleteResourceCommands::Persistentvolumeclaim(resource_args) => {
                validate_namespaced_name(&resource_args.name, &resource_args.namespace)?
            }
        }

        match &args.command {
            DeleteResourceCommands::Ingress(resource_args) => {
                self.delete_ingress(args.clone(), resource_args.clone())
                    .await
            }
            DeleteResourceCommands::StdinCommand(_) => self.delete_stdin(args).await,
            DeleteResourceCommands::Cronjob(resource_args) => {
                self.delete_cronjob(args.clone(), resource_args.clone())
                    .await
            }
            DeleteResourceCommands::Secret(resource_args) => {
                self.delete_secret(args.clone(), resource_args.clone())
                    .await
            }
            DeleteResourceCommands::Configmap(resource_args) => {
                self.manifest_delete(
                    &SupportedResources::ConfigMap(ConfigMap {
                        metadata: Self::deletion_metadata(resource_args.clone()),
                        ..Default::default()
                    }),
                    args.termination_grace_period,
                )
                .await
            }
            DeleteResourceCommands::Daemonset(resource_args) => {
                self.delete_daemonset(args.clone(), resource_args.clone())
                    .await
            }
            DeleteResourceCommands::Deployment(resource_args) => {
                self.delete_deployment(args.clone(), resource_args.clone())
                    .await
            }
            DeleteResourceCommands::Statefulset(resource_args) => {
                self.manifest_delete(
                    &SupportedResources::StatefulSet(k8s_openapi::api::apps::v1::StatefulSet {
                        metadata: Self::deletion_metadata(resource_args.clone()),
                        ..Default::default()
                    }),
                    args.termination_grace_period,
                )
                .await
            }
            DeleteResourceCommands::Service(resource_args) => {
                self.delete_service(args.clone(), resource_args.clone())
                    .await
            }
            DeleteResourceCommands::Clusterissuer(resource_args) => {
                self.delete_cluster_issuer(args.clone(), resource_args.clone())
                    .await
            }
            DeleteResourceCommands::Namespace(resource_args) => {
                self.delete_namespace(args.clone(), resource_args.clone())
                    .await
            }
            DeleteResourceCommands::Persistentvolumeclaim(resource_args) => {
                self.manifest_delete(
                    &SupportedResources::PersistentVolumeClaim(
                        k8s_openapi::api::core::v1::PersistentVolumeClaim {
                            metadata: Self::deletion_metadata(resource_args.clone()),
                            ..Default::default()
                        },
                    ),
                    args.termination_grace_period,
                )
                .await
            }
        }
    }

    fn deletion_metadata(resource_args: DeleteResourceArgs) -> ObjectMeta {
        let mut meta = ObjectMeta::default();
        meta.name = Some(resource_args.name.clone());
        meta.namespace = Some(resource_args.namespace.clone());
        meta.labels = Some(BTreeMap::from([
            (SkateLabels::Name.to_string(), resource_args.name),
            (SkateLabels::Namespace.to_string(), resource_args.namespace),
        ]));
        meta
    }

    async fn delete_ingress(
        &self,
        delete_args: DeleteArgs,
        resource_args: DeleteResourceArgs,
    ) -> Result<(), SkateError> {
        self.manifest_delete(
            &Ingress(K8sIngress {
                metadata: Self::deletion_metadata(resource_args),
                spec: None,
                status: None,
            }),
            delete_args.termination_grace_period,
        )
        .await
    }

    async fn delete_service(
        &self,
        delete_args: DeleteArgs,
        resource_args: DeleteResourceArgs,
    ) -> Result<(), SkateError> {
        self.manifest_delete(
            &Service(K8sService {
                metadata: Self::deletion_metadata(resource_args),
                spec: None,
                status: None,
            }),
            delete_args.termination_grace_period,
        )
        .await
    }

    async fn delete_cluster_issuer(
        &self,
        delete_args: DeleteArgs,
        resource_args: DeleteResourceArgs,
    ) -> Result<(), SkateError> {
        self.manifest_delete(
            &ClusterIssuer(spec::cert::ClusterIssuer {
                metadata: Self::deletion_metadata(resource_args),
                spec: None,
            }),
            delete_args.termination_grace_period,
        )
        .await
    }

    async fn delete_cronjob(
        &self,
        delete_args: DeleteArgs,
        resource_args: DeleteResourceArgs,
    ) -> Result<(), SkateError> {
        self.manifest_delete(
            &CronJob(K8sCronJob {
                metadata: Self::deletion_metadata(resource_args),
                spec: None,
                status: None,
            }),
            delete_args.termination_grace_period,
        )
        .await
    }

    async fn delete_secret(
        &self,
        delete_args: DeleteArgs,
        resource_args: DeleteResourceArgs,
    ) -> Result<(), SkateError> {
        self.manifest_delete(
            &SupportedResources::Secret(Secret {
                data: None,
                immutable: None,
                metadata: Self::deletion_metadata(resource_args),
                string_data: None,
                type_: None,
            }),
            delete_args.termination_grace_period,
        )
        .await
    }

    async fn delete_stdin(&self, args: DeleteArgs) -> Result<(), SkateError> {
        let manifest = {
            let mut stdin = io::stdin();
            let mut buffer = String::new();
            stdin.read_to_string(&mut buffer)?;
            buffer
        };

        let objects = parse_resources(&manifest)?;
        if objects.len() != 1 {
            return Err(format!("expected one resource, got {}", objects.len()).into());
        }
        if let SupportedResources::Namespace(ns) = &objects[0] {
            super::namespaces::check_cleanup(
                &self.deps.get_db(),
                ns.metadata.name.as_deref().unwrap_or_default(),
                true,
            )
            .await?;
        }
        self.manifest_delete(&objects[0], args.termination_grace_period)
            .await
    }

    async fn delete_deployment(
        &self,
        delete_args: DeleteArgs,
        resource_args: DeleteResourceArgs,
    ) -> Result<(), SkateError> {
        self.manifest_delete(
            &SupportedResources::Deployment(k8s_openapi::api::apps::v1::Deployment {
                metadata: Self::deletion_metadata(resource_args),
                spec: None,
                status: None,
            }),
            delete_args.termination_grace_period,
        )
        .await
    }

    async fn delete_daemonset(
        &self,
        delete_args: DeleteArgs,
        resource_args: DeleteResourceArgs,
    ) -> Result<(), SkateError> {
        self.manifest_delete(
            &SupportedResources::DaemonSet(k8s_openapi::api::apps::v1::DaemonSet {
                metadata: Self::deletion_metadata(resource_args),
                spec: None,
                status: None,
            }),
            delete_args.termination_grace_period,
        )
        .await?;
        Ok(())
    }

    async fn delete_namespace(
        &self,
        delete_args: DeleteArgs,
        resource_args: DeleteResourceArgs,
    ) -> Result<(), SkateError> {
        self.manifest_delete(
            &SupportedResources::Namespace(Namespace {
                metadata: ObjectMeta {
                    name: Some(resource_args.name),
                    ..Default::default()
                },
                spec: None,
                status: None,
            }),
            delete_args.termination_grace_period,
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn manifest_delete(
        &self,
        object: &SupportedResources,
        grace_period: Option<usize>,
    ) -> Result<(), SkateError> {
        validate_resource_names(object)?;

        match object {
            SupportedResources::Pod(p) => {
                let ctrl = PodController::new(With::<dyn ShellExec>::get(&self.deps));
                ctrl.delete(p, grace_period)?;
                crate::controllers::pod::forget_pod(&self.deps.get_db(), p).await?;
            }
            SupportedResources::Deployment(d) => {
                let pod_controller = PodController::new(self.execer());
                let ctrl =
                    DeploymentController::new(self.deps.get_db(), self.execer(), pod_controller);
                ctrl.delete(d, grace_period).await?;
            }
            SupportedResources::StatefulSet(s) => {
                let pod_controller = PodController::new(self.execer());
                let ctrl =
                    StatefulSetController::new(self.deps.get_db(), self.execer(), pod_controller);
                ctrl.delete(s, grace_period).await?;
            }
            SupportedResources::DaemonSet(d) => {
                let pod_controller = PodController::new(self.execer());
                let ctrl =
                    DaemonSetController::new(self.deps.get_db(), self.execer(), pod_controller);
                ctrl.delete(d, grace_period).await?;
            }
            SupportedResources::IngressClass(class) => {
                IngressController::new(self.deps.get_db(), self.execer())
                    .delete_class(&crate::util::metadata_name(class).name)
                    .await?;
            }
            SupportedResources::Ingress(ingress) => {
                let ctrl = IngressController::new(self.deps.get_db(), self.execer());
                ctrl.delete(ingress).await?;
            }
            SupportedResources::CronJob(cron) => {
                let ctrl = CronjobController::new(self.deps.get_db(), self.execer());
                ctrl.delete(cron, &PodController::new(self.execer()), grace_period)
                    .await?;
            }
            SupportedResources::Secret(secret) => {
                let ctrl = SecretController::new(self.execer());
                ctrl.delete(secret)?;
            }
            SupportedResources::ConfigMap(configmap) => {
                ConfigMapController::new(self.deps.get_db())
                    .delete(configmap)
                    .await?;
            }
            SupportedResources::Service(service) => {
                let ctrl = ServiceController::new(self.deps.get_db(), self.execer(), VAR_PATH);
                ctrl.delete(service).await?;
            }
            SupportedResources::ClusterIssuer(issuer) => {
                let ingress_controller = IngressController::new(self.deps.get_db(), self.execer());
                let ctrl = ClusterIssuerController::new(self.deps.get_db(), ingress_controller);
                ctrl.delete(issuer).await?;
            }
            SupportedResources::PersistentVolumeClaim(pvc) => {
                PvcController::new(self.deps.get_db(), self.execer())
                    .delete(pvc)
                    .await?;
            }
            SupportedResources::StorageClass(class) => {
                StorageClassController::new(self.deps.get_db())
                    .delete(class)
                    .await?;
            }
            SupportedResources::Namespace(ns) => {
                // find all resources within the ns in the db
                // run manifest delete on all of those
                // report any errors
                let name = match &ns.metadata.name {
                    Some(n) => n,
                    None => return Err(SkateError::String("no metadata name".to_string())),
                };
                let resources =
                    list_resources_by_namespace(&self.deps.get_db(), name.as_str()).await?;
                // PVCs last: their volumes can't be removed while the namespace's pods
                // still use them
                use crate::skatelet::database::resource::ResourceType;
                let (pvcs, others): (Vec<_>, Vec<_>) = resources
                    .into_iter()
                    .filter(|r| r.resource_type != ResourceType::IngressClass)
                    .partition(|r| r.resource_type == ResourceType::PersistentVolumeClaim);

                // each group several at a time, groups in order; a failure doesn't stop
                // the rest, the command fails at the end naming each one
                let mut failures = self
                    .each_concurrently(&others, |r| {
                        let label = format!("{} {}", r.resource_type, r.name);
                        (
                            label,
                            Box::pin(self.delete_stored_resource(r, grace_period)),
                        )
                    })
                    .await;
                // pods and secrets the db doesn't track (bare pods applied before pods were
                // stored, and every secret) are found on the node by namespace
                let pods = self.namespace_pods(name)?;
                failures.extend(
                    self.each_concurrently(&pods, |pod| {
                        let label = format!("pod {}", pod);
                        (
                            label,
                            Box::pin(self.delete_untracked_pod(pod, name, grace_period)),
                        )
                    })
                    .await,
                );
                let secrets = self.namespace_secrets(name)?;
                failures.extend(
                    self.each_concurrently(&secrets, |secret| {
                        let label = format!("secret {}", secret);
                        (label, Box::pin(self.delete_secret_named(secret)))
                    })
                    .await,
                );
                failures.extend(
                    self.each_concurrently(&pvcs, |r| {
                        let label = format!("{} {}", r.resource_type, r.name);
                        (
                            label,
                            Box::pin(self.delete_stored_resource(r, grace_period)),
                        )
                    })
                    .await,
                );
                if !failures.is_empty() {
                    return Err(SkateError::String(format!(
                        "failed to delete namespace {}: {}",
                        name,
                        failures.join("; ")
                    )));
                }
            }
        }
        Ok(())
    }

    async fn delete_stored_resource(
        &self,
        resource: &crate::skatelet::database::resource::Resource,
        grace_period: Option<usize>,
    ) -> Result<(), SkateError> {
        let str_manifest = serde_yaml::to_string(&resource.manifest)?;
        let object: serde_yaml::Value = serde_yaml::from_str(&str_manifest)?;
        let object = SupportedResources::try_from(&object)?;
        println!("deleting {} {}", resource.resource_type, resource.name);
        Box::pin(self.manifest_delete(&object, grace_period)).await
    }

    /// Runs `delete` for each item, `DELETE_CONCURRENCY` at a time, on worker threads
    /// driving the current runtime (the deletes block on podman commands). On a
    /// single-threaded runtime they run one after another. Returns `"<label>: <error>"`
    /// for each that failed.
    async fn each_concurrently<'a, T: Sync>(
        &'a self,
        items: &'a [T],
        delete: impl Fn(&'a T) -> (String, DeleteFuture<'a>) + Sync,
    ) -> Vec<String> {
        let handle = tokio::runtime::Handle::current();
        if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
            let mut failures = vec![];
            for item in items {
                let (label, fut) = delete(item);
                if let Err(e) = fut.await {
                    failures.push(format!("{}: {}", label, e));
                }
            }
            return failures;
        }
        let next = AtomicUsize::new(0);
        let failures = Mutex::new(vec![]);
        tokio::task::block_in_place(|| {
            std::thread::scope(|scope| {
                for _ in 0..DELETE_CONCURRENCY.min(items.len()) {
                    scope.spawn(|| {
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            let Some(item) = items.get(i) else { break };
                            let (label, fut) = delete(item);
                            if let Err(e) = handle.block_on(fut) {
                                failures.lock().unwrap().push(format!("{}: {}", label, e));
                            }
                        }
                    });
                }
            })
        });
        failures.into_inner().unwrap()
    }

    /// Names of the podman pods labelled with namespace `ns`.
    fn namespace_pods(&self, ns: &str) -> Result<Vec<String>, SkateError> {
        let filter = format!("label={}={}", SkateLabels::Namespace, ns);
        let names = self.execer().exec(
            "podman",
            &["pod", "ps", "--filter", &filter, "--format", "{{.Name}}"],
            None,
        )?;
        Ok(names
            .lines()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(String::from)
            .collect())
    }

    /// Removes a podman pod of namespace `ns` and its stored record.
    async fn delete_untracked_pod(
        &self,
        pod_name: &str,
        ns: &str,
        grace_period: Option<usize>,
    ) -> Result<(), SkateError> {
        println!("deleting pod {}", pod_name);
        let pod = Pod {
            metadata: ObjectMeta {
                name: Some(pod_name.to_string()),
                namespace: Some(ns.to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        PodController::new(self.execer()).delete(&pod, grace_period)?;
        crate::controllers::pod::forget_pod(&self.deps.get_db(), &pod).await?;
        Ok(())
    }

    /// Names of the podman secrets of namespace `ns`, named `<name>.<ns>`.
    fn namespace_secrets(&self, ns: &str) -> Result<Vec<String>, SkateError> {
        let names = self.execer().exec(
            "podman",
            &["secret", "ls", "--noheading", "--format", "{{.Name}}"],
            None,
        )?;
        // namespaces have no dots, so the last segment is the secret's namespace
        Ok(names
            .lines()
            .map(str::trim)
            .filter(|n| n.rsplit_once('.').is_some_and(|(_, n_ns)| n_ns == ns))
            .map(String::from)
            .collect())
    }

    async fn delete_secret_named(&self, secret: &str) -> Result<(), SkateError> {
        println!("deleting secret {}", secret);
        self.execer()
            .exec("podman", &["secret", "rm", secret], None)?;
        Ok(())
    }
}

type DeleteFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SkateError>> + 'a>>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skatelet::database::resource::{ResourceType, get_resource};
    use crate::test_helpers::deps::TestDeps;
    use k8s_openapi::api::core::v1::Pod;

    #[test]
    fn every_kind_skate_deletes_by_name_is_accepted() {
        // `skate delete` and the web UI send these, as `remove_resource` spells them
        for kind in [
            ResourceType::Deployment,
            ResourceType::DaemonSet,
            ResourceType::StatefulSet,
            ResourceType::Ingress,
            ResourceType::CronJob,
            ResourceType::Secret,
            ResourceType::ConfigMap,
            ResourceType::Service,
            ResourceType::ClusterIssuer,
            ResourceType::Namespace,
            ResourceType::PersistentVolumeClaim,
        ] {
            let kind = kind.to_string().to_lowercase();
            assert!(DeleteArgs::named(&kind, "a", "b").is_ok(), "{kind}");
        }
    }

    fn delete_namespace_args(ns: &str) -> DeleteArgs {
        DeleteArgs::named("namespace", ns, ns).unwrap()
    }

    #[tokio::test]
    async fn namespace_delete_removes_untracked_pods() {
        let mut deps = TestDeps::new(None).await;
        // `podman pod ps` lists a pod the db has no record of
        deps.exec = crate::test_helpers::exec::RecordingExec::with_responses(&["app.web\n"]);
        let deleter = Deleter { deps: deps.clone() };
        deleter.delete(delete_namespace_args("web")).await.unwrap();

        let calls = deps.exec.calls();
        assert!(
            calls.contains(
                &"podman pod ps --filter label=skate.io/namespace=web --format {{.Name}}"
                    .to_string()
            ),
            "{calls:?}"
        );
        assert!(
            calls.contains(&"podman pod rm --force app.web".to_string()),
            "{calls:?}"
        );
    }

    #[tokio::test]
    async fn namespace_delete_removes_only_its_secrets() {
        let mut deps = TestDeps::new(None).await;
        // no pods, then `podman secret ls`
        deps.exec = crate::test_helpers::exec::RecordingExec::with_responses(&[
            "",
            "creds.web\nother.prod\nx.y.web\nweb\n",
        ]);
        let deleter = Deleter { deps: deps.clone() };
        deleter.delete(delete_namespace_args("web")).await.unwrap();

        let removed: Vec<_> = deps
            .exec
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("podman secret rm"))
            .collect();
        assert_eq!(
            removed,
            vec!["podman secret rm creds.web", "podman secret rm x.y.web"]
        );
    }

    #[tokio::test]
    async fn deleted_pod_forgets_its_record() {
        let deps = TestDeps::new(None).await;
        let v: serde_yaml::Value = serde_yaml::from_str(
            "apiVersion: v1\nkind: Pod\nmetadata: {name: app, namespace: web}\nspec:\n  containers:\n  - {name: app, image: busybox}\n",
        )
        .unwrap();
        let SupportedResources::Pod(pod) =
            SupportedResources::try_from(&v).unwrap().fixup().unwrap()
        else {
            unreachable!()
        };
        crate::controllers::pod::store_standalone_pod(&deps.db, &pod)
            .await
            .unwrap();
        assert!(
            get_resource(&deps.db, &ResourceType::Pod, "app", "web")
                .await
                .unwrap()
                .is_some()
        );

        // the scheduler deletes pods as rebuilt from podman: name `app.web`, skate labels
        let running: Pod = (&crate::skatelet::system::podman::PodmanPodInfo::from(pod)).into();
        let deleter = Deleter { deps: deps.clone() };
        deleter
            .manifest_delete(&SupportedResources::Pod(running), None)
            .await
            .unwrap();
        assert!(
            get_resource(&deps.db, &ResourceType::Pod, "app", "web")
                .await
                .unwrap()
                .is_none()
        );
    }

    async fn store_configmaps(deps: &TestDeps, ns: &str, n: usize) {
        use crate::skatelet::database::resource::{Resource, upsert_resource};
        for i in 0..n {
            let name = format!("c{i}");
            upsert_resource(
                &deps.db,
                &Resource {
                    name: name.clone(),
                    namespace: ns.into(),
                    resource_type: ResourceType::ConfigMap,
                    manifest: serde_json::json!({
                        "apiVersion": "v1", "kind": "ConfigMap",
                        "metadata": {"name": format!("{name}.{ns}"), "namespace": ns,
                            "labels": {"skate.io/name": name, "skate.io/namespace": ns}},
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn namespace_delete_removes_up_to_8_resources_at_once() {
        use crate::test_helpers::exec::{InFlight, RecordingExec};
        let mut deps = TestDeps::new(None).await;
        // each untracked pod's removal is slow; 20 of them
        let pods: String = (0..20).map(|i| format!("p{i}.web\n")).collect();
        let in_flight = InFlight::default();
        deps.exec = RecordingExec::with_responses(&[&pods]).slow_on(
            "podman pod rm",
            std::time::Duration::from_millis(50),
            in_flight.clone(),
        );
        Deleter { deps: deps.clone() }
            .delete(delete_namespace_args("web"))
            .await
            .unwrap();
        assert_eq!(in_flight.max(), 8);
        let removed = deps
            .exec
            .calls()
            .iter()
            .filter(|c| c.starts_with("podman pod rm"))
            .count();
        assert_eq!(removed, 20);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn namespace_delete_tries_everything_and_names_each_failure() {
        use crate::test_helpers::exec::RecordingExec;
        let mut deps = TestDeps::new(None).await;
        store_configmaps(&deps, "web", 3).await;
        // no pods; secrets: two, one of which podman refuses to remove
        deps.exec = RecordingExec::with_responses(&["", "a.web\nb.web\n"])
            .fail_on("podman secret rm a.web");
        let err = Deleter { deps: deps.clone() }
            .delete(delete_namespace_args("web"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("secret a.web"), "{err}");
        let calls = deps.exec.calls();
        assert!(
            calls.contains(&"podman secret rm b.web".to_string()),
            "{calls:?}"
        );
        // the configmaps were all removed too
        let left =
            crate::skatelet::database::resource::list_resources_by_namespace(&deps.db, "web")
                .await
                .unwrap();
        assert!(left.is_empty(), "{left:?}");
    }
}
