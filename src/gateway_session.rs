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
//! let out = session.collect(Request::GetInfo { scope: crate::skatelet::protocol::InfoScope::everything() }).await?;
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
//! The session still runs `skatelet gateway-client` until the deploy path gets its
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

/// Data sent after a request, one chunk at a time.
#[async_trait]
pub trait ChunkSource: Send {
    /// Fills `buf` with the next chunk, at most [`protocol::MAX_CHUNK`] bytes. Returns
    /// `false`, leaving `buf` empty, once all data has been read and the source has
    /// confirmed it is complete.
    async fn next_chunk(&mut self, buf: &mut Vec<u8>) -> anyhow::Result<bool>;
}

/// Answers the sign requests a gateway relays during a request.
#[async_trait]
pub trait SignAnswer: Send {
    async fn answer(&mut self, request: protocol::SignRequest) -> protocol::SignReply;
}

/// The sign request an `Event` frame carries, if it is one.
fn sign_request(data: &serde_json::Value) -> Option<protocol::SignRequest> {
    serde_json::from_value(data.get(protocol::SIGN_REQUEST_EVENT)?.clone()).ok()
}

/// Writes `body` as chunks ending with the empty chunk. Stops without the end chunk if
/// `body` fails. Returns the bytes sent.
async fn send_body(ch: &mut dyn ExecChannel, body: &mut dyn ChunkSource) -> anyhow::Result<u64> {
    let mut buf = Vec::with_capacity(protocol::MAX_CHUNK);
    let mut framed = Vec::with_capacity(protocol::MAX_CHUNK + 4);
    let mut total = 0u64;
    loop {
        buf.clear();
        let more = body.next_chunk(&mut buf).await?;
        if more && buf.is_empty() {
            continue;
        }
        framed.clear();
        protocol::write_chunk(&mut framed, if more { &buf } else { &[] })?;
        ch.write_stdin(&framed).await?;
        if !more {
            return Ok(total);
        }
        total += buf.len() as u64;
    }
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
    pub fn push(&mut self, out: GatewayOutput) {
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
pub fn gateway_command(deployer_id: &str) -> String {
    format!("skatelet gateway-client --id {}", deployer_id)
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
        self.run_with(request, None, None, on_output).await
    }

    /// Runs `request` followed by the data of `body`, as chunks ending with an empty one
    /// (`volume-import`). If `body` fails, the end chunk isn't sent, so the gateway sees
    /// a truncated stream and discards it.
    pub async fn run_with_body(
        &self,
        request: Request,
        body: &mut dyn ChunkSource,
        on_output: &mut (dyn FnMut(GatewayOutput) + Send),
    ) -> Result<(), GatewayError> {
        self.run_with(request, Some(body), None, on_output).await
    }

    /// Runs `request` with stdin kept open, answering each [`protocol::SignRequest`] the
    /// gateway relays with `answer`'s [`protocol::SignReply`] (`volume-send`).
    pub async fn run_answering(
        &self,
        request: Request,
        answer: &mut dyn SignAnswer,
        on_output: &mut (dyn FnMut(GatewayOutput) + Send),
    ) -> Result<(), GatewayError> {
        self.run_with(request, None, Some(answer), on_output).await
    }

    async fn run_with(
        &self,
        request: Request,
        body: Option<&mut dyn ChunkSource>,
        mut answer: Option<&mut dyn SignAnswer>,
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
        // a failure sending the body; the gateway's own report is preferred if it has one
        let mut body_error = None;
        if let Some(body) = body {
            body_error = send_body(ch.as_mut(), body).await.err();
        }
        if answer.is_none() {
            ch.close_stdin().await.map_err(transport)?;
        }

        let mut buf = vec![];
        let mut diagnostics = vec![];
        let mut exit = None;
        let result = 'events: loop {
            let Some(event) = ch.next_event().await else {
                break 'events None;
            };
            match event {
                ChannelEvent::Stdout(data) => {
                    buf.extend(data);
                    while let Some(frame) = take_frame(&mut buf).map_err(GatewayError::Transport)? {
                        match frame {
                            Response::Stdout { data } => on_output(GatewayOutput::Stdout(data)),
                            Response::Stderr { data } => on_output(GatewayOutput::Stderr(data)),
                            Response::Event { data } => match sign_request(&data) {
                                Some(req) => {
                                    let reply = match answer.as_mut() {
                                        Some(a) => a.answer(req).await,
                                        None => protocol::SignReply {
                                            signature: None,
                                            error: Some("this session signs nothing".into()),
                                        },
                                    };
                                    let mut frame = vec![];
                                    protocol::write_frame(&mut frame, &reply)
                                        .map_err(|e| GatewayError::Transport(e.to_string()))?;
                                    ch.write_stdin(&frame).await.map_err(transport)?;
                                }
                                None => on_output(GatewayOutput::Event(data)),
                            },
                            Response::Status { success: true, .. } => break 'events Some(Ok(())),
                            Response::Status {
                                success: false,
                                error,
                            } => {
                                break 'events Some(Err(GatewayError::Failed(
                                    error.unwrap_or_else(|| "request failed".to_string()),
                                )));
                            }
                        }
                    }
                }
                ChannelEvent::Stderr(data) => diagnostics.extend(data),
                ChannelEvent::Exit(code) => exit = Some(code),
            }
        };
        if answer.is_some() {
            let _ = ch.close_stdin().await;
        }
        match (result, body_error) {
            (Some(Err(e)), _) => return Err(e),
            (_, Some(e)) => {
                return Err(GatewayError::Failed(format!(
                    "sending the data failed: {}",
                    e
                )));
            }
            (Some(Ok(())), None) => return Ok(()),
            (None, None) => {}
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

    /// Asks for the node's write lease (openspec change `cluster-write-lease`, design D1).
    /// Granted, the session is kept open with a heartbeat until the [`HeldLease`] is
    /// dropped; busy, the holder the gateway reported.
    pub async fn take_lease(&self, command: &str) -> Result<LeaseOutcome, GatewayError> {
        if !valid_deployer_id(&self.deployer_id) {
            return Err(GatewayError::Transport(format!(
                "invalid deployer id {:?} (the ssh user)",
                self.deployer_id
            )));
        }
        let transport = |e: anyhow::Error| GatewayError::Transport(e.to_string());
        let request = Request::Lease {
            command: command.to_string(),
        };
        let frames = session_frames(&self.deployer_id, &request).map_err(transport)?;
        let mut ch = self
            .transport
            .open_exec(&gateway_command(&self.deployer_id))
            .await
            .map_err(transport)?;
        ch.write_stdin(&frames).await.map_err(transport)?;

        let mut buf = vec![];
        let mut diagnostics = vec![];
        let mut answer: Option<protocol::LeaseAnswer> = None;
        while let Some(event) = ch.next_event().await {
            match event {
                ChannelEvent::Stdout(data) => {
                    buf.extend(data);
                    while let Some(frame) = take_frame(&mut buf).map_err(GatewayError::Transport)? {
                        match frame {
                            Response::Event { data } => {
                                if let Some(a) = data.get(protocol::LEASE_EVENT) {
                                    let a: protocol::LeaseAnswer =
                                        serde_json::from_value(a.clone())
                                            .map_err(|e| GatewayError::Transport(e.to_string()))?;
                                    if a.granted {
                                        return Ok(LeaseOutcome::Held(HeldLease::keep(ch)));
                                    }
                                    answer = Some(a);
                                }
                            }
                            Response::Status {
                                success: false,
                                error,
                            } => {
                                // the gateway is done: close our side so the session ends
                                close_and_drain(&mut ch).await;
                                return match answer {
                                    Some(a) => Ok(LeaseOutcome::Busy(a.holder)),
                                    None => Err(GatewayError::Failed(
                                        error.unwrap_or_else(|| "lease refused".to_string()),
                                    )),
                                };
                            }
                            Response::Status { success: true, .. } => {
                                return Err(GatewayError::Transport(
                                    "the gateway ended the lease before granting it".to_string(),
                                ));
                            }
                            Response::Stdout { .. } | Response::Stderr { .. } => {}
                        }
                    }
                }
                ChannelEvent::Stderr(data) => diagnostics.extend(data),
                ChannelEvent::Exit(_) => {}
            }
        }
        let diagnostics = String::from_utf8_lossy(&diagnostics).trim().to_string();
        Err(GatewayError::Transport(match diagnostics.is_empty() {
            true => "channel closed before the gateway answered the lease".to_string(),
            false => format!(
                "channel closed before the gateway answered the lease: {}",
                diagnostics
            ),
        }))
    }

    /// Runs `request` and returns all of its output.
    pub async fn collect(&self, request: Request) -> Result<Collected, GatewayError> {
        let mut collected = Collected::default();
        self.run(request, &mut |out| collected.push(out)).await?;
        Ok(collected)
    }
}

