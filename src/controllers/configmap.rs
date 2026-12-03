//! ConfigMaps on a node (openspec `add-configmap`). They are stored in the skatelet
//! database (D1). Podman has no node-wide ConfigMap store, so when a pod is played the
//! ConfigMaps it references are looked up in the pod's own namespace and handed to
//! `podman kube play --configmap <file>` (D2). Only the pod's namespace is ever looked
//! up, so a pod can't read another namespace's ConfigMaps.

use crate::skatelet::database::resource::{Resource, ResourceType, delete_resource, get_resource};
use crate::util::{SkateLabels, get_skate_label_value, metadata_name};
use anyhow::anyhow;
use k8s_openapi::api::core::v1::{ConfigMap, PodSpec};
use sqlx::SqlitePool;
use std::collections::BTreeMap;
use std::error::Error;
use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

pub struct ConfigMapController {
    db: SqlitePool,
}

impl ConfigMapController {
    pub fn new(db: SqlitePool) -> Self {
        ConfigMapController { db }
    }

    /// Records the ConfigMap. Pods that already use it keep the values they started with.
    pub async fn apply(&self, configmap: &ConfigMap) -> Result<(), Box<dyn Error>> {
        let name = metadata_name(configmap);
        let meta = &configmap.metadata;
        crate::skatelet::database::resource::upsert_resource(
            &self.db,
            &Resource {
                name: name.name,
                namespace: name.namespace,
                resource_type: ResourceType::ConfigMap,
                manifest: serde_json::to_value(configmap)?,
                hash: get_skate_label_value(&meta.labels, &SkateLabels::Hash).unwrap_or_default(),
                generation: meta.generation.unwrap_or_default(),
                ..Default::default()
            },
        )
        .await?;
        Ok(())
    }

    /// Removes the ConfigMap's record. Running pods that use it are left alone.
    pub async fn delete(&self, configmap: &ConfigMap) -> Result<(), Box<dyn Error>> {
        let name = metadata_name(configmap);
        delete_resource(
            &self.db,
            &ResourceType::ConfigMap,
            &name.name,
            &name.namespace,
        )
        .await?;
        Ok(())
    }
}

/// Every ConfigMap `spec` references, by name, and whether all its references are
/// `optional: true`. Covers env `configMapKeyRef` and `envFrom` `configMapRef` in
/// containers and initContainers, and `configMap` volumes.
pub fn configmap_refs(spec: &PodSpec) -> BTreeMap<String, bool> {
    let mut refs: BTreeMap<String, bool> = BTreeMap::new();
    let mut add = |name: &str, optional: Option<bool>| {
        let optional = optional.unwrap_or(false);
        refs.entry(name.to_string())
            .and_modify(|o| *o = *o && optional)
            .or_insert(optional);
    };
    let containers = spec
        .containers
        .iter()
        .chain(spec.init_containers.iter().flatten());
    for c in containers {
        for e in c.env.iter().flatten() {
            if let Some(r) = e
                .value_from
                .as_ref()
                .and_then(|v| v.config_map_key_ref.as_ref())
            {
                add(&r.name, r.optional);
            }
        }
        for e in c.env_from.iter().flatten() {
            if let Some(r) = e.config_map_ref.as_ref() {
                add(&r.name, r.optional);
            }
        }
    }
    for v in spec.volumes.iter().flatten() {
        if let Some(r) = v.config_map.as_ref() {
            add(&r.name, r.optional);
        }
    }
    refs
}

/// The ConfigMaps `spec` references, from namespace `ns` only. Fails on a missing
/// ConfigMap unless every reference to it is optional.
pub async fn resolve_configmaps(
    db: &SqlitePool,
    spec: Option<&PodSpec>,
    ns: &str,
) -> Result<Vec<ConfigMap>, Box<dyn Error>> {
    let Some(spec) = spec else {
        return Ok(vec![]);
    };
    let mut found = vec![];
    for (name, optional) in configmap_refs(spec) {
        match get_resource(db, &ResourceType::ConfigMap, &name, ns).await? {
            Some(r) => found.push(serde_json::from_value(r.manifest)?),
            None if optional => {}
            None => {
                return Err(anyhow!("configmap {:?} not found in namespace {:?}", name, ns).into());
            }
        }
    }
    Ok(found)
}

/// ConfigMaps written out for one `podman kube play`, in a fresh 0700 directory that is
/// removed when this is dropped, whether the play succeeded or not (design D2).
pub struct ConfigMapFiles {
    dir: Option<PathBuf>,
    files: Vec<String>,
}

impl ConfigMapFiles {
    /// Writes each ConfigMap to its own file under `base`. Nothing is created when there
    /// are none.
    pub fn write(base: &Path, configmaps: &[ConfigMap]) -> Result<Self, Box<dyn Error>> {
        if configmaps.is_empty() {
            return Ok(ConfigMapFiles {
                dir: None,
                files: vec![],
            });
        }
        let dir = base.join(format!("skate-cm-{}", uuid::Uuid::new_v4()));
        DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| anyhow!(e).context(format!("failed to create {}", dir.display())))?;
        // from here on, Drop cleans the directory up
        let mut out = ConfigMapFiles {
            dir: Some(dir.clone()),
            files: vec![],
        };
        for (i, cm) in configmaps.iter().enumerate() {
            // podman matches refs against metadata.name, which is the unqualified name
            let path = dir.join(format!("{}.yaml", i));
            std::fs::write(&path, serde_yaml::to_string(cm)?)
                .map_err(|e| anyhow!(e).context(format!("failed to write {}", path.display())))?;
            out.files.push(path.to_string_lossy().to_string());
        }
        Ok(out)
    }

    /// `--configmap <file>` for each ConfigMap.
    pub fn args(&self) -> Vec<String> {
        self.files
            .iter()
            .flat_map(|f| ["--configmap".to_string(), f.clone()])
            .collect()
    }

    #[cfg(test)]
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }
}

