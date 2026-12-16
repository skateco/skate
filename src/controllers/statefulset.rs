use crate::admission::{Policy, admit_resource};
use crate::controllers::pod::PodController;
use crate::exec::ShellExec;
use crate::skatelet::database::resource;
use crate::skatelet::database::resource::{ResourceType, delete_resource, upsert_resource};
use crate::supported_resources::SupportedResources;
use crate::util::{SkateLabels, get_skate_label_value, metadata_name};
use k8s_openapi::api::apps::v1::StatefulSet;
use sqlx::SqlitePool;
use std::error::Error;

pub struct StatefulSetController {
    db: SqlitePool,
    execer: Box<dyn ShellExec>,
    pod_controller: PodController,
}

impl StatefulSetController {
    pub fn new(db: SqlitePool, execer: Box<dyn ShellExec>, pod_controller: PodController) -> Self {
        Self {
            db,
            execer,
            pod_controller,
        }
    }

    /// Stores the StatefulSet. Its pod template is admitted first, so a template that
    /// would be rejected when its pods start is rejected now instead.
    pub async fn apply(&self, sts: &StatefulSet, policy: &Policy) -> Result<(), Box<dyn Error>> {
        admit_resource(policy, &SupportedResources::StatefulSet(sts.clone()))?;

        let ns_name = metadata_name(sts);
        let hash =
            get_skate_label_value(&sts.metadata.labels, &SkateLabels::Hash).unwrap_or_default();
        let object = resource::Resource {
            name: ns_name.name.clone(),
            namespace: ns_name.namespace.clone(),
            resource_type: ResourceType::StatefulSet,
            manifest: serde_json::to_value(sts)?,
            hash,
            generation: sts.metadata.generation.unwrap_or_default(),
            ..Default::default()
        };
        upsert_resource(&self.db, &object).await?;
        Ok(())
    }

    /// Removes the StatefulSet's pods on this node and its record. Its PVCs and their
    /// volumes stay (design D8).
    pub async fn delete(
        &self,
        sts: &StatefulSet,
        grace_period: Option<usize>,
    ) -> Result<(), Box<dyn Error>> {
        let ns_name = metadata_name(sts);
        let ids = self.execer.exec(
            "podman",
            &[
                "pod",
                "ls",
                "--filter",
                &format!("label={}={}", SkateLabels::Namespace, ns_name.namespace),
                "--filter",
                &format!("label={}={}", SkateLabels::Statefulset, ns_name.name),
                "-q",
            ],
            None,
        )?;
        let ids = ids
            .split('\n')
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<&str>>();

        self.pod_controller.delete_podman_pods(ids, grace_period)?;

        delete_resource(
            &self.db,
            &ResourceType::StatefulSet,
            &ns_name.name,
            &ns_name.namespace,
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::deps::test_db;
    use crate::test_helpers::exec::RecordingExec;

    fn statefulset(spec: &str) -> StatefulSet {
        let v: serde_yaml::Value = serde_yaml::from_str(&format!(
            "apiVersion: apps/v1\nkind: StatefulSet\nmetadata: {{name: db, namespace: web}}\nspec:\n  replicas: 2\n  selector: {{}}\n  template:\n    spec:\n{}",
            spec
        ))
        .unwrap();
        let SupportedResources::StatefulSet(sts) =
            SupportedResources::try_from(&v).unwrap().fixup().unwrap()
        else {
            unreachable!()
        };
        sts
    }

    fn policy() -> Policy {
        Policy::parse("version: 1\ndefaults: {}\n", "test").unwrap()
    }

    #[tokio::test]
    async fn apply_stores_the_record() {
        let db = test_db().await;
        let exec = RecordingExec::default();
        let ctrl = StatefulSetController::new(
            db.clone(),
            Box::new(exec.clone()),
            PodController::new(Box::new(exec.clone())),
        );
        let sts = statefulset("      containers:\n      - {name: db, image: postgres}\n");
        ctrl.apply(&sts, &policy()).await.unwrap();

        let stored = resource::get_resource(&db, &ResourceType::StatefulSet, "db", "web")
            .await
            .unwrap()
            .expect("stored");
        assert_eq!(stored.manifest, serde_json::to_value(&sts).unwrap());
        assert!(exec.podman_calls().is_empty(), "{:?}", exec.calls());
    }

    #[tokio::test]
    async fn apply_rejects_a_forbidden_template() {
        let db = test_db().await;
        let exec = RecordingExec::default();
        let ctrl = StatefulSetController::new(
            db.clone(),
            Box::new(exec.clone()),
            PodController::new(Box::new(exec.clone())),
        );
        let sts = statefulset(
            "      hostNetwork: true\n      containers:\n      - {name: db, image: postgres}\n",
        );
        let err = ctrl.apply(&sts, &policy()).await.unwrap_err().to_string();
        assert!(err.contains("hostNetwork"), "{}", err);
        assert!(
            resource::get_resource(&db, &ResourceType::StatefulSet, "db", "web")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn delete_removes_its_pods_and_record_but_no_volumes() {
        let db = test_db().await;
        // `pod ls` finds two pods; every later call answers empty
        let exec = RecordingExec::with_responses(&["id0\nid1\n"]);
        let ctrl = StatefulSetController::new(
            db.clone(),
            Box::new(exec.clone()),
            PodController::new(Box::new(exec.clone())),
        );
        let sts = statefulset("      containers:\n      - {name: db, image: postgres}\n");
        ctrl.apply(&sts, &policy()).await.unwrap();
        ctrl.delete(&sts, None).await.unwrap();

        let calls = exec.podman_calls();
        assert_eq!(
            calls[0],
            "podman pod ls --filter label=skate.io/namespace=web --filter label=skate.io/statefulset=db -q"
        );
        for id in ["id0", "id1"] {
            assert!(
                calls
                    .iter()
                    .any(|c| c.starts_with("podman pod rm") && c.contains(id))
                    || calls.iter().any(|c| c.contains("pod") && c.contains(id)),
                "{} not removed: {:?}",
                id,
                calls
            );
        }
        assert!(
            !calls.iter().any(|c| c.contains("volume rm")),
            "{:?}",
            calls
        );
        assert!(
            resource::get_resource(&db, &ResourceType::StatefulSet, "db", "web")
                .await
                .unwrap()
                .is_none()
        );
    }
}
