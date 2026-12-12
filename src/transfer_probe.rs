//! Probing nodes' transfer rates, so the first move of a volume is estimated from a
//! measurement rather than a guess (openspec change `add-movable-storage-class`, D1).
//!
//! Each node gets one rate: it sends [`PROBE_BYTES`] to one other node, the reference,
//! over the path a volume move takes. A move between two nodes is then estimated at the
//! slower of their rates, since a node's own link (eg Wi-Fi) is usually the bottleneck.
//! The reference is the node with the fastest rate so far, so a slow reference doesn't
//! drag every measurement down.
use crate::config::{Cluster, Config, TransferRate};
use crate::deps::SshManager;
use crate::move_signer::{DeployKeySource, MoveSigner};
use crate::node_client::NodeClients;
use crate::skatelet::protocol::{ProbeResult, Request, SendTarget, TRANSFER_PROBE_EVENT};
use crate::volume_move::{human_bytes, measured_rate};
use std::time::Duration;

/// Random data one probe sends: a second or less on wired gigabit.
pub const PROBE_BYTES: u64 = 32 * 1024 * 1024;

/// How old a rate can be before `skate upgrade node` probes the node again.
pub const PROBE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// How long the transfer of a probe may take during `skate create node` and
/// `skate upgrade node`, so a slow link doesn't hold up provisioning.
pub const NODE_SETUP_PROBE_LIMIT: Duration = Duration::from_secs(10);

/// Why a probe didn't produce a rate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    /// The transfer didn't finish within the limit, and was abandoned.
    TimedOut(Duration),
    Failed(String),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeError::TimedOut(limit) => write!(f, "took over {}s", limit.as_secs()),
            ProbeError::Failed(e) => f.write_str(e),
        }
    }
}

impl From<String> for ProbeError {
    fn from(e: String) -> Self {
        ProbeError::Failed(e)
    }
}

/// Measures how fast `source` sends to `target`, in bytes per second. With a `limit`,
/// the transfer is abandoned if it hasn't finished in that time.
pub async fn probe(
    conns: &NodeClients,
    source: &str,
    target: &str,
    limit: Option<Duration>,
) -> Result<u64, ProbeError> {
    let client = conns
        .find(source)
        .ok_or_else(|| format!("no connection to node {}", source))?;
    let endpoint = conns
        .find(target)
        .and_then(|c| c.deploy_endpoint())
        .ok_or_else(|| format!("no deploy connection details for node {}", target))?;
    let mut signer = MoveSigner::new(
        target,
        &endpoint.user,
        DeployKeySource::for_key(endpoint.key.as_deref()),
    )
    .await
    .map_err(|e| format!("the deploy key for node {}: {}", target, e))?;
    let request = Request::TransferProbe {
        target: SendTarget {
            node: target.to_string(),
            host: endpoint.host.clone(),
            port: endpoint.port,
            user: endpoint.user.clone(),
            host_key: endpoint.host_key.clone(),
        },
        keys: signer.public_keys(),
        bytes: PROBE_BYTES,
    };
    let send = client.volume_send(request, &mut signer);
    let out = match limit {
        Some(limit) => tokio::time::timeout(limit, send)
            .await
            .map_err(|_| ProbeError::TimedOut(limit))?,
        None => send.await,
    }
    .map_err(|e| e.to_string())?;
    let result: ProbeResult = out
        .events
        .iter()
        .find_map(|e| serde_json::from_value(e.get(TRANSFER_PROBE_EVENT)?.clone()).ok())
        .ok_or_else(|| format!("node {} didn't report the probe's result", source))?;
    Ok(measured_rate(
        result.bytes,
        Duration::from_millis(result.millis),
    ))
}

/// The node to probe `node` against: of the other nodes with a connection, the one with
/// the fastest rate, else the first in the config.
pub fn reference_for(cluster: &Cluster, conns: &NodeClients, node: &str) -> Option<String> {
    cluster
        .nodes
        .iter()
        .filter(|n| n.name != node && conns.find(&n.name).is_some())
        .enumerate()
        .max_by_key(|(i, n)| {
            (
                n.transfer_rate.as_ref().map(|r| r.rate).unwrap_or(0),
                std::cmp::Reverse(*i),
            )
        })
        .map(|(_, n)| n.name.clone())
}

/// Whether `node`'s rate is missing or older than `max_age`.
pub fn needs_probe(cluster: &Cluster, node: &str, max_age: Duration) -> bool {
    let Some(rate) = cluster
        .nodes
        .iter()
        .find(|n| n.name == node)
        .and_then(|n| n.transfer_rate.as_ref())
    else {
        return true;
    };
    match chrono::DateTime::parse_from_rfc3339(&rate.measured_at) {
        Ok(at) => {
            let age = chrono::Utc::now().signed_duration_since(at);
            age.to_std().map(|a| a > max_age).unwrap_or(false)
        }
        Err(_) => true,
    }
}