/// The answer to [`GatewaySession::take_lease`].
pub enum LeaseOutcome {
    Held(HeldLease),
    /// Someone else holds it; who, if the gateway could tell.
    Busy(Option<protocol::LeaseHolder>),
}

/// A node's write lease, held by an open gateway session that sends a heartbeat every
/// [`protocol::LEASE_HEARTBEAT`]. [`HeldLease::release`] ends the session and waits for
/// it to close, so the lease is free when it returns; dropping it ends the session
/// without waiting.
pub struct HeldLease {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
    /// Set once the session ends while held: the node no longer holds the lease for us.
    lost: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// How long releasing a lease waits for the gateway to close its session.
const LEASE_CLOSE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Ends `ch`'s input and waits (up to [`LEASE_CLOSE_WAIT`]) for the remote side to close,
/// so the session's process, and any lock it holds, is gone and the channel is freed.
async fn close_and_drain(ch: &mut Box<dyn ExecChannel>) {
    let _ = ch.close_stdin().await;
    let _ = tokio::time::timeout(LEASE_CLOSE_WAIT, async {
        while ch.next_event().await.is_some() {}
    })
    .await;
}

impl HeldLease {
    fn keep(mut ch: Box<dyn ExecChannel>) -> Self {
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
        let lost = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = lost.clone();
        let task = tokio::spawn(async move {
            let lose = || flag.store(true, std::sync::atomic::Ordering::SeqCst);
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(protocol::LEASE_HEARTBEAT) => {
                        if ch.write_stdin(&[0]).await.is_err() {
                            lose();
                            break;
                        }
                    }
                    // the gateway writes nothing while the lease is held: any end of the
                    // session (its process gone, the connection dropped) loses it
                    event = ch.next_event() => match event {
                        None | Some(ChannelEvent::Exit(_)) => {
                            lose();
                            break;
                        }
                        Some(_) => {}
                    },
                    // sent or dropped: either way the holder is done
                    _ = &mut stopped => {
                        close_and_drain(&mut ch).await;
                        break;
                    }
                }
            }
        });
        HeldLease {
            stop: Some(stop),
            task: Some(task),
            lost,
        }
    }

    /// A lease that holds nothing, for clients with no gateway to lock (tests).
    pub fn none() -> Self {
        HeldLease {
            stop: None,
            task: None,
            lost: Default::default(),
        }
    }

    /// A flag that is set if the lease is lost while held.
    pub fn lost_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.lost.clone()
    }

    /// Ends the session and waits until the gateway has closed it.
    pub async fn release(mut self) {
        drop(self.stop.take());
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

/// How long a reused session may sit unused before it is reopened rather than trusted:
/// below the gateway's 30 s idle limit, so a request is never sent to a gateway that is
/// about to give up on it.
const REUSE_IDLE_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

/// One gateway session kept open and reused for request after request (openspec change
/// `gateway-session-reuse`). Only for requests that neither stream nor send a body:
/// apply and delete. Requests go one at a time.
pub struct GatewayConnection {
    deployer_id: String,
    open: tokio::sync::Mutex<Option<OpenSession>>,
}

struct OpenSession {
    ch: Box<dyn ExecChannel>,
    buf: Vec<u8>,
    last_used: std::time::Instant,
}

/// Operations run at once against one node, and so the most gateway sessions it holds.
pub const NODE_CONCURRENCY: usize = 4;

/// Up to `size` reusable gateway sessions to one node. A request takes an idle
/// [`GatewayConnection`] (opening a new one when none is idle) and waits when all
/// `size` are busy.
pub struct GatewayPool {
    deployer_id: String,
    permits: tokio::sync::Semaphore,
    idle: std::sync::Mutex<Vec<GatewayConnection>>,
}

impl GatewayPool {
    pub fn new(deployer_id: &str, size: usize) -> Self {
        GatewayPool {
            deployer_id: deployer_id.to_string(),
            permits: tokio::sync::Semaphore::new(size.max(1)),
            idle: std::sync::Mutex::new(vec![]),
        }
    }

    pub async fn collect(
        &self,
        transport: &dyn ExecTransport,
        request: Request,
    ) -> Result<Collected, GatewayError> {
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|e| GatewayError::Transport(e.to_string()))?;
        let conn = self
            .idle
            .lock()
            .unwrap()
            .pop()
            .unwrap_or_else(|| GatewayConnection::new(&self.deployer_id));
        let result = conn.collect(transport, request).await;
        // a broken session is already dropped inside the connection; it reopens next time
        self.idle.lock().unwrap().push(conn);
        result
    }
}

