use crate::config::{Cluster, Config};
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::gateway_session::{ChannelEvent, ExecChannel};
use crate::skate::ConfigFileArgs;
use anyhow::anyhow;
use clap::Args;
use std::io::{IsTerminal, Read};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Args)]
pub struct NodeShellArgs {
    #[command(flatten)]
    config: ConfigFileArgs,
    #[arg()]
    node_name: String,
    #[arg(allow_hyphen_values = true, last = true)]
    cmd: Vec<String>,
}

pub trait NodeShellDeps: With<dyn SshManager> {}

pub struct NodeShell<D: NodeShellDeps> {
    pub deps: D,
}

impl<D: NodeShellDeps> NodeShell<D> {
    pub async fn node_shell(&self, args: NodeShellArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let cluster = config.active_cluster(args.config.context.clone())?;
        self.run(
            cluster,
            &args.node_name,
            &args.cmd,
            read_stdin(),
            &mut tokio::io::stdout(),
            &mut tokio::io::stderr(),
        )
        .await
    }

    /// Runs `cmd` on the node over the admin credential. The deploy key's forced command
    /// only speaks the gateway protocol, so it can never run a shell command.
    async fn run(
        &self,
        cluster: &Cluster,
        node_name: &str,
        cmd: &[String],
        stdin: mpsc::Receiver<Vec<u8>>,
        out: &mut (impl AsyncWrite + Unpin + Send),
        err: &mut (impl AsyncWrite + Unpin + Send),
    ) -> Result<(), SkateError> {
        let ssh_mgr = self.deps.get();
        let node = cluster
            .nodes
            .iter()
            .find(|n| n.name == node_name)
            .ok_or("failed to find node".to_string())?;
        let conn = ssh_mgr.node_connect_admin(cluster, node).await?;
        let mut ch = conn.exec_channel(&cmd.join(" ")).await?;
        match pump(ch.as_mut(), stdin, out, err).await? {
            None | Some(0) => Ok(()),
            Some(code) => Err(anyhow!("exit status {}", code).into()),
        }
    }
}

const STDIN_CHUNK: usize = 32 * 1024;

/// Reads local stdin in chunks, if it is not a terminal. There is no remote terminal, so
/// a terminal's input is not sent, and the remote command gets end of input at once.
///
/// A plain thread reads, not `tokio::io::stdin`: its read can't be cancelled, so the
/// runtime would wait for it at exit when the remote command ends before stdin does.
fn read_stdin() -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel(4);
    if std::io::stdin().is_terminal() {
        return rx;
    }
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = vec![0; STDIN_CHUNK];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
    rx
}

/// Sends `stdin` to the channel and copies its output to `out` and `err` until the
/// channel closes. Returns the remote exit status, if the node sent one. The remote
/// command can end before it reads all its input, so a failed stdin write only stops
/// the forwarding.
async fn pump(
    ch: &mut dyn ExecChannel,
    stdin: mpsc::Receiver<Vec<u8>>,
    out: &mut (impl AsyncWrite + Unpin + Send),
    err: &mut (impl AsyncWrite + Unpin + Send),
) -> anyhow::Result<Option<u32>> {
    let mut stdin = Some(stdin);
    let mut exit = None;
    loop {
        tokio::select! {
            chunk = next_chunk(&mut stdin) => match chunk {
                Some(data) => {
                    if ch.write_stdin(&data).await.is_err() {
                        stdin = None;
                    }
                }
                None => {
                    stdin = None;
                    let _ = ch.close_stdin().await;
                }
            },
            event = ch.next_event() => match event {
                Some(ChannelEvent::Stdout(data)) => {
                    out.write_all(&data).await?;
                    out.flush().await?;
                }
                Some(ChannelEvent::Stderr(data)) => {
                    err.write_all(&data).await?;
                    err.flush().await?;
                }
                Some(ChannelEvent::Exit(code)) => exit = Some(code),
                None => break,
            },
        }
    }
    Ok(exit)
}

