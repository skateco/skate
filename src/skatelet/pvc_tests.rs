//! Node-side PVC record and volume lifecycle (openspec add-local-storage-class D6).

use crate::skatelet::apply::apply_supported_resource;
use crate::skatelet::database::resource::{ResourceType, get_resource};
use crate::skatelet::delete::{DeleteArgs, Deleter};
use crate::supported_resources::SupportedResources;
use crate::test_helpers::deps::TestDeps;
use crate::test_helpers::exec::RecordingExec;

fn resource(yaml: &str) -> SupportedResources {
    let v: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
    SupportedResources::try_from(&v).unwrap().fixup().unwrap()
}

const PVC: &str = "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata:\n  name: data\n  namespace: web\n  annotations: {skate.io/uid-base: \"102400000\", skate.io/home-node: node-1}\nspec: {storageClassName: skate-local}\n";

async fn deps_with_pvc(responses: &[&str]) -> TestDeps {
    let mut deps = TestDeps::new(None).await;
    apply_supported_resource(deps.clone(), &resource(PVC))
        .await
        .unwrap();
    // recorded, nothing created in podman yet
    assert!(deps.exec.calls().is_empty(), "{:?}", deps.exec.calls());
    deps.exec = RecordingExec::with_responses(responses);
    deps
}

async fn stored(deps: &TestDeps) -> bool {
    get_resource(
        &deps.db,
        &ResourceType::PersistentVolumeClaim,
        "data",
        "web",
    )
    .await
    .unwrap()
    .is_some()
}

#[tokio::test]
async fn pvc_record_is_stored_and_listed() {
    let deps = deps_with_pvc(&[]).await;
    let r = get_resource(
        &deps.db,
        &ResourceType::PersistentVolumeClaim,
        "data",
        "web",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        r.manifest["metadata"]["annotations"]["skate.io/home-node"],
        "node-1"
    );
    let items: Vec<crate::object_list_item::ObjectListItem> =
        crate::skatelet::database::resource::list_resources(&deps.db)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.try_into().unwrap())
            .collect();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].resource_type, ResourceType::PersistentVolumeClaim);
}

#[tokio::test]
async fn deleting_a_pvc_removes_its_volumes_and_record() {
    let deps = deps_with_pvc(&["skate-web_data_0\nskate-web_data_1\n"]).await;
    Deleter { deps: deps.clone() }
        .delete(DeleteArgs::named("persistentvolumeclaim", "data", "web").unwrap())
        .await
        .unwrap();
    assert_eq!(
        deps.exec.calls(),
        [
            "podman volume ls --filter label=skate.io/namespace=web --filter label=skate.io/claim=data --format {{.Name}}",
            "podman volume rm skate-web_data_0",
            "podman volume rm skate-web_data_1",
        ]
    );
    assert!(!stored(&deps).await);
}

#[tokio::test]
async fn a_volume_podman_refuses_to_remove_keeps_the_record() {
    let mut deps = deps_with_pvc(&[]).await;
    deps.exec = RecordingExec::with_responses(&["skate-web_data\n"])
        .fail_on("podman volume rm skate-web_data");
    let r = Deleter { deps: deps.clone() }
        .delete(DeleteArgs::named("persistentvolumeclaim", "data", "web").unwrap())
        .await;
    assert!(r.is_err());
    assert!(stored(&deps).await);
}

#[tokio::test]
async fn deleting_a_namespace_deletes_its_pvcs() {
    // no pods, no secrets, then the PVC's volumes
    let deps = deps_with_pvc(&["", "", "skate-web_data\n"]).await;
    Deleter { deps: deps.clone() }
        .delete(DeleteArgs::named("namespace", "web", "web").unwrap())
        .await
        .unwrap();
    assert!(
        deps.exec
            .calls()
            .contains(&"podman volume rm skate-web_data".to_string()),
        "{:?}",
        deps.exec.calls()
    );
    assert!(!stored(&deps).await);
}