impl OpenSession {
    /// Whether the gateway has ended the session: checks, without waiting, for an exit
    /// or end of the channel. Output that arrives early is kept for the next read.
    async fn closed(&mut self) -> bool {
        if self.last_used.elapsed() > REUSE_IDLE_LIMIT {
            return true;
        }
        match tokio::time::timeout(std::time::Duration::ZERO, self.ch.next_event()).await {
            Err(_) => false,
            Ok(None) | Ok(Some(ChannelEvent::Exit(_))) => true,
            Ok(Some(ChannelEvent::Stdout(data))) => {
                self.buf.extend(data);
                false
            }
            Ok(Some(ChannelEvent::Stderr(_))) => false,
        }
    }
}

impl GatewayConnection {
    pub fn new(deployer_id: &str) -> Self {
        GatewayConnection {
            deployer_id: deployer_id.to_string(),
            open: tokio::sync::Mutex::new(None),
        }
    }

    async fn open(&self, transport: &dyn ExecTransport) -> Result<OpenSession, GatewayError> {
        let err = |e: anyhow::Error| GatewayError::Transport(e.to_string());
        let mut ch = transport
            .open_exec(&gateway_command(&self.deployer_id))
            .await
            .map_err(err)?;
        let mut hello = vec![];
        protocol::write_frame(
            &mut hello,
            &Hello {
                version: protocol::VERSION,
                id: self.deployer_id.clone(),
            },
        )
        .map_err(|e| GatewayError::Transport(e.to_string()))?;
        ch.write_stdin(&hello).await.map_err(err)?;
        Ok(OpenSession {
            ch,
            buf: vec![],
            last_used: std::time::Instant::now(),
        })
    }