/// Probes each of `nodes` against its reference and records the rates in `cluster`.
/// A reference without a rate of its own gets the same one, until it's probed itself.
/// Never fails: a probe that fails is reported, and the node keeps its old rate.
/// With a `limit`, each probe's transfer is abandoned after that long.
/// Returns whether any rate changed.
pub async fn probe_nodes(
    cluster: &mut Cluster,
    conns: &NodeClients,
    nodes: &[String],
    limit: Option<Duration>,
) -> bool {
    let mut changed = false;
    for node in nodes {
        let Some(reference) = reference_for(cluster, conns, node) else {
            println!(
                "- node {}: no other reachable node to probe the transfer rate against",
                node
            );
            continue;
        };
        println!(
            "- probing node {}'s transfer rate to {} ({})...",
            node,
            reference,
            human_bytes(PROBE_BYTES)
        );
        match probe(conns, node, &reference, limit).await {
            Ok(rate) => {
                println!(
                    "{} node {} sends {}/s (to {})",
                    crate::util::CHECKBOX_EMOJI,
                    node,
                    human_bytes(rate),
                    reference
                );
                let measured = TransferRate {
                    rate,
                    reference: reference.clone(),
                    measured_at: chrono::Utc::now()
                        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                };
                for n in cluster.nodes.iter_mut() {
                    if n.name == *node || (n.name == reference && n.transfer_rate.is_none()) {
                        n.transfer_rate = Some(measured.clone());
                    }
                }
                changed = true;
            }
            Err(ProbeError::TimedOut(limit)) => println!(
                "{} probing node {}'s transfer rate to {} took over {}s; skipped. Run 'skate cluster probe-transfer --node {}' at another time to measure it.",
                crate::util::CROSS_EMOJI,
                node,
                reference,
                limit.as_secs(),
                node
            ),
            Err(e) => println!(
                "{} probing node {}'s transfer rate to {} failed: {}",
                crate::util::CROSS_EMOJI,
                node,
                reference,
                e
            ),
        }
    }
    changed
}