#[tokio::test]
async fn deleting_a_namespace_removes_statefulset_pods_before_volumes() {
    let mut deps = deps_with_pvc(&[]).await;
    deps.policy =
        Some(crate::admission::Policy::parse("version: 1\ndefaults: {}\n", "test").unwrap());
    let sts = resource(&crate::test_helpers::objects::statefulset_yaml(
        "db", "web", 2, "",
    ));
    apply_supported_resource(deps.clone(), &sts).await.unwrap();
    deps.exec = RecordingExec::with_responses(&[]);
    Deleter { deps: deps.clone() }
        .delete(DeleteArgs::named("namespace", "web", "web").unwrap())
        .await
        .unwrap();
    let calls = deps.exec.calls();
    let at = |needle: &str| {
        calls
            .iter()
            .position(|c| c.contains(needle))
            .unwrap_or_else(|| panic!("no {needle}: {calls:?}"))
    };
    assert!(
        at("label=skate.io/statefulset=db") < at("label=skate.io/claim=data"),
        "{calls:?}"
    );
    assert!(
        get_resource(&deps.db, &ResourceType::StatefulSet, "db", "web")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn deleting_a_deployment_or_pod_keeps_volumes() {
    let deps = deps_with_pvc(&["pod-a\npod-b\n"]).await;
    Deleter { deps: deps.clone() }
        .delete(DeleteArgs::named("deployment", "db", "web").unwrap())
        .await
        .unwrap();
    crate::controllers::pod::PodController::new(Box::new(deps.exec.clone()))
        .delete(
            &serde_yaml::from_str(
                "apiVersion: v1\nkind: Pod\nmetadata: {name: app.web, namespace: web}\n",
            )
            .unwrap(),
            None,
        )
        .unwrap();
    let calls = deps.exec.calls();
    assert!(
        calls.iter().any(|c| c.starts_with("podman pod rm")),
        "{calls:?}"
    );
    assert!(!calls.iter().any(|c| c.contains("volume")), "{calls:?}");
    assert!(stored(&deps).await);
}

#[tokio::test]
async fn a_pvc_taking_another_owners_uid_base_is_refused() {
    let deps = TestDeps::new(None).await;
    let owned = |name: &str, owner: &str| {
        resource(&format!(
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata:\n  name: {name}\n  namespace: web\n  annotations: {{skate.io/uid-base: \"102400000\", skate.io/uid-owner: {owner}}}\nspec: {{storageClassName: skate-local}}\n"
        ))
    };
    apply_supported_resource(deps.clone(), &owned("a", "web/a"))
        .await
        .unwrap();
    // a sibling a pod mounts with `a` shares its block
    apply_supported_resource(deps.clone(), &owned("b", "web/a"))
        .await
        .unwrap();
    // an apply that raced for the same free block is refused, and nothing is stored
    let err = apply_supported_resource(deps.clone(), &owned("c", "web/c"))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("already has it"), "{err}");
    assert!(
        get_resource(&deps.db, &ResourceType::PersistentVolumeClaim, "c", "web")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn deleting_a_statefulset_by_name_removes_its_pods_and_record() {
    let mut deps = deps_with_pvc(&[]).await;
    deps.policy =
        Some(crate::admission::Policy::parse("version: 1\ndefaults: {}\n", "test").unwrap());
    let sts = resource(&crate::test_helpers::objects::statefulset_yaml(
        "db", "web", 2, "",
    ));
    apply_supported_resource(deps.clone(), &sts).await.unwrap();
    deps.exec = RecordingExec::with_responses(&[]);
    Deleter { deps: deps.clone() }
        .delete(DeleteArgs::named("statefulset", "db", "web").unwrap())
        .await
        .unwrap();
    let calls = deps.exec.calls();
    assert!(
        calls
            .iter()
            .any(|c| c.contains("label=skate.io/statefulset=db")),
        "{calls:?}"
    );
    assert!(
        get_resource(&deps.db, &ResourceType::StatefulSet, "db", "web")
            .await
            .unwrap()
            .is_none()
    );
}
