use crate::node_client::NodeClients;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::ObjectRef;
use crate::state::state::ClusterState;
use crate::util::NamespacedName;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Settled {
    pub deleted: Vec<String>,
    pub forgotten: usize,
    pub errors: Vec<String>,
}

pub(crate) async fn settle(
    conns: &NodeClients,
    state: &ClusterState,
    kinds: &[ResourceType],
    keep: &[(ResourceType, NamespacedName)],
    blocked_namespaces: &BTreeSet<String>,
) -> Settled {
    let mut settled = Settled::default();
    let mut unfinished = vec![];

    for copy in state.deleted_copies(kinds, None) {
        let kind = copy.object.resource_type.clone();
        let name = copy.object.name.clone();
        if kind == ResourceType::Namespace || blocked_namespaces.contains(&name.namespace) {
            continue;
        }
        if keep.iter().any(|(k, n)| *k == kind && *n == name) {
            unfinished.push((kind, name));
            continue;
        }
        let mut finished = true;
        for node in &copy.nodes {
            let Some(conn) = conns.find(&node.node_name) else {
                finished = false;
                continue;
            };
            let result = conn
                .remove_resource(
                    kind.clone(),
                    &name.name,
                    &name.namespace,
                    Some(copy.tombstone.generation),
                )
                .await
                .map(|_| ())
                .map_err(|e| e.to_string());
            match result {
                Ok(()) => settled.deleted.push(format!(
                    "{} - deleted {} {}, which was deleted while the node was away",
                    node.node_name, kind, name
                )),
                Err(e) => {
                    finished = false;
                    settled.errors.push(format!(
                        "{} - failed to finish deleting {} {}: {}",
                        node.node_name, kind, name, e
                    ));
                }
            }
        }
        if !finished {
            unfinished.push((kind, name));
        }
    }

    let every_node = !state.nodes.is_empty()
        && state
            .nodes
            .iter()
            .all(|n| n.host_info.is_some() && conns.find(&n.node_name).is_some());
    if !every_node {
        return settled;
    }

    let mut forget: BTreeMap<String, Vec<ObjectRef>> = BTreeMap::new();
    for node in &state.nodes {
        let Some(si) = node.host_info.as_ref().and_then(|h| h.system_info.as_ref()) else {
            continue;
        };
        for t in &si.tombstones {
            if t.resource_type == ResourceType::Namespace
                || blocked_namespaces.contains(&t.namespace)
            {
                continue;
            }
            if !(kinds.is_empty() || kinds.contains(&t.resource_type)) {
                continue;
            }
            let name = NamespacedName::new(&t.name, &t.namespace);
            if unfinished
                .iter()
                .any(|(k, n)| *k == t.resource_type && *n == name)
            {
                continue;
            }
            forget
                .entry(node.node_name.clone())
                .or_default()
                .push(ObjectRef {
                    kind: t.resource_type.to_string(),
                    namespace: t.namespace.clone(),
                    name: t.name.clone(),
                });
        }
    }

    for (node, objects) in forget {
        let result = match conns.find(&node) {
            Some(conn) => conn
                .forget_tombstones(&objects)
                .await
                .map_err(|e| e.to_string()),
            None => Err(format!("no connection to node {}", node)),
        };
        match result {
            Ok(()) => settled.forgotten += objects.len(),
            Err(e) => settled.errors.push(e),
        }
    }
    settled
}

