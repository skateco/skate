//! Client side of the deploy gateway protocol (see `skatelet::protocol`).
//!
//! # Using a session
//!
//! A [`GatewaySession`] runs exactly one request against one node:
//!
//! 1. It opens an exec channel on an [`ExecTransport`] (for a real node, the existing
//!    SSH connection in `RealSsh`) running [`gateway_command`].
//! 2. It writes a [`Hello`] frame and one [`Request`] frame to the channel's stdin, then
//!    closes stdin.
//! 3. It reads [`Response`] frames from the channel's stdout until the `Status` frame,
//!    handing every `Stdout`, `Stderr` and `Event` frame to the caller as a
//!    [`GatewayOutput`] the moment it arrives.
//!
//! ```ignore
//! let session = GatewaySession::new(transport, deployer_id);
//!
//! // collect everything (apply, delete, info, cordon, create job)
//! let out = session.collect(Request::GetInfo).await?;
//!
//! // or stream (logs)
//! session
//!     .run(Request::Logs { .. }, &mut |out| match out {
//!         GatewayOutput::Stdout(s) => print!("{}", s),
//!         GatewayOutput::Stderr(s) => eprint!("{}", s),
//!         GatewayOutput::Event(_) => {}
//!     })
//!     .await?;
//! ```
//!
//! A `Status { success: false }` frame becomes [`GatewayError::Failed`], carrying the
//! gateway's error. A channel that ends without a status (skatelet missing, sudo
//! refused, version mismatch at the relay, a crash) becomes [`GatewayError::Transport`]
//! with whatever the remote process wrote to the channel's stderr.
//!
//! The session still runs `sudo skatelet gateway-client` until the deploy path gets its
//! forced command and socket (group 7); the command is in one place, [`gateway_command`].
use crate::skatelet::protocol::{self, Hello, Request, Response};
use async_trait::async_trait;
use std::fmt;

/// One message from a remote exec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelEvent {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exit(u32),
}

/// A running remote command: its stdin, and its output as events.
#[async_trait]
pub trait ExecChannel: Send {
    async fn write_stdin(&mut self, data: &[u8]) -> anyhow::Result<()>;
    /// Signals end of input.
    async fn close_stdin(&mut self) -> anyhow::Result<()>;
    /// The next output event, or `None` once the channel has closed.
    async fn next_event(&mut self) -> Option<ChannelEvent>;
}

/// Something that can start a remote command, such as an SSH connection.
#[async_trait]
pub trait ExecTransport: Send + Sync {
    async fn open_exec(&self, command: &str) -> anyhow::Result<Box<dyn ExecChannel>>;
}

/// Output delivered while a request runs.
#[derive(Debug, Clone, PartialEq)]
pub enum GatewayOutput {
    Stdout(String),
    Stderr(String),
    Event(serde_json::Value),
}

/// Everything a request produced, for callers that don't stream.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Collected {
    pub stdout: String,
    pub stderr: String,
    pub events: Vec<serde_json::Value>,
}

impl Collected {
    fn push(&mut self, out: GatewayOutput) {
        match out {
            GatewayOutput::Stdout(s) => self.stdout.push_str(&s),
            GatewayOutput::Stderr(s) => self.stderr.push_str(&s),
            GatewayOutput::Event(e) => self.events.push(e),
        }
    }
}

#[derive(Debug)]
pub enum GatewayError {
    /// The gateway ran the request and reported failure.
    Failed(String),
    /// The session broke before a status frame arrived.
    Transport(String),
}

impl fmt::Display for GatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GatewayError::Failed(e) => write!(f, "{}", e),
            GatewayError::Transport(e) => write!(f, "gateway session failed: {}", e),
        }
    }
}

impl std::error::Error for GatewayError {}

/// Whether a deployer id can go on the command line unquoted. The id is the SSH user
/// name, so this is the portable user name set.
fn valid_deployer_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 253
        && !id.starts_with('-')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// The remote command for a deploy session.
// TODO(group 7): drop sudo once the forced command and gateway socket exist.
pub fn gateway_command(deployer_id: &str) -> String {
    format!("sudo skatelet gateway-client --id {}", deployer_id)
}

/// The bytes a session writes to the channel: a hello frame then the request frame.
pub fn session_frames(deployer_id: &str, request: &Request) -> anyhow::Result<Vec<u8>> {
    let mut buf = vec![];
    protocol::write_frame(
        &mut buf,
        &Hello {
            version: protocol::VERSION,
            id: deployer_id.to_string(),
        },
    )?;
    protocol::write_frame(&mut buf, request)?;
    Ok(buf)
}

