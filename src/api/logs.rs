//! Log streams from every node (openspec change `web-ui-api-describe-logs`, design D1, D2).
use crate::node_client::NodeClients;
use futures::future::join_all;
use serde::Serialize;
use tokio::sync::mpsc::UnboundedSender;

/// What to stream: the logs of a `pod`, of a `deployment`'s or `daemonset`'s pods, or of a
/// `cronjob`'s runs.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LogRequest {
    pub kind: String,
    pub name: String,
    pub namespace: String,
    /// Keep streaming new lines until cancelled.
    pub follow: bool,
    /// Lines of recent output to start with; zero or less for all of it.
    pub tail: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum LogStream {
    Stdout,
    Stderr,
}

/// Output as a node sends it: any amount of text, not necessarily whole lines.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LogChunk {
    pub node: String,
    pub stream: LogStream,
    pub text: String,
}

/// Where a node's log output goes.
pub type LogSender = UnboundedSender<LogChunk>;

/// Runs `request` on every node at once, sending output on `tx` as it arrives, and returns
/// each node's result once all finish (with `follow`, not until cancelled). `tx` is dropped
/// when they finish, so a receiver ends when the streams do.
pub(crate) async fn logs(
    conns: &NodeClients,
    request: &LogRequest,
    tx: LogSender,
) -> Vec<(String, Result<(), String>)> {
    let runs = conns.clients.iter().map(|c| {
        let tx = tx.clone();
        async move {
            let result = c.logs(request, tx).await.map_err(|e| e.to_string());
            (c.node_name(), result)
        }
    });
    let runs: Vec<_> = runs.collect();
    drop(tx);
    join_all(runs).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_client::NodeClient;
    use crate::test_helpers::ssh_mocks::MockNodeClient;
    use tokio::sync::mpsc::unbounded_channel;

    #[tokio::test]
    async fn streams_every_nodes_output_and_reports_each_result() {
        let conns =
            NodeClients {
                clients: vec![
                    Box::new(MockNodeClient::new("n1").with_log_output(&[
                        (LogStream::Stdout, "a\n"),
                        (LogStream::Stderr, "warn\n"),
                    ])) as Box<dyn NodeClient>,
                    Box::new(MockNodeClient::new("n2").failing_logs("no such pod")),
                ],
            };
        let request = LogRequest {
            kind: "pod".into(),
            name: "web".into(),
            namespace: "default".into(),
            follow: false,
            tail: -1,
        };
        let (tx, mut rx) = unbounded_channel();
        let results = logs(&conns, &request, tx).await;
        assert_eq!(
            results,
            vec![
                ("n1".to_string(), Ok(())),
                ("n2".to_string(), Err("no such pod".to_string()))
            ]
        );
        let mut chunks = vec![];
        while let Some(c) = rx.recv().await {
            chunks.push(c);
        }
        let chunk = |stream, text: &str| LogChunk {
            node: "n1".into(),
            stream,
            text: text.into(),
        };
        assert_eq!(
            chunks,
            vec![
                chunk(LogStream::Stdout, "a\n"),
                chunk(LogStream::Stderr, "warn\n")
            ]
        );
    }
}