    /// Sends `request` on the open session, opening one first if there is none or the
    /// gateway has ended it, and returns its output. A session that fails after the
    /// request was sent is dropped and the error returned; the request is not resent.
    pub async fn collect(
        &self,
        transport: &dyn ExecTransport,
        request: Request,
    ) -> Result<Collected, GatewayError> {
        if !valid_deployer_id(&self.deployer_id) {
            return Err(GatewayError::Transport(format!(
                "invalid deployer id {:?} (the ssh user)",
                self.deployer_id
            )));
        }
        let mut frame = vec![];
        protocol::write_frame(&mut frame, &request)
            .map_err(|e| GatewayError::Transport(e.to_string()))?;

        let mut guard = self.open.lock().await;
        if let Some(s) = guard.as_mut()
            && s.closed().await
        {
            *guard = None;
        }
        let mut session = match guard.take() {
            Some(s) => s,
            None => self.open(transport).await?,
        };
        if session.ch.write_stdin(&frame).await.is_err() {
            // gone before the request was sent: one fresh session
            session = self.open(transport).await?;
            session
                .ch
                .write_stdin(&frame)
                .await
                .map_err(|e| GatewayError::Transport(e.to_string()))?;
        }

        let mut collected = Collected::default();
        let mut diagnostics = vec![];
        loop {
            while let Some(frame) = take_frame(&mut session.buf).map_err(GatewayError::Transport)? {
                match frame {
                    Response::Stdout { data } => collected.push(GatewayOutput::Stdout(data)),
                    Response::Stderr { data } => collected.push(GatewayOutput::Stderr(data)),
                    Response::Event { data } => collected.push(GatewayOutput::Event(data)),
                    Response::Status { success, error } => {
                        session.last_used = std::time::Instant::now();
                        *guard = Some(session);
                        return match success {
                            true => Ok(collected),
                            false => Err(GatewayError::Failed(
                                error.unwrap_or_else(|| "request failed".to_string()),
                            )),
                        };
                    }
                }
            }
            match session.ch.next_event().await {
                Some(ChannelEvent::Stdout(data)) => session.buf.extend(data),
                Some(ChannelEvent::Stderr(data)) => diagnostics.extend(data),
                Some(ChannelEvent::Exit(_)) | None => {
                    let diagnostics = String::from_utf8_lossy(&diagnostics).trim().to_string();
                    let mut message = "channel closed before the gateway reported".to_string();
                    if !diagnostics.is_empty() {
                        message = format!("{}: {}", message, diagnostics);
                    }
                    return Err(GatewayError::Transport(message));
                }
            }
        }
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
            .collect(Request::Cordon {})
            .await
            .unwrap();
        let calls = t.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].command, "skatelet gateway-client --id deploy");
        assert!(calls[0].stdin_closed);
        let (hello, request) = calls[0].frames();
        assert_eq!(
            hello,
            Hello {
                version: protocol::VERSION,
                id: "deploy".into()
            }
        );
        assert_eq!(request, Request::Cordon {});
    }

    fn lease_event(granted: bool, holder: Option<protocol::LeaseHolder>) -> Response {
        Response::Event {
            data: serde_json::json!({ protocol::LEASE_EVENT: protocol::LeaseAnswer { granted, holder } }),
        }
    }

    /// Granted, the session stays open, heartbeats while held and ends when dropped.
    #[tokio::test(start_paused = true)]
    async fn a_granted_lease_heartbeats_and_ends_when_dropped() {
        let t =
            MockTransport::with_events(vec![ChannelEvent::Stdout(response_bytes(&[lease_event(
                true, None,
            )]))])
            .staying_open();
        let outcome = GatewaySession::new(&t, "deploy")
            .take_lease("skate apply")
            .await
            .unwrap();
        let LeaseOutcome::Held(held) = outcome else {
            panic!("not granted")
        };
        let (hello, request) = t.calls()[0].frames();
        assert_eq!(hello.id, "deploy");
        assert_eq!(
            request,
            Request::Lease {
                command: "skate apply".into()
            }
        );
        assert!(!t.calls()[0].stdin_closed);

        tokio::time::sleep(protocol::LEASE_HEARTBEAT * 2 + std::time::Duration::from_millis(1))
            .await;
        let sent = t.calls()[0].stdin.len();
        let mut frames = vec![];
        protocol::write_frame(
            &mut frames,
            &Hello {
                version: protocol::VERSION,
                id: "deploy".into(),
            },
        )
        .unwrap();
        protocol::write_frame(&mut frames, &request).unwrap();
        assert_eq!(sent, frames.len() + 2, "two heartbeats");

        assert!(!held.lost_flag().load(std::sync::atomic::Ordering::SeqCst));
        held.release().await;
        assert!(t.calls()[0].stdin_closed);
    }

    /// The node's session ends while the lease is held (the gateway restarted, the
    /// connection dropped): the lease is flagged lost.
    #[tokio::test]
    async fn a_lease_whose_session_ends_is_lost() {
        let t = MockTransport::with_events(vec![
            ChannelEvent::Stdout(response_bytes(&[lease_event(true, None)])),
            ChannelEvent::Exit(0),
        ]);
        let LeaseOutcome::Held(held) = GatewaySession::new(&t, "deploy")
            .take_lease("skate apply")
            .await
            .unwrap()
        else {
            panic!("not granted")
        };
        let lost = held.lost_flag();
        for _ in 0..100 {
            if lost.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(lost.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_busy_lease_reports_its_holder() {
        let holder = protocol::LeaseHolder {
            deployer: "ci".into(),
            command: "skate apply".into(),
            since: "2026-12-11T21:00:00+01:00".into(),
        };
        let t = MockTransport::with_responses(&[
            lease_event(false, Some(holder.clone())),
            Response::Status {
                success: false,
                error: Some("the cluster write lease is held by ci".into()),
            },
        ]);
        match GatewaySession::new(&t, "deploy")
            .take_lease("skate delete")
            .await
            .unwrap()
        {
            LeaseOutcome::Busy(h) => assert_eq!(h, Some(holder)),
            LeaseOutcome::Held(_) => panic!("granted"),
        }
        // the session is closed rather than left open on the node
        assert!(t.calls()[0].stdin_closed);
    }

    /// An older gateway refuses the hello: that's an error, not a busy lease.
    #[tokio::test]
    async fn a_refused_lease_is_an_error() {
        let t = MockTransport::with_responses(&[Response::Status {
            success: false,
            error: Some("protocol version mismatch: client 3, gateway 2".into()),
        }]);
        let err = match GatewaySession::new(&t, "deploy")
            .take_lease("skate apply")
            .await
        {
            Err(e) => e.to_string(),
            Ok(_) => panic!("not an error"),
        };
        assert!(err.contains("protocol version mismatch"), "{}", err);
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
            .run(Request::Cordon {}, &mut |o| seen.push(o))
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
            .collect(Request::Cordon {})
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
            .collect(Request::GetInfo {
                scope: crate::skatelet::protocol::InfoScope::everything(),
            })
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
            .collect(Request::GetInfo {
                scope: crate::skatelet::protocol::InfoScope::everything(),
            })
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
                    .collect(Request::Cordon {})
                    .await
                    .is_err()
            );
        }
        assert!(t.calls().is_empty());
    }

    struct Answer(Vec<protocol::SignRequest>);

    #[async_trait]
    impl SignAnswer for Answer {
        async fn answer(&mut self, request: protocol::SignRequest) -> protocol::SignReply {
            self.0.push(request);
            protocol::SignReply {
                signature: Some("U0lH".into()),
                error: None,
            }
        }
    }

    #[tokio::test]
    async fn answers_a_relayed_sign_request_on_stdin_and_hides_it_from_output() {
        let req = protocol::SignRequest {
            target: "slim".into(),
            key: "ssh-ed25519 AAAA".into(),
            hash_alg: None,
            data: "ZGF0YQ==".into(),
        };
        let t = MockTransport::with_responses(&[
            Response::Event {
                data: serde_json::json!({ protocol::SIGN_REQUEST_EVENT: req.clone() }),
            },
            Response::Event {
                data: serde_json::json!({ protocol::VOLUME_SENT_EVENT: 7 }),
            },
            ok(),
        ]);
        let mut answer = Answer(vec![]);
        let mut seen = vec![];
        GatewaySession::new(&t, "deploy")
            .run_answering(Request::Cordon {}, &mut answer, &mut |o| seen.push(o))
            .await
            .unwrap();
        assert_eq!(answer.0, [req]);
        assert_eq!(
            seen,
            [GatewayOutput::Event(
                serde_json::json!({ protocol::VOLUME_SENT_EVENT: 7 })
            )]
        );
        let call = &t.calls()[0];
        let mut r = &call.stdin[..];
        let _: Hello = protocol::read_frame(&mut r).unwrap();
        let _: Request = protocol::read_frame(&mut r).unwrap();
        let reply: protocol::SignReply = protocol::read_frame(&mut r).unwrap();
        assert_eq!(reply.signature.as_deref(), Some("U0lH"));
        assert!(call.stdin_closed);
    }

    struct Chunks(Vec<Result<Vec<u8>, String>>);

    #[async_trait]
    impl ChunkSource for Chunks {
        async fn next_chunk(&mut self, buf: &mut Vec<u8>) -> anyhow::Result<bool> {
            if self.0.is_empty() {
                return Ok(false);
            }
            match self.0.remove(0) {
                Ok(d) => {
                    buf.extend(d);
                    Ok(true)
                }
                Err(e) => anyhow::bail!(e),
            }
        }
    }

    fn body_chunks(stdin: &[u8]) -> (Vec<Vec<u8>>, bool) {
        let mut r = stdin;
        let _: Hello = protocol::read_frame(&mut r).unwrap();
        let _: Request = protocol::read_frame(&mut r).unwrap();
        let mut chunks = vec![];
        let mut buf = vec![];
        loop {
            match protocol::read_chunk(&mut r, &mut buf) {
                Ok(true) => chunks.push(buf.clone()),
                Ok(false) => return (chunks, true),
                Err(_) => return (chunks, false),
            }
        }
    }

    #[tokio::test]
    async fn a_body_follows_the_request_as_chunks_ending_with_an_empty_one() {
        let t = MockTransport::with_responses(&[ok()]);
        GatewaySession::new(&t, "deploy")
            .run_with_body(
                Request::Cordon {},
                &mut Chunks(vec![Ok(b"ab".to_vec()), Ok(b"cd".to_vec())]),
                &mut |_| {},
            )
            .await
            .unwrap();
        let (chunks, complete) = body_chunks(&t.calls()[0].stdin);
        assert_eq!(chunks, [b"ab".to_vec(), b"cd".to_vec()]);
        assert!(complete);
    }

    #[tokio::test]
    async fn a_failed_body_is_cut_short_and_reported() {
        let t = MockTransport::with_responses(&[ok()]);
        let err = GatewaySession::new(&t, "deploy")
            .run_with_body(
                Request::Cordon {},
                &mut Chunks(vec![Ok(b"ab".to_vec()), Err("export failed".into())]),
                &mut |_| {},
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("export failed"), "{err}");
        let (chunks, complete) = body_chunks(&t.calls()[0].stdin);
        assert_eq!(chunks, [b"ab".to_vec()]);
        assert!(!complete);
        assert!(t.calls()[0].stdin_closed);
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

    // ---- GatewayConnection (openspec change gateway-session-reuse) ----

    fn cordon() -> Request {
        Request::Cordon {}
    }

    /// The requests a channel's stdin carried after its hello.
    fn requests_sent(call: &crate::test_helpers::ssh_mocks::MockCall) -> Vec<Request> {
        let mut r = &call.stdin[..];
        let _hello: Hello = protocol::read_frame(&mut r).unwrap();
        let mut out = vec![];
        while !r.is_empty() {
            out.push(protocol::read_frame(&mut r).unwrap());
        }
        out
    }

    #[tokio::test]
    async fn two_requests_go_over_one_channel() {
        let t = MockTransport::with_events(vec![
            ChannelEvent::Stdout(response_bytes(&[ok()])),
            ChannelEvent::Stdout(response_bytes(&[ok()])),
        ]);
        let conn = GatewayConnection::new("deploy");
        conn.collect(&t, cordon()).await.unwrap();
        conn.collect(&t, cordon()).await.unwrap();
        let calls = t.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(requests_sent(&calls[0]).len(), 2);
        assert!(!calls[0].stdin_closed);
    }

    #[tokio::test]
    async fn a_session_the_gateway_ended_is_reopened_before_sending() {
        let t = MockTransport::with_responses(&[ok()]); // status, then exit
        t.push_events(vec![ChannelEvent::Stdout(response_bytes(&[ok()]))]);
        let conn = GatewayConnection::new("deploy");
        conn.collect(&t, cordon()).await.unwrap();
        conn.collect(&t, cordon()).await.unwrap();
        let calls = t.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(requests_sent(&calls[0]).len(), 1);
        assert_eq!(requests_sent(&calls[1]).len(), 1);
    }

    #[tokio::test]
    async fn a_session_lost_mid_request_is_an_error_and_not_resent() {
        // answers the first request, then ends while the second is in flight
        let t = MockTransport::with_events(vec![
            ChannelEvent::Stdout(response_bytes(&[ok()])),
            ChannelEvent::Stderr(b"gateway crashed".to_vec()),
        ]);
        t.push_events(vec![ChannelEvent::Stdout(response_bytes(&[ok()]))]);
        let conn = GatewayConnection::new("deploy");
        conn.collect(&t, cordon()).await.unwrap();
        let err = conn.collect(&t, cordon()).await.unwrap_err();
        assert!(matches!(err, GatewayError::Transport(_)), "{err}");
        assert_eq!(t.calls().len(), 1, "the lost request was resent");
        // the next request opens a new session
        conn.collect(&t, cordon()).await.unwrap();
        assert_eq!(t.calls().len(), 2);
    }

    #[tokio::test]
    async fn a_failed_request_keeps_the_session() {
        let t = MockTransport::with_events(vec![
            ChannelEvent::Stdout(response_bytes(&[Response::Status {
                success: false,
                error: Some("admission denied".into()),
            }])),
            ChannelEvent::Stdout(response_bytes(&[ok()])),
        ]);
        let conn = GatewayConnection::new("deploy");
        let err = conn.collect(&t, cordon()).await.unwrap_err();
        assert!(matches!(err, GatewayError::Failed(ref e) if e == "admission denied"));
        conn.collect(&t, cordon()).await.unwrap();
        assert_eq!(t.calls().len(), 1);
    }

    // ---- GatewayPool ----

    #[tokio::test]
    async fn pool_runs_up_to_size_requests_at_once() {
        let t = MockTransport::default().with_event_delay(std::time::Duration::from_millis(150));
        for _ in 0..4 {
            t.push_events(vec![
                ChannelEvent::Stdout(response_bytes(&[ok()])),
                ChannelEvent::Stdout(response_bytes(&[ok()])),
            ]);
        }
        let pool = GatewayPool::new("deploy", 4);
        let probe = async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert_eq!(t.calls().len(), 4, "four sessions open while in flight");
        };
        let (a, b, c, d, e, _) = tokio::join!(
            pool.collect(&t, cordon()),
            pool.collect(&t, cordon()),
            pool.collect(&t, cordon()),
            pool.collect(&t, cordon()),
            pool.collect(&t, cordon()),
            probe,
        );
        for r in [a, b, c, d, e] {
            r.unwrap();
        }
        let calls = t.calls();
        assert_eq!(calls.len(), 4, "the fifth request reused a session");
        let total: usize = calls.iter().map(|c| requests_sent(c).len()).sum();
        assert_eq!(total, 5);
    }

    #[tokio::test]
    async fn a_dead_session_in_the_pool_doesnt_affect_the_others() {
        let t = MockTransport::with_events(vec![ChannelEvent::Stderr(b"gateway crashed".to_vec())]);
        // the live session answers this and the next request; the lost one is replaced
        t.push_events(vec![
            ChannelEvent::Stdout(response_bytes(&[ok()])),
            ChannelEvent::Stdout(response_bytes(&[ok()])),
        ]);
        t.push_events(vec![ChannelEvent::Stdout(response_bytes(&[ok()]))]);
        let pool = GatewayPool::new("deploy", 2);
        let (a, b) = tokio::join!(pool.collect(&t, cordon()), pool.collect(&t, cordon()),);
        let (ok_n, err_n) = [a, b].iter().fold((0, 0), |(o, e), r| match r {
            Ok(_) => (o + 1, e),
            Err(_) => (o, e + 1),
        });
        assert_eq!((ok_n, err_n), (1, 1));
        pool.collect(&t, cordon()).await.unwrap();
        pool.collect(&t, cordon()).await.unwrap();
    }
}