/// Pops one complete frame off the front of `buf`, if there is one.
fn take_frame(buf: &mut Vec<u8>) -> Result<Option<Response>, String> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len > protocol::MAX_FRAME {
        return Err("response frame exceeds maximum size".to_string());
    }
    if buf.len() < 4 + len {
        return Ok(None);
    }
    let frame: Vec<u8> = buf.drain(..4 + len).collect();
    protocol::read_frame(&mut &frame[..])
        .map(Some)
        .map_err(|e| format!("invalid response frame: {}", e))
}

pub struct GatewaySession<'a> {
    transport: &'a dyn ExecTransport,
    deployer_id: String,
}

impl<'a> GatewaySession<'a> {
    pub fn new(transport: &'a dyn ExecTransport, deployer_id: &str) -> Self {
        GatewaySession {
            transport,
            deployer_id: deployer_id.to_string(),
        }
    }

    /// Runs `request`, handing each output frame to `on_output` as it arrives. Returns
    /// once the gateway's status frame has been read.
    pub async fn run(
        &self,
        request: Request,
        on_output: &mut (dyn FnMut(GatewayOutput) + Send),
    ) -> Result<(), GatewayError> {
        if !valid_deployer_id(&self.deployer_id) {
            return Err(GatewayError::Transport(format!(
                "invalid deployer id {:?} (the ssh user)",
                self.deployer_id
            )));
        }
        let transport = |e: anyhow::Error| GatewayError::Transport(e.to_string());
        let frames = session_frames(&self.deployer_id, &request).map_err(transport)?;

        let mut ch = self
            .transport
            .open_exec(&gateway_command(&self.deployer_id))
            .await
            .map_err(transport)?;
        ch.write_stdin(&frames).await.map_err(transport)?;
        ch.close_stdin().await.map_err(transport)?;

        let mut buf = vec![];
        let mut diagnostics = vec![];
        let mut exit = None;
        while let Some(event) = ch.next_event().await {
            match event {
                ChannelEvent::Stdout(data) => {
                    buf.extend(data);
                    while let Some(frame) = take_frame(&mut buf).map_err(GatewayError::Transport)? {
                        match frame {
                            Response::Stdout { data } => on_output(GatewayOutput::Stdout(data)),
                            Response::Stderr { data } => on_output(GatewayOutput::Stderr(data)),
                            Response::Event { data } => on_output(GatewayOutput::Event(data)),
                            Response::Status { success: true, .. } => return Ok(()),
                            Response::Status {
                                success: false,
                                error,
                            } => {
                                return Err(GatewayError::Failed(
                                    error.unwrap_or_else(|| "request failed".to_string()),
                                ));
                            }
                        }
                    }
                }
                ChannelEvent::Stderr(data) => diagnostics.extend(data),
                ChannelEvent::Exit(code) => exit = Some(code),
            }
        }

        let diagnostics = String::from_utf8_lossy(&diagnostics).trim().to_string();
        let mut message = match exit {
            Some(code) => format!("gateway exited with status {} before reporting", code),
            None => "channel closed before the gateway reported".to_string(),
        };
        if !diagnostics.is_empty() {
            message = format!("{}: {}", message, diagnostics);
        }
        Err(GatewayError::Transport(message))
    }

    /// Runs `request` and returns all of its output.
    pub async fn collect(&self, request: Request) -> Result<Collected, GatewayError> {
        let mut collected = Collected::default();
        self.run(request, &mut |out| collected.push(out)).await?;
        Ok(collected)
    }
}

/// Output of a plain (non-gateway) remote command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecOutput {
    pub exit_status: Option<u32>,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `command`, writing `stdin` to it and closing its input, and collects output.
