//! The cluster write lease: commands that change the cluster hold it on every node they
//! connected to, so no two of them plan from the same state (openspec change
//! `cluster-write-lease`, design D2 and D3).
use crate::gateway_session::{HeldLease, LeaseOutcome};
use crate::node_client::NodeClients;
use anyhow::anyhow;
use itertools::Itertools;
use std::error::Error;
use std::time::Duration;
use tokio::time::Instant;

/// How long a command waits for a lease someone else holds.
pub(crate) const LEASE_WAIT: Duration = Duration::from_secs(120);
/// How long it waits between attempts.
const LEASE_RETRY: Duration = Duration::from_secs(2);

/// The lease on every node of a command. Dropping it releases them all without waiting;
/// [`WriteLease::release`] waits until they're free, for a command that takes the lease
/// again.
pub struct WriteLease {
    held: Vec<(String, HeldLease)>,
}

/// Tells whether a [`WriteLease`] still holds every node: a command checks it before each
/// step, so it stops rather than carry on unprotected after losing a node's session.
#[derive(Clone, Default)]
pub struct LeaseWatch {
    lost: Vec<(String, std::sync::Arc<std::sync::atomic::AtomicBool>)>,
}

impl LeaseWatch {
    /// A watch whose lease on `node` is already lost.
    #[cfg(test)]
    pub(crate) fn lost_on(node: &str) -> Self {
        LeaseWatch {
            lost: vec![(
                node.to_string(),
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            )],
        }
    }

    /// An error naming the first node whose lease was lost, if any.
    pub fn check(&self) -> Result<(), String> {
        match self
            .lost
            .iter()
            .find(|(_, l)| l.load(std::sync::atomic::Ordering::SeqCst))
        {
            Some((node, _)) => Err(format!(
                "lost the cluster write lease on {} (its session ended), so the rest wasn't run; run the command again",
                node
            )),
            None => Ok(()),
        }
    }
}

impl WriteLease {
    /// Takes the lease on every node of `conns` for `command`, waiting up to
    /// [`LEASE_WAIT`] for another holder to finish.
    pub async fn acquire(conns: &NodeClients, command: &str) -> Result<WriteLease, Box<dyn Error>> {
        Self::acquire_within(conns, command, LEASE_WAIT, LEASE_RETRY).await
    }

    /// Gives the lease back on every node and waits until each is free.
    pub async fn release(self) {
        futures::future::join_all(self.held.into_iter().map(|(_, h)| h.release())).await;
    }

    /// A watch on this lease, for the steps that run under it.
    pub fn watch(&self) -> LeaseWatch {
        LeaseWatch {
            lost: self
                .held
                .iter()
                .map(|(node, h)| (node.clone(), h.lost_flag()))
                .collect(),
        }
    }

    /// The lease, or none for a dry run, which changes nothing and so needn't wait or
    /// hold anyone else up.
    pub async fn unless_dry_run(
        conns: &NodeClients,
        command: &str,
        dry_run: bool,
    ) -> Result<Option<WriteLease>, Box<dyn Error>> {
        match dry_run {
            true => Ok(None),
            false => Self::acquire(conns, command).await.map(Some),
        }
    }

