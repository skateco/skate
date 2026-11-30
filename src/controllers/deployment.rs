use crate::admission::{Policy, admit_resource};
use crate::controllers::pod::PodController;
use crate::exec::ShellExec;
use crate::skatelet::database::resource;
use crate::skatelet::database::resource::{ResourceType, delete_resource, upsert_resource};
use crate::supported_resources::SupportedResources;
use crate::util::{SkateLabels, get_skate_label_value, metadata_name};
use k8s_openapi::api::apps::v1::Deployment;
use sqlx::SqlitePool;
use std::error::Error;

pub struct DeploymentController {
    db: SqlitePool,
    execer: Box<dyn ShellExec>,
    pod_controller: PodController,
}

impl DeploymentController {
    pub fn new(db: SqlitePool, execer: Box<dyn ShellExec>, pod_controller: PodController) -> Self {
        Self {
            db,
            execer,
            pod_controller,
        }
    }

    /// Stores the deployment. Its pod template is admitted first, so a template that
    /// would be rejected when its pods start is rejected now instead.
    pub async fn apply(
        &self,
        deployment: &Deployment,
        policy: &Policy,
    ) -> Result<(), Box<dyn Error>> {
        admit_resource(policy, &SupportedResources::Deployment(deployment.clone()))?;

        let ns_name = metadata_name(deployment);

        let hash = get_skate_label_value(&deployment.metadata.labels, &SkateLabels::Hash)
            .unwrap_or("".to_string());

        let generation = deployment.metadata.generation.unwrap_or_default();

        let object = resource::Resource {
            name: ns_name.name.clone(),
            namespace: ns_name.namespace.clone(),
            resource_type: resource::ResourceType::Deployment,
            manifest: serde_json::to_value(deployment)?,
            hash: hash.clone(),
            generation,
            ..Default::default()
        };
        upsert_resource(&self.db, &object).await?;

        Ok(())
    }

    pub async fn delete(
        &self,
        deployment: &Deployment,
        grace_period: Option<usize>,
    ) -> Result<(), Box<dyn Error>> {
        // find all pod ids for the deployment
        let name = deployment.metadata.name.clone().unwrap();
        let ns = deployment
            .metadata
            .namespace
            .clone()
            .unwrap_or("default".to_string());

        let ids = self.execer.exec(
            "podman",
            &[
                "pod",
                "ls",
                "--filter",
                &format!("label=skate.io/namespace={}", ns),
                "--filter",
                &format!("label=skate.io/deployment={}", name),
                "-q",
            ],
            None,
        )?;

        let ids = ids
            .split("\n")
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect::<Vec<&str>>();

        self.pod_controller.delete_podman_pods(ids, grace_period)?;

        delete_resource(&self.db, &ResourceType::Deployment, &name, &ns).await?;
        Ok(())
    }
}