/// Used by the admin path to pass manifests without putting them in the command line.
pub async fn exec_with_stdin(
    transport: &dyn ExecTransport,
    command: &str,
    stdin: &[u8],
) -> anyhow::Result<ExecOutput> {
    let mut ch = transport.open_exec(command).await?;
    ch.write_stdin(stdin).await?;
    ch.close_stdin().await?;
    let mut stdout = vec![];
    let mut stderr = vec![];
    let mut exit_status = None;
    while let Some(event) = ch.next_event().await {
        match event {
            ChannelEvent::Stdout(d) => stdout.extend(d),
            ChannelEvent::Stderr(d) => stderr.extend(d),
            ChannelEvent::Exit(code) => exit_status = Some(code),
        }
    }
    Ok(ExecOutput {
        exit_status,
        stdout: String::from_utf8_lossy(&stdout).to_string(),
        stderr: String::from_utf8_lossy(&stderr).to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::ssh_mocks::{MockTransport, response_bytes};

    fn ok() -> Response {
        Response::Status {
            success: true,
            error: None,
        }
    }

    #[tokio::test]
    async fn sends_hello_and_one_request_then_closes_stdin() {
        let t = MockTransport::with_responses(&[ok()]);
        GatewaySession::new(&t, "deploy")
            .collect(Request::Cordon)
            .await
            .unwrap();
        let calls = t.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].command, "sudo skatelet gateway-client --id deploy");
        assert!(calls[0].stdin_closed);
        let (hello, request) = calls[0].frames();
        assert_eq!(
            hello,
            Hello {
                version: protocol::VERSION,
                id: "deploy".into()
            }
        );
        assert_eq!(request, Request::Cordon);
    }

    #[tokio::test]
    async fn streams_output_in_order_across_split_reads() {
        let bytes = response_bytes(&[
            Response::Stdout { data: "a\n".into() },
            Response::Stderr { data: "b\n".into() },
            Response::Event {
                data: serde_json::json!({"x": 1}),
            },
            Response::Stdout { data: "c\n".into() },
            ok(),
        ]);
        // deliver one byte at a time so frames straddle reads
        let chunks = bytes
            .iter()
            .map(|b| ChannelEvent::Stdout(vec![*b]))
            .collect();
        let t = MockTransport::with_events(chunks);
        let mut seen = vec![];
        GatewaySession::new(&t, "deploy")
            .run(Request::Cordon, &mut |o| seen.push(o))
            .await
            .unwrap();
        assert_eq!(
            seen,
            vec![
                GatewayOutput::Stdout("a\n".into()),
                GatewayOutput::Stderr("b\n".into()),
                GatewayOutput::Event(serde_json::json!({"x": 1})),
                GatewayOutput::Stdout("c\n".into()),
            ]
        );
    }

    #[tokio::test]
    async fn failed_status_is_an_error_with_the_gateway_message() {
        let t = MockTransport::with_responses(&[Response::Status {
            success: false,
            error: Some("namespace \"skate\" is reserved".into()),
        }]);
        let err = GatewaySession::new(&t, "deploy")
            .collect(Request::Cordon)
            .await
            .unwrap_err();
        assert!(matches!(err, GatewayError::Failed(ref e) if e.contains("reserved")));
    }

    #[tokio::test]
    async fn missing_status_is_a_transport_error_with_stderr() {
        let t = MockTransport::with_events(vec![
            ChannelEvent::Stderr(b"sudo: skatelet: command not found\n".to_vec()),
            ChannelEvent::Exit(1),
        ]);
        let err = GatewaySession::new(&t, "deploy")
            .collect(Request::GetInfo)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, GatewayError::Transport(_)));
        assert!(
            msg.contains("status 1") && msg.contains("command not found"),
            "{}",
            msg
        );
    }

    #[tokio::test]
    async fn oversize_response_frame_is_rejected() {
        let t = MockTransport::with_events(vec![ChannelEvent::Stdout(
            ((protocol::MAX_FRAME as u32) + 1).to_be_bytes().to_vec(),
        )]);
        let err = GatewaySession::new(&t, "deploy")
            .collect(Request::GetInfo)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("maximum size"));
    }

    #[tokio::test]
    async fn unsafe_deployer_id_never_reaches_the_shell() {
        let t = MockTransport::with_responses(&[ok()]);
        for id in ["", "a b", "x;rm -rf /", "-oProxy", "$(id)"] {
            assert!(
                GatewaySession::new(&t, id)
                    .collect(Request::Cordon)
                    .await
                    .is_err()
            );
        }
        assert!(t.calls().is_empty());
    }

    #[tokio::test]
    async fn exec_with_stdin_passes_input_and_collects_output() {
        let t = MockTransport::with_events(vec![
            ChannelEvent::Stdout(b"out".to_vec()),
            ChannelEvent::Stderr(b"err".to_vec()),
            ChannelEvent::Exit(3),
        ]);
        let out = exec_with_stdin(&t, "cat", b"hello").await.unwrap();
        assert_eq!(
            out,
            ExecOutput {
                exit_status: Some(3),
                stdout: "out".into(),
                stderr: "err".into()
            }
        );
        assert_eq!(t.calls()[0].stdin, b"hello");
        assert!(t.calls()[0].stdin_closed);
    }
}