/// The next stdin chunk, `None` at end of input, or never once forwarding has stopped.
async fn next_chunk(stdin: &mut Option<mpsc::Receiver<Vec<u8>>>) -> Option<Vec<u8>> {
    match stdin {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Node;
    use crate::node_client::{NodeClient, NodeClientError, NodeClientErrors, NodeClients};
    use crate::test_helpers::ssh_mocks::{MockNodeClient, MockTransport};
    use async_trait::async_trait;

    /// Hands out the mock client on the admin path only.
    struct AdminOnly(MockNodeClient);

    #[async_trait]
    impl SshManager for AdminOnly {
        async fn node_connect(
            &self,
            _: &Cluster,
            node: &Node,
        ) -> Result<Box<dyn NodeClient>, NodeClientError> {
            Err(NodeClientError {
                node_name: node.name.clone(),
                error: "deploy credential used".into(),
            })
        }
        async fn cluster_connect(
            &self,
            _: &Cluster,
        ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
            unimplemented!()
        }
        async fn node_connect_admin(
            &self,
            _: &Cluster,
            _: &Node,
        ) -> Result<Box<dyn NodeClient>, NodeClientError> {
            Ok(Box::new(self.0.clone()))
        }
    }

    struct Deps(MockNodeClient);
    impl With<dyn SshManager> for Deps {
        fn get(&self) -> Box<dyn SshManager> {
            Box::new(AdminOnly(self.0.clone()))
        }
    }
    impl NodeShellDeps for Deps {}

    fn cluster() -> Cluster {
        Cluster {
            nodes: vec![Node {
                name: "node-1".into(),
                host: "10.0.0.1".into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn stdin_of(chunks: &[&[u8]]) -> mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::channel(chunks.len().max(1));
        for c in chunks {
            tx.try_send(c.to_vec()).unwrap();
        }
        rx
    }

    #[tokio::test]
    async fn node_shell_forwards_stdin_over_the_admin_credential() {
        // stays open until stdin is closed, as `cat` would
        let transport = MockTransport::with_events(vec![
            ChannelEvent::Stdout(b"out".to_vec()),
            ChannelEvent::Stderr(b"err".to_vec()),
            ChannelEvent::Exit(0),
        ])
        .staying_open();
        let client = MockNodeClient::new("node-1").with_admin_transport(transport.clone());
        let shell = NodeShell {
            deps: Deps(client.clone()),
        };
        let (mut out, mut err) = (vec![], vec![]);

        shell
            .run(
                &cluster(),
                "node-1",
                &["sudo".into(), "-S".into(), "true".into()],
                stdin_of(&[b"pass", b"word\n"]),
                &mut out,
                &mut err,
            )
            .await
            .unwrap();

        assert_eq!(
            client.calls(),
            vec![("exec_channel".to_string(), "sudo -S true".to_string())]
        );
        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].stdin, b"password\n");
        assert!(calls[0].stdin_closed);
        assert_eq!(out, b"out");
        assert_eq!(err, b"err");
    }

    #[tokio::test]
    async fn node_shell_closes_stdin_when_there_is_none() {
        let transport = MockTransport::with_events(vec![ChannelEvent::Exit(0)]).staying_open();
        let client = MockNodeClient::new("node-1").with_admin_transport(transport.clone());
        let shell = NodeShell { deps: Deps(client) };

        shell
            .run(
                &cluster(),
                "node-1",
                &["cat".into()],
                stdin_of(&[]),
                &mut vec![],
                &mut vec![],
            )
            .await
            .unwrap();

        let calls = transport.calls();
        assert!(calls[0].stdin.is_empty());
        assert!(calls[0].stdin_closed);
    }

    #[tokio::test]
    async fn node_shell_fails_on_a_non_zero_exit_status() {
        let transport = MockTransport::with_events(vec![ChannelEvent::Exit(3)]);
        let client = MockNodeClient::new("node-1").with_admin_transport(transport);
        let shell = NodeShell { deps: Deps(client) };

        let res = shell
            .run(
                &cluster(),
                "node-1",
                &["false".into()],
                stdin_of(&[]),
                &mut vec![],
                &mut vec![],
            )
            .await;

        assert!(res.unwrap_err().to_string().contains("exit status 3"));
    }
}
