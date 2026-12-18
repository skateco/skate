use crate::config::{Cluster, Config};
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::gateway_session::{ChannelEvent, ExecChannel, PtySize, WriteStep};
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
            read_stdin(false),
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
        // OpenSSH sends no exit status when a signal ends the command
        match pump(ch.as_mut(), stdin, None, out, err).await?.status {
            Some(0) => Ok(()),
            Some(code) => Err(anyhow!("exit status {}", code).into()),
            None => Err(anyhow!("remote command ended without an exit status").into()),
        }
    }
}

const STDIN_CHUNK: usize = 32 * 1024;

/// Reads local stdin in chunks. Without `terminal`, a terminal's input is not read: there
/// is no remote terminal, and the remote command gets end of input at once.
///
/// A plain thread reads, not `tokio::io::stdin`: its read can't be cancelled, so the
/// runtime would wait for it at exit when the remote command ends before stdin does.
pub(crate) fn read_stdin(terminal: bool) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel(4);
    if !terminal && std::io::stdin().is_terminal() {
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

/// How the remote command ended, as far as the node said.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RemoteExit {
    pub status: Option<u32>,
    pub signal: Option<u32>,
}

/// Sends `stdin` to the channel and copies its output to `out` and `err` until the
/// channel closes. Returns how the remote command ended. Output is
/// copied while a write waits for the remote to read. The remote command can end before
/// it reads all its input, so a failed stdin write only stops the forwarding. Sizes from
/// `resize` go to the remote terminal.
pub(crate) async fn pump(
    ch: &mut dyn ExecChannel,
    stdin: mpsc::Receiver<Vec<u8>>,
    mut resize: Option<mpsc::Receiver<PtySize>>,
    out: &mut (impl AsyncWrite + Unpin + Send),
    err: &mut (impl AsyncWrite + Unpin + Send),
) -> anyhow::Result<RemoteExit> {
    let mut stdin = Some(stdin);
    // the chunk being sent, and how much of it has been sent
    let mut input: Option<(Vec<u8>, usize)> = None;
    let mut exit = RemoteExit::default();
    loop {
        let event = match &mut input {
            Some((data, sent)) => match ch.write_some(&data[*sent..]).await {
                Ok(WriteStep::Wrote(n)) => {
                    *sent += n;
                    if *sent == data.len() {
                        input = None;
                    }
                    continue;
                }
                Ok(WriteStep::Event(event)) => Some(event),
                Err(_) => {
                    input = None;
                    stdin = None;
                    continue;
                }
            },
            None => tokio::select! {
                chunk = next_chunk(&mut stdin) => {
                    match chunk {
                        Some(data) => input = Some((data, 0)),
                        None => {
                            stdin = None;
                            let _ = ch.close_stdin().await;
                        }
                    }
                    continue;
                }
                size = next_size(&mut resize) => {
                    match size {
                        Some(size) => {
                            let _ = ch.resize(size).await;
                        }
                        None => resize = None,
                    }
                    continue;
                }
                event = ch.next_event() => event,
            },
        };
        match event {
            Some(ChannelEvent::Stdout(data)) => {
                out.write_all(&data).await?;
                out.flush().await?;
            }
            Some(ChannelEvent::Stderr(data)) => {
                err.write_all(&data).await?;
                err.flush().await?;
            }
            Some(ChannelEvent::Exit(code)) => exit.status = Some(code),
            Some(ChannelEvent::Signal(n)) => exit.signal = Some(n),
            None => break,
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

async fn next_size(resize: &mut Option<mpsc::Receiver<PtySize>>) -> Option<PtySize> {
    match resize {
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

    #[tokio::test]
    async fn node_shell_fails_without_an_exit_status() {
        let transport = MockTransport::with_events(vec![]);
        let client = MockNodeClient::new("node-1").with_admin_transport(transport);
        let shell = NodeShell { deps: Deps(client) };

        let res = shell
            .run(
                &cluster(),
                "node-1",
                &["kill -9 $$".into()],
                stdin_of(&[]),
                &mut vec![],
                &mut vec![],
            )
            .await;

        assert!(
            res.unwrap_err()
                .to_string()
                .contains("without an exit status")
        );
    }

    /// A remote command that never reads its stdin, sends `events` and then closes.
    struct NotReading {
        events: std::collections::VecDeque<ChannelEvent>,
        closed: bool,
    }

    #[async_trait]
    impl ExecChannel for NotReading {
        async fn write_stdin(&mut self, _: &[u8]) -> anyhow::Result<()> {
            std::future::pending().await
        }
        async fn write_some(&mut self, _: &[u8]) -> anyhow::Result<WriteStep> {
            match self.events.pop_front() {
                Some(event) => Ok(WriteStep::Event(event)),
                None => {
                    self.closed = true;
                    anyhow::bail!("channel closed")
                }
            }
        }
        async fn close_stdin(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn next_event(&mut self) -> Option<ChannelEvent> {
            if self.closed {
                return None;
            }
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn pump_copies_output_while_the_remote_does_not_read_stdin() {
        let mut ch = NotReading {
            events: vec![ChannelEvent::Stdout(b"y\n".to_vec()), ChannelEvent::Exit(0)].into(),
            closed: false,
        };
        // never ends, as `yes` would
        let (tx, rx) = mpsc::channel(1);
        tx.send(b"y\n".to_vec()).await.unwrap();
        let (mut out, mut err) = (vec![], vec![]);

        let exit = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            pump(&mut ch, rx, None, &mut out, &mut err),
        )
        .await
        .expect("pump hung")
        .unwrap();

        assert_eq!(exit.status, Some(0));
        assert_eq!(out, b"y\n");
        drop(tx);
    }
}