/// Probes `node` over deploy connections and saves its rate to the config at `path`,
/// after `skate create node` or `skate upgrade node`. Never fails: the rate is an
/// estimate, and a node without one is estimated at the default rate.
pub async fn probe_and_save(
    ssh: &dyn SshManager,
    config: &mut Config,
    path: &str,
    cluster: &mut Cluster,
    node: &str,
) {
    let (conns, _) = ssh.cluster_connect(cluster).await;
    let Some(conns) = conns else {
        println!(
            "{} no deploy connections to probe node {}'s transfer rate",
            crate::util::CROSS_EMOJI,
            node
        );
        return;
    };
    if probe_nodes(
        cluster,
        &conns,
        &[node.to_string()],
        Some(NODE_SETUP_PROBE_LIMIT),
    )
    .await
        && let Err(e) = config
            .replace_cluster(cluster)
            .and_then(|_| config.persist(Some(path.to_string())))
    {
        println!(
            "{} saving node {}'s transfer rate failed: {}",
            crate::util::CROSS_EMOJI,
            node,
            e
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Node;
    use crate::test_helpers::ssh_mocks::MockNodeClient;

    fn node(name: &str, rate: Option<u64>, at: &str) -> Node {
        Node {
            name: name.into(),
            transfer_rate: rate.map(|rate| TransferRate {
                rate,
                reference: "x".into(),
                measured_at: at.into(),
            }),
            ..Default::default()
        }
    }

    fn conns(names: &[&str]) -> NodeClients {
        NodeClients {
            clients: names
                .iter()
                .map(|n| {
                    Box::new(MockNodeClient::new(n)) as Box<dyn crate::node_client::NodeClient>
                })
                .collect(),
        }
    }

    #[test]
    fn the_reference_is_the_fastest_reachable_other_node() {
        let now = chrono::Utc::now().to_rfc3339();
        let cluster = Cluster {
            nodes: vec![
                node("a", None, ""),
                node("b", Some(10), &now),
                node("c", Some(100), &now),
                node("d", Some(1000), &now),
            ],
            ..Default::default()
        };
        // d is unreachable
        let c = conns(&["a", "b", "c"]);
        assert_eq!(reference_for(&cluster, &c, "a").as_deref(), Some("c"));
        assert_eq!(reference_for(&cluster, &c, "c").as_deref(), Some("b"));
        // none measured: the first other node
        let fresh = Cluster {
            nodes: vec![
                node("a", None, ""),
                node("b", None, ""),
                node("c", None, ""),
            ],
            ..Default::default()
        };
        assert_eq!(reference_for(&fresh, &c, "a").as_deref(), Some("b"));
        assert_eq!(reference_for(&fresh, &conns(&["a"]), "a"), None);
    }

    #[test]
    fn a_node_is_probed_again_once_its_rate_is_old() {
        let now = chrono::Utc::now().to_rfc3339();
        let old = (chrono::Utc::now() - chrono::Duration::days(8)).to_rfc3339();
        let cluster = Cluster {
            nodes: vec![
                node("new", None, ""),
                node("fresh", Some(1), &now),
                node("old", Some(1), &old),
                node("bad", Some(1), "yesterday"),
            ],
            ..Default::default()
        };
        assert!(needs_probe(&cluster, "new", PROBE_MAX_AGE));
        assert!(!needs_probe(&cluster, "fresh", PROBE_MAX_AGE));
        assert!(needs_probe(&cluster, "old", PROBE_MAX_AGE));
        assert!(needs_probe(&cluster, "bad", PROBE_MAX_AGE));
    }

    /// Conns for a source `slop` whose sends follow `script`, and a reference `slim`
    /// with a deploy key in `dir`.
    fn probe_conns(
        dir: &crate::test_helpers::tempdir::TempDir,
        script: impl FnOnce(
            crate::skatelet::protocol::SignRequest,
        ) -> crate::test_helpers::ssh_mocks::VolumeSendScript,
    ) -> (MockNodeClient, NodeClients) {
        use crate::move_signer::testing::{key_file, new_key, request};
        use crate::node_client::DeployEndpoint;
        let key = new_key(1);
        let DeployKeySource::File(path) = key_file(dir, &key) else {
            unreachable!()
        };
        let source = MockNodeClient::new("slop").with_volume_send(script(request(
            "slim",
            "skate-deploy",
            key.public_key(),
        )));
        let target = MockNodeClient::new("slim").with_deploy_endpoint(DeployEndpoint {
            host: "10.0.0.2".into(),
            port: 22,
            user: "skate-deploy".into(),
            key: Some(path.display().to_string()),
            host_key: None,
        });
        let conns = NodeClients {
            clients: vec![Box::new(source.clone()), Box::new(target)],
        };
        (source, conns)
    }

    #[tokio::test]
    async fn probe_signs_the_login_and_reads_the_rate() {
        use crate::test_helpers::ssh_mocks::VolumeSendScript;
        let dir = crate::test_helpers::tempdir::TempDir::new();
        let (source, conns) = probe_conns(&dir, |sign| VolumeSendScript {
            sign: Some(sign),
            probe: Some(ProbeResult {
                bytes: PROBE_BYTES,
                millis: 500,
            }),
            ..Default::default()
        });
        assert_eq!(
            probe(&conns, "slop", "slim", Some(NODE_SETUP_PROBE_LIMIT)).await,
            Ok(PROBE_BYTES * 2)
        );
        assert!(source.sign_replies.lock().unwrap()[0].signature.is_some());
        let sent: Request = serde_json::from_str(&source.calls()[0].1).unwrap();
        assert!(
            matches!(sent, Request::TransferProbe { bytes, ref target, .. } if bytes == PROBE_BYTES && target.node == "slim")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_transfer_times_out() {
        use crate::test_helpers::ssh_mocks::VolumeSendScript;
        let dir = crate::test_helpers::tempdir::TempDir::new();
        let (source, conns) = probe_conns(&dir, |sign| VolumeSendScript {
            sign: Some(sign),
            hang: true,
            ..Default::default()
        });
        assert_eq!(
            probe(&conns, "slop", "slim", Some(NODE_SETUP_PROBE_LIMIT)).await,
            Err(ProbeError::TimedOut(NODE_SETUP_PROBE_LIMIT))
        );
        // signing happened before the limit cut the transfer off
        assert!(source.sign_replies.lock().unwrap()[0].signature.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_timed_out_probe_leaves_the_rate_unchanged() {
        use crate::test_helpers::ssh_mocks::VolumeSendScript;
        let dir = crate::test_helpers::tempdir::TempDir::new();
        let (_, conns) = probe_conns(&dir, |sign| VolumeSendScript {
            sign: Some(sign),
            hang: true,
            ..Default::default()
        });
        let at = "2026-01-01T00:00:00Z";
        let mut cluster = Cluster {
            nodes: vec![node("slop", Some(7), at), node("slim", None, "")],
            ..Default::default()
        };
        let before = cluster.nodes.clone();
        assert!(
            !probe_nodes(
                &mut cluster,
                &conns,
                &["slop".to_string()],
                Some(NODE_SETUP_PROBE_LIMIT)
            )
            .await
        );
        assert_eq!(
            cluster
                .nodes
                .iter()
                .map(|n| n.transfer_rate.clone())
                .collect::<Vec<_>>(),
            before
                .iter()
                .map(|n| n.transfer_rate.clone())
                .collect::<Vec<_>>()
        );
    }
}