pub(crate) fn report(settled: &Settled) {
    for line in &settled.deleted {
        println!("{}", line);
    }
    for e in &settled.errors {
        eprintln!("WARNING: {}", e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_client::NodeClient;
    use crate::object_list_item::ObjectListItem;
    use crate::skatelet::database::tombstone::Tombstone;
    use crate::state::state::NodeState;
    use crate::test_helpers::objects::node_state;
    use crate::test_helpers::ssh_mocks::MockNodeClient;

    fn holding(mut node: NodeState, generation: i64, tombstone: Option<i64>) -> NodeState {
        let si = node
            .host_info
            .as_mut()
            .and_then(|h| h.system_info.as_mut())
            .unwrap();
        if generation > 0 {
            si.resources.push(ObjectListItem {
                name: "cfg.web".into(),
                resource_type: ResourceType::ConfigMap,
                generation,
                manifest_hash: "h".to_string(),
                ..Default::default()
            });
        }
        if let Some(generation) = tombstone {
            si.tombstones.push(Tombstone {
                resource_type: ResourceType::ConfigMap,
                namespace: "web".to_string(),
                name: "cfg".to_string(),
                generation,
                deleted_at: chrono::Utc::now(),
                deleted_by: "ci".to_string(),
            });
        }
        node
    }

    fn state(nodes: Vec<NodeState>) -> ClusterState {
        ClusterState {
            cluster_name: "c".to_string(),
            nodes,
            ..Default::default()
        }
    }

    fn conns(clients: &[MockNodeClient]) -> NodeClients {
        NodeClients {
            clients: clients
                .iter()
                .map(|c| Box::new(c.clone()) as Box<dyn NodeClient>)
                .collect(),
        }
    }

    #[tokio::test]
    async fn a_returning_node_finishes_the_delete_and_the_tombstones_are_forgotten() {
        let clients = [MockNodeClient::new("n1"), MockNodeClient::new("n3")];
        let s = state(vec![
            holding(node_state("n1"), 0, Some(6)),
            holding(node_state("n3"), 5, None),
        ]);
        let settled = settle(&conns(&clients), &s, &[], &[], &BTreeSet::new()).await;
        assert!(settled.errors.is_empty(), "{:?}", settled.errors);
        assert_eq!(settled.deleted.len(), 1);
        assert_eq!(settled.forgotten, 1);
        assert_eq!(
            clients[1].calls(),
            vec![(
                "remove_resource".to_string(),
                "configmap cfg web tombstone=6".to_string()
            )]
        );
        assert_eq!(
            clients[0].calls(),
            vec![(
                "forget_tombstones".to_string(),
                "configmap cfg web".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn tombstones_are_kept_while_a_node_is_away() {
        let clients = [MockNodeClient::new("n1")];
        let mut away = node_state("n3");
        away.host_info = None;
        let s = state(vec![holding(node_state("n1"), 0, Some(6)), away]);
        let settled = settle(&conns(&clients), &s, &[], &[], &BTreeSet::new()).await;
        assert_eq!(settled, Settled::default());
        assert!(clients[0].calls().is_empty());
    }

    #[tokio::test]
    async fn an_object_being_applied_is_neither_deleted_nor_forgotten() {
        let clients = [MockNodeClient::new("n1"), MockNodeClient::new("n3")];
        let s = state(vec![
            holding(node_state("n1"), 0, Some(6)),
            holding(node_state("n3"), 5, None),
        ]);
        let keep = [(ResourceType::ConfigMap, NamespacedName::new("cfg", "web"))];
        let settled = settle(
            &conns(&clients),
            &s,
            &[ResourceType::ConfigMap],
            &keep,
            &BTreeSet::new(),
        )
        .await;
        assert_eq!(settled, Settled::default());
        assert!(clients.iter().all(|c| c.calls().is_empty()));
    }

    #[tokio::test]
    async fn a_failed_delete_keeps_the_tombstone() {
        let clients = [
            MockNodeClient::new("n1"),
            MockNodeClient::new("n3").failing_remove("podman exploded"),
        ];
        let s = state(vec![
            holding(node_state("n1"), 0, Some(6)),
            holding(node_state("n3"), 5, None),
        ]);
        let settled = settle(&conns(&clients), &s, &[], &[], &BTreeSet::new()).await;
        assert_eq!(settled.forgotten, 0);
        assert!(
            settled.errors[0].contains("podman exploded"),
            "{:?}",
            settled.errors
        );
        assert!(clients[0].calls().is_empty());
    }
}
