use crate::scheduler::plugins::{Filter, Plugin};
use crate::state::state::{NodeState, NodeStatus};
use crate::util::SkateLabels;
use k8s_openapi::api::core::v1::Pod;

pub(crate) struct UnschedulableFilter {}

/// Whether `pod` is one of a DaemonSet's, which `plan_daemonset` labels.
pub(crate) fn is_daemonset_pod(pod: &Pod) -> bool {
    pod.metadata
        .labels
        .as_ref()
        .is_some_and(|l| l.contains_key(&SkateLabels::Daemonset.to_string()))
}

impl Plugin for UnschedulableFilter {
    fn name(&self) -> &'static str {
        "UnschedulableFilter"
    }
}

impl Filter for UnschedulableFilter {
    fn filter(&self, pod: &Pod, node: &NodeState) -> Result<(), String> {
        // a DaemonSet's pods tolerate a cordon, as in Kubernetes
        if is_daemonset_pod(pod) && node.runs_daemonsets() {
            return Ok(());
        }
        if node.status != NodeStatus::Healthy {
            return Err(match node.runs_daemonsets() {
                true => "node is cordoned".to_string(),
                false => "node is unhealthy".to_string(),
            });
        }
        Ok(())
    }
}
