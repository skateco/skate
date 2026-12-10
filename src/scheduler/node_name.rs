use crate::scheduler::plugins::{Filter, Plugin};
use crate::state::state::NodeState;
use k8s_openapi::api::core::v1::Pod;

pub(crate) struct NodeNameFilter {}

impl Plugin for NodeNameFilter {
    fn name(&self) -> &'static str {
        "NodeNameFilter"
    }
}

impl Filter for NodeNameFilter {
    fn filter(&self, pod: &Pod, node: &NodeState) -> Result<(), String> {
        if !fits(pod, node) {
            let wanted = pod.spec.as_ref().and_then(|s| s.node_name.as_deref());
            return Err(format!(
                "pod must run on node {}",
                wanted.unwrap_or_default()
            ));
        }
        Ok(())
    }
}

pub fn fits(pod: &Pod, node: &NodeState) -> bool {
    let def = "".to_string();
    let node_name = pod
        .spec
        .as_ref()
        .and_then(|spec| spec.node_name.as_ref())
        .unwrap_or(&def);

    node_name.len() == 0 || node_name == &node.node_name
}