impl Drop for ConfigMapFiles {
    fn drop(&mut self) {
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supported_resources::SupportedResources;
    use crate::test_helpers::deps::TestDeps;
    use k8s_openapi::api::core::v1::Pod;

    fn configmap(name: &str, ns: &str, value: &str) -> ConfigMap {
        let yaml = format!(
            "apiVersion: v1\nkind: ConfigMap\nmetadata: {{name: {name}, namespace: {ns}}}\ndata: {{KEY: {value}}}\n"
        );
        let v: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let SupportedResources::ConfigMap(c) =
            SupportedResources::try_from(&v).unwrap().fixup().unwrap()
        else {
            unreachable!()
        };
        c
    }

    fn spec(yaml: &str) -> PodSpec {
        serde_yaml::from_str::<Pod>(&format!(
            "apiVersion: v1\nkind: Pod\nmetadata: {{name: p}}\nspec:\n{}",
            yaml
        ))
        .unwrap()
        .spec
        .unwrap()
    }

    const ALL_FORMS: &str = r#"
  containers:
  - name: app
    image: busybox
    env:
    - name: A
      valueFrom: {configMapKeyRef: {name: env-key, key: KEY}}
    envFrom:
    - configMapRef: {name: env-from}
  initContainers:
  - name: init
    image: busybox
    envFrom:
    - configMapRef: {name: init-from, optional: true}
  volumes:
  - name: conf
    configMap: {name: vol}
"#;

    #[test]
    fn refs_cover_every_form() {
        let refs = configmap_refs(&spec(ALL_FORMS));
        assert_eq!(
            refs,
            BTreeMap::from([
                ("env-from".to_string(), false),
                ("env-key".to_string(), false),
                ("init-from".to_string(), true),
                ("vol".to_string(), false),
            ])
        );
    }

    #[test]
    fn a_required_ref_wins_over_an_optional_one() {
        let refs = configmap_refs(&spec(
            "  containers:\n  - name: a\n    image: b\n    envFrom:\n    - configMapRef: {name: c, optional: true}\n  volumes:\n  - name: v\n    configMap: {name: c}\n",
        ));
        assert_eq!(refs, BTreeMap::from([("c".to_string(), false)]));
    }

    #[tokio::test]
    async fn apply_and_delete_store_the_record_without_podman() {
        let deps = TestDeps::new(None).await;
        let ctrl = ConfigMapController::new(deps.db.clone());
        let cm = configmap("conf", "web", "a");
        ctrl.apply(&cm).await.unwrap();
        let stored = get_resource(&deps.db, &ResourceType::ConfigMap, "conf", "web")
            .await
            .unwrap()
            .expect("record");
        assert!(stored.manifest.to_string().contains("\"KEY\":\"a\""));
        ctrl.delete(&cm).await.unwrap();
        assert!(
            get_resource(&deps.db, &ResourceType::ConfigMap, "conf", "web")
                .await
                .unwrap()
                .is_none()
        );
        assert!(deps.exec.calls().is_empty());
    }

    #[tokio::test]
    async fn resolves_only_from_the_pods_namespace() {
        let deps = TestDeps::new(None).await;
        let ctrl = ConfigMapController::new(deps.db.clone());
        ctrl.apply(&configmap("conf", "a", "from-a")).await.unwrap();
        ctrl.apply(&configmap("conf", "b", "from-b")).await.unwrap();
        ctrl.apply(&configmap("only-b", "b", "x")).await.unwrap();

        let uses = |name: &str| {
            spec(&format!(
                "  containers:\n  - name: a\n    image: b\n    envFrom:\n    - configMapRef: {{name: {name}}}\n"
            ))
        };
        let got = resolve_configmaps(&deps.db, Some(&uses("conf")), "a")
            .await
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].data.as_ref().unwrap()["KEY"], "from-a");

        let err = resolve_configmaps(&deps.db, Some(&uses("only-b")), "a")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"only-b\""), "{err}");
        assert!(err.contains("namespace \"a\""), "{err}");
    }

    #[tokio::test]
    async fn missing_optional_is_skipped_and_missing_required_fails() {
        let deps = TestDeps::new(None).await;
        let optional = spec(
            "  containers:\n  - name: a\n    image: b\n    envFrom:\n    - configMapRef: {name: nope, optional: true}\n",
        );
        assert!(
            resolve_configmaps(&deps.db, Some(&optional), "web")
                .await
                .unwrap()
                .is_empty()
        );
        let err = resolve_configmaps(&deps.db, Some(&spec(ALL_FORMS)), "web")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not found in namespace \"web\""), "{err}");
    }

    #[test]
    fn files_are_written_privately_and_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        let base = crate::test_helpers::tempdir::TempDir::new();
        let files = ConfigMapFiles::write(base.path(), &[configmap("conf", "web", "v1")]).unwrap();
        let dir = files.dir().unwrap().to_path_buf();
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let args = files.args();
        assert_eq!(args[0], "--configmap");
        let written = std::fs::read_to_string(&args[1]).unwrap();
        assert!(written.contains("kind: ConfigMap"), "{written}");
        assert!(written.contains("name: conf\n"), "{written}");
        drop(files);
        assert!(!dir.exists());

        let none = ConfigMapFiles::write(base.path(), &[]).unwrap();
        assert!(none.args().is_empty() && none.dir().is_none());
    }
}
