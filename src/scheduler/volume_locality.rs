//! `VolumeLocality`: scores nodes for a pod using `skate-movable` volumes by how long its
//! volumes would take to move there (openspec change `add-movable-storage-class`, D1).
use crate::scheduler::plugins::{MAX_NODE_SCORE, Plugin, Score, ScoreError};
use crate::state::state::NodeState;
use k8s_openapi::api::core::v1::Pod;
use std::collections::BTreeMap;

/// The rate assumed for a move between two nodes before one has been measured: below
/// what the slowest measured link (2.4 MiB/s, a 2.4 GHz USB Wi-Fi dongle) did, so an
/// unmeasured move looks costly and pods favour staying put.
pub(crate) const DEFAULT_MOVE_RATE: u64 = 2 * 1024 * 1024;

/// The size assumed for a volume whose PVC requests none.
pub(crate) const DEFAULT_VOLUME_SIZE: u64 = 1024 * 1024 * 1024;

/// Seconds of estimated move time that cost one point: a ten-minute move costs the
/// whole [`MAX_NODE_SCORE`].
pub(crate) const SECS_PER_POINT: u64 = 6;

/// Estimated seconds to move `size` bytes at `rate` bytes per second, rounded up.
pub(crate) fn estimate_secs(size: u64, rate: u64) -> u64 {
    size.div_ceil(rate.max(1))
}

pub(crate) struct VolumeLocality {
    /// The node holding the volumes.
    pub home: String,
    /// The total size of the volumes, in bytes.
    pub size: u64,
    /// Measured rates from `home` in bytes per second, by target node.
    pub rates: BTreeMap<String, u64>,
}

impl VolumeLocality {
    pub(crate) fn rate_to(&self, node: &str) -> u64 {
        self.rates
            .get(node)
            .copied()
            .filter(|r| *r > 0)
            .unwrap_or(DEFAULT_MOVE_RATE)
    }

    /// Estimated seconds to move the volumes to `node`; zero for the home node.
    pub(crate) fn estimate_to(&self, node: &str) -> u64 {
        if node == self.home {
            0
        } else {
            estimate_secs(self.size, self.rate_to(node))
        }
    }
}

impl Plugin for VolumeLocality {
    fn name(&self) -> &'static str {
        "VolumeLocality"
    }
}

impl Score for VolumeLocality {
    fn score(&self, _: &Pod, node: &NodeState) -> Result<u64, ScoreError> {
        let penalty = self
            .estimate_to(&node.node_name)
            .div_ceil(SECS_PER_POINT)
            .min(MAX_NODE_SCORE);
        Ok(MAX_NODE_SCORE - penalty)
    }

    /// Scores are absolute: the penalty is the move time, not a rank among nodes.
    fn normalize_scores(&self, _: &mut BTreeMap<String, u64>) -> Result<(), ScoreError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::objects::node_state;

    const MIB: u64 = 1024 * 1024;

    fn scores(plugin: &VolumeLocality, nodes: &[&str]) -> BTreeMap<String, u64> {
        let pod = Pod::default();
        let mut out: BTreeMap<String, u64> = nodes
            .iter()
            .map(|n| (n.to_string(), plugin.score(&pod, &node_state(n)).unwrap()))
            .collect();
        plugin.normalize_scores(&mut out).unwrap();
        out
    }

    #[test]
    fn home_node_gets_full_points() {
        let p = VolumeLocality {
            home: "slop".into(),
            size: 100 * 1024 * MIB,
            rates: BTreeMap::new(),
        };
        assert_eq!(scores(&p, &["slop"])["slop"], MAX_NODE_SCORE);
    }

    #[test]
    fn other_nodes_lose_points_by_estimated_move_time() {
        // 120 MiB at the default 2 MiB/s: 60s, 10 points
        let p = VolumeLocality {
            home: "slop".into(),
            size: 120 * MIB,
            rates: BTreeMap::new(),
        };
        let s = scores(&p, &["slop", "slim"]);
        assert_eq!(s["slop"], 100);
        assert_eq!(s["slim"], 90);
    }

    #[test]
    fn a_measured_rate_replaces_the_default() {
        // 1 GiB: 512s by default, ~9s at a measured 110 MiB/s
        let p = VolumeLocality {
            home: "slop".into(),
            size: 1024 * MIB,
            rates: BTreeMap::from([("slim".into(), 110 * MIB)]),
        };
        let s = scores(&p, &["slop", "slim", "flim"]);
        assert_eq!(p.estimate_to("slim"), 10);
        assert_eq!(s["slim"], 98);
        assert_eq!(p.estimate_to("flim"), 512);
        assert_eq!(s["flim"], 14);
    }

    #[test]
    fn penalty_is_capped_and_scores_are_not_normalized() {
        let p = VolumeLocality {
            home: "slop".into(),
            size: 1024 * 1024 * MIB,
            rates: BTreeMap::new(),
        };
        let s = scores(&p, &["slop", "slim"]);
        assert_eq!(s["slim"], 0);
        assert_eq!(s["slop"], 100);
        // an empty volume costs nothing to move
        let empty = VolumeLocality {
            home: "slop".into(),
            size: 0,
            rates: BTreeMap::new(),
        };
        assert_eq!(scores(&empty, &["slim"])["slim"], 100);
    }
}