    /// Nodes are taken in name order, so two commands contend on the first node they
    /// share rather than each holding some of what the other needs. A busy node gives
    /// back everything held so far before waiting.
    pub(crate) async fn acquire_within(
        conns: &NodeClients,
        command: &str,
        wait: Duration,
        retry: Duration,
    ) -> Result<WriteLease, Box<dyn Error>> {
        let start = Instant::now();
        let order = conns
            .clients
            .iter()
            .sorted_by_key(|c| c.node_name())
            .collect_vec();
        let mut told = false;
        loop {
            let mut held = vec![];
            let mut busy = None;
            for client in &order {
                let outcome = client.take_write_lease(command).await.map_err(|e| {
                    anyhow!(
                        "failed to take the cluster write lease on {}: {}",
                        client.node_name(),
                        e
                    )
                })?;
                match outcome {
                    LeaseOutcome::Held(h) => held.push((client.node_name(), h)),
                    LeaseOutcome::Busy(holder) => {
                        busy = Some((client.node_name(), holder));
                        break;
                    }
                }
            }
            let Some((node, holder)) = busy else {
                return Ok(WriteLease { held });
            };
            futures::future::join_all(held.into_iter().map(|(_, h)| h.release())).await;
            let who = holder
                .map(|h| h.to_string())
                .unwrap_or_else(|| "another command".to_string());
            if start.elapsed() + retry > wait {
                return Err(anyhow!(
                    "the cluster write lease on {} is held by {}; gave up after {} s. Try again once it finishes",
                    node,
                    who,
                    wait.as_secs()
                )
                .into());
            }
            if !told {
                eprintln!(
                    "waiting for the cluster write lease, held on {} by {}",
                    node, who
                );
                told = true;
            }
            tokio::time::sleep(retry).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_client::NodeClient;
    use crate::skatelet::protocol::LeaseHolder;
    use crate::test_helpers::ssh_mocks::MockNodeClient;

    fn holder() -> LeaseHolder {
        LeaseHolder {
            deployer: "ci".into(),
            command: "skate apply".into(),
            since: "2026-12-11T21:00:00+01:00".into(),
        }
    }

    fn clients(nodes: &[MockNodeClient]) -> NodeClients {
        NodeClients {
            clients: nodes
                .iter()
                .map(|n| Box::new(n.clone()) as Box<dyn NodeClient>)
                .collect(),
        }
    }

    fn leases(node: &MockNodeClient) -> usize {
        node.calls()
            .iter()
            .filter(|(op, _)| op == "take_write_lease")
            .count()
    }

    #[tokio::test]
    async fn takes_every_node() {
        let a = MockNodeClient::new("node-a");
        let b = MockNodeClient::new("node-b");
        WriteLease::acquire(&clients(&[a.clone(), b.clone()]), "skate apply")
            .await
            .unwrap();
        for n in [&a, &b] {
            assert_eq!(
                n.calls(),
                vec![("take_write_lease".to_string(), "skate apply".to_string())]
            );
        }
    }

    /// node-a comes first by name though it's listed second: while it's busy, node-b
    /// isn't asked at all.
    #[tokio::test(start_paused = true)]
    async fn nodes_are_taken_in_name_order() {
        let a = MockNodeClient::new("node-a").with_lease_busy(holder(), 1);
        let b = MockNodeClient::new("node-b");
        WriteLease::acquire_within(
            &clients(&[b.clone(), a.clone()]),
            "skate apply",
            LEASE_WAIT,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(leases(&a), 2);
        assert_eq!(leases(&b), 1);
    }

    /// A busy node gives back the nodes before it and the whole set is tried again.
    #[tokio::test(start_paused = true)]
    async fn busy_node_waits_and_retries_from_the_start() {
        let a = MockNodeClient::new("node-a");
        let b = MockNodeClient::new("node-b").with_lease_busy(holder(), 2);
        let conns = clients(&[a.clone(), b.clone()]);
        WriteLease::acquire_within(&conns, "skate delete", LEASE_WAIT, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(leases(&a), 3);
        assert_eq!(leases(&b), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_naming_the_holder() {
        let a = MockNodeClient::new("node-a").with_lease_busy(holder(), 1000);
        let conns = clients(std::slice::from_ref(&a));
        let err = WriteLease::acquire_within(
            &conns,
            "skate apply",
            Duration::from_secs(10),
            Duration::from_secs(2),
        )
        .await
        .err()
        .unwrap()
        .to_string();
        assert!(
            err.contains("held by ci (skate apply) since 2026-12-11T21:00:00+01:00"),
            "{}",
            err
        );
        assert!(err.contains("gave up after 10 s"), "{}", err);
        assert!(leases(&a) <= 6, "{}", leases(&a));
    }

    #[tokio::test]
    async fn a_node_that_fails_fails_the_command() {
        let a = MockNodeClient::new("node-a")
            .with_lease_error("protocol version mismatch: client 3, gateway 2");
        let err = WriteLease::acquire(&clients(&[a]), "skate apply")
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("node-a"), "{}", err);
        assert!(err.contains("protocol version mismatch"), "{}", err);
    }
}
