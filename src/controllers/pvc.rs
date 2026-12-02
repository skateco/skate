//! PVC records and StorageClasses on a node (openspec `add-local-storage-class` D3, D6).
//! Both are stored in the skatelet database. A PVC's podman volumes are created when a
//! pod mounting it is played (`util::apply_play`).

use crate::exec::ShellExec;
use crate::skatelet::database::resource::{
    Resource, ResourceType, delete_resource, list_resources_by_type, upsert_resource,
};
use crate::storage::{CLAIM_LABEL, claim_key, pvc_uid_base, uid_base_clash};
use crate::util::{SkateLabels, get_skate_label_value, metadata_name};
use anyhow::anyhow;
use k8s_openapi::Metadata;
use k8s_openapi::api::core::v1::PersistentVolumeClaim;
use k8s_openapi::api::storage::v1::StorageClass;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use serde::Serialize;
use sqlx::SqlitePool;
use std::error::Error;

pub struct PvcController {
    db: SqlitePool,
    execer: Box<dyn ShellExec>,
}

async fn store(
    db: &SqlitePool,
    resource_type: ResourceType,
    object: &(impl Metadata<Ty = ObjectMeta> + Serialize),
) -> Result<(), Box<dyn Error>> {
    let name = metadata_name(object);
    let meta = object.metadata();
    upsert_resource(
        db,
        &Resource {
            name: name.name,
            namespace: name.namespace,
            resource_type,
            manifest: serde_json::to_value(object)?,
            hash: get_skate_label_value(&meta.labels, &SkateLabels::Hash).unwrap_or_default(),
            generation: meta.generation.unwrap_or_default(),
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

impl PvcController {
    pub fn new(db: SqlitePool, execer: Box<dyn ShellExec>) -> Self {
        PvcController { db, execer }
    }

    /// Records the PVC. Nothing is created in podman until a pod mounts it.
    ///
    /// Refused if another PVC recorded here holds the same UID base for a different
    /// owner: two applies picked the same free block at once, and their volumes would
    /// share host UIDs. The losing apply fails and is retried with a fresh block.
    pub async fn apply(&self, pvc: &PersistentVolumeClaim) -> Result<(), Box<dyn Error>> {
        let others: Vec<PersistentVolumeClaim> =
            list_resources_by_type(&self.db, &ResourceType::PersistentVolumeClaim)
                .await?
                .into_iter()
                .filter_map(|r| serde_json::from_value(r.manifest).ok())
                .collect();
        if let Some(other) = uid_base_clash(pvc, &others) {
            return Err(anyhow!(
                "PersistentVolumeClaim {} can't take UID base {}: PersistentVolumeClaim {} already has it (another apply ran at the same time); apply again",
                claim_key(pvc),
                pvc_uid_base(pvc).unwrap_or_default(),
                claim_key(other)
            )
            .into());
        }
        store(&self.db, ResourceType::PersistentVolumeClaim, pvc).await
    }

    /// Removes the PVC's podman volumes, which only exist on its home node, then its
    /// record. The client refuses to delete a PVC a pod mounts; podman also refuses to
    /// remove a volume in use, and then the record is kept.
    pub async fn delete(&self, pvc: &PersistentVolumeClaim) -> Result<(), Box<dyn Error>> {
        let name = metadata_name(pvc);
        let volumes = self.execer.exec(
            "podman",
            &[
                "volume",
                "ls",
                "--filter",
                &format!("label={}={}", SkateLabels::Namespace, name.namespace),
                "--filter",
                &format!("label={}={}", CLAIM_LABEL, name.name),
                "--format",
                "{{.Name}}",
            ],
            None,
        )?;
        for volume in volumes.lines().map(str::trim).filter(|v| !v.is_empty()) {
            self.execer
                .exec("podman", &["volume", "rm", volume], None)?;
            println!("removed volume {}", volume);
        }
        delete_resource(
            &self.db,
            &ResourceType::PersistentVolumeClaim,
            &name.name,
            &name.namespace,
        )
        .await?;
        Ok(())
    }
}

pub struct StorageClassController {
    db: SqlitePool,
}

impl StorageClassController {
    pub fn new(db: SqlitePool) -> Self {
        StorageClassController { db }
    }

    pub async fn apply(&self, class: &StorageClass) -> Result<(), Box<dyn Error>> {
        store(&self.db, ResourceType::StorageClass, class).await
    }

    pub async fn delete(&self, class: &StorageClass) -> Result<(), Box<dyn Error>> {
        let name = metadata_name(class);
        delete_resource(
            &self.db,
            &ResourceType::StorageClass,
            &name.name,
            &name.namespace,
        )
        .await?;
        Ok(())
    }
}
