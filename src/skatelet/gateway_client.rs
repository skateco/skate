//! `skatelet gateway-client --id <name>`: the forced command for deploy keys.
//!
//! A relay only. It reads the client's hello, replaces its id with the key-bound
//! `--id`, forwards it, then copies bytes unchanged in both directions. It never
//! execs or touches files based on input. Until the gateway socket exists (group 7) it
//! connects to the socket-activated root gateway.
use crate::skatelet::protocol::{self, Hello};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::Duration;

/// How long the relay waits for the client's hello. A skate client sends it at once,
/// so this only bounds sessions that aren't skate clients (a plain `ssh` login). Once
/// the hello arrives the session has no timeout: `logs -f` may stream for hours.
pub(crate) const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) const NO_HELLO: &str = "skate gateway: expected a skate client; no request received";

/// Reads the hello within `timeout`. The read runs on its own thread, since stdin
/// can't be given a deadline; on timeout that thread is left blocked and the process
/// exits. Returns the reader so the relay can continue with the rest of the stream.
fn read_hello<CI>(client_in: CI, timeout: Duration) -> io::Result<(Hello, CI)>
where
    CI: Read + Send + 'static,
{
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut client_in = client_in;
        let hello = protocol::read_frame::<_, Hello>(&mut client_in).map(|h| (h, client_in));
        let _ = tx.send(hello);
    });
    match rx.recv_timeout(timeout) {
        Ok(Err(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
            Err(io::Error::new(io::ErrorKind::UnexpectedEof, NO_HELLO))
        }
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{} within {}s", NO_HELLO, timeout.as_secs_f32()),
        )),
        Err(RecvTimeoutError::Disconnected) => {
            Err(io::Error::other("skate gateway: hello reader failed"))
        }
    }
}

/// Relays one session. Waits up to `hello_timeout` for the client's hello, and only
/// then calls `connect` for the gateway's input and output, so a client that sends
/// nothing never holds a gateway connection. Returns once the gateway's output has
/// been fully copied to the client. The upstream copy (client to gateway) runs on its
/// own thread, since the client may keep its side open after the gateway is done; its
/// handle is returned so callers can join it, or drop it to detach.
pub(crate) fn relay<CI, CO, GI, GO>(
    id: &str,
    hello_timeout: Duration,
    client_in: CI,
    mut client_out: CO,
    connect: impl FnOnce() -> io::Result<(GI, GO)>,
) -> io::Result<JoinHandle<io::Result<u64>>>
where
    CI: Read + Send + 'static,
    CO: Write,
    GI: Write + Send + 'static,
    GO: Read,
{
    let (hello, mut client_in) = read_hello(client_in, hello_timeout)?;
    let (mut gateway_in, mut gateway_out) = connect()?;
    // the key-bound id is authoritative; whatever the client claimed is discarded
    let bound = Hello {
        version: hello.version,
        id: id.to_string(),
    };
    protocol::write_frame(&mut gateway_in, &bound)?;
    gateway_in.flush()?;

    let upstream = std::thread::spawn(move || {
        let copied = io::copy(&mut client_in, &mut gateway_in);
        let _ = gateway_in.flush();
        // dropping gateway_in closes the gateway's input (see `GatewayInput`)
        copied
    });

    copy_flushing(&mut gateway_out, &mut client_out)?;
    Ok(upstream)
}

/// Copies `from` into `to`, flushing after every read. The client's output is the
/// process's stdout, a `LineWriter` that holds anything without a newline until its
/// buffer fills; frames are binary JSON with escaped newlines, so a frame the gateway
/// sends mid-session (a volume move's sign request, a `logs -f` line) would otherwise
/// wait there until the session ends, while the gateway waits for the client.
fn copy_flushing<R: Read + ?Sized, W: Write + ?Sized>(from: &mut R, to: &mut W) -> io::Result<u64> {
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        to.write_all(&buf[..n])?;
        to.flush()?;
        total += n as u64;
    }
    to.flush()?;
    Ok(total)
}

pub(crate) const GATEWAY_SOCKET: &str = "/run/skate/gateway.sock";

/// The gateway socket's write side. The relay also holds a clone of the socket for
/// reading, so dropping this alone wouldn't close the gateway's input; it shuts down
/// writing instead, so the gateway sees the client's end of input at once (a `lease`
/// holds until then).
struct GatewayInput(UnixStream);

impl Write for GatewayInput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Drop for GatewayInput {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Write);
    }
}

pub(crate) fn gateway_client(id: &str) -> anyhow::Result<()> {
    let upstream = relay(id, HELLO_TIMEOUT, io::stdin(), io::stdout(), || {
        let gateway = UnixStream::connect(GATEWAY_SOCKET)?;
        let gateway_out = gateway.try_clone()?;
        Ok((GatewayInput(gateway), gateway_out))
    })?;
    upstream
        .join()
        .map_err(|_| anyhow::anyhow!("gateway relay thread panicked"))??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skatelet::gateway_io::tests::SharedBuf;
    use crate::skatelet::protocol::{Request, Response, VERSION};
    use std::io::Cursor;
    use std::time::Instant;

    const TEST_TIMEOUT: Duration = Duration::from_millis(200);

    /// A client that connected but never sends anything, like a plain `ssh` login.
    struct Silent;
    impl Read for Silent {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            std::thread::sleep(Duration::from_secs(3600));
            Ok(0)
        }
    }

    /// Sends `bytes` after `delay`, then EOF.
    struct Delayed {
        delay: Option<Duration>,
        bytes: Cursor<Vec<u8>>,
    }
    impl Read for Delayed {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if let Some(d) = self.delay.take() {
                std::thread::sleep(d);
            }
            self.bytes.read(buf)
        }
    }

    fn frames<T: serde::Serialize>(values: &[T]) -> Vec<u8> {
        let mut buf = vec![];
        for v in values {
            protocol::write_frame(&mut buf, v).unwrap();
        }
        buf
    }

    #[test]
    fn relay_injects_bound_id_and_forwards_bytes_unchanged() {
        let mut client_bytes = frames(&[Hello {
            version: VERSION,
            id: "mallory".into(),
        }]);
        let request = frames(&[Request::Apply {
            manifest: "kind: Pod\n".into(),
            prune: false,
            expect: None,
        }]);
        // trailing bytes that aren't a valid frame are still relayed untouched
        let raw_tail = b"\x00\x01not-a-frame\xff".to_vec();
        client_bytes.extend(&request);
        client_bytes.extend(&raw_tail);

        let gateway_reply = frames(&[
            Response::Stdout {
                data: "hi\n".into(),
            },
            Response::Status {
                success: true,
                error: None,
            },
        ]);

        let to_gateway = SharedBuf::default();
        let to_client = SharedBuf::default();
        let reply = gateway_reply.clone();
        let gw = to_gateway.clone();
        let upstream = relay(
            "ci",
            TEST_TIMEOUT,
            Cursor::new(client_bytes),
            to_client.clone(),
            move || Ok((gw, Cursor::new(reply))),
        )
        .unwrap();
        upstream.join().unwrap().unwrap();

        let sent = to_gateway.0.lock().unwrap().clone();
        let mut r = &sent[..];
        let hello: Hello = protocol::read_frame(&mut r).unwrap();
        assert_eq!(
            hello,
            Hello {
                version: VERSION,
                id: "ci".into()
            }
        );
        assert_eq!(r, [request, raw_tail].concat().as_slice());
        assert_eq!(*to_client.0.lock().unwrap(), gateway_reply);
    }

    #[test]
    fn relay_keeps_client_version_for_the_gateway_to_check() {
        let client_bytes = frames(&[Hello {
            version: 99,
            id: "ci".into(),
        }]);
        let to_gateway = SharedBuf::default();
        let gw = to_gateway.clone();
        relay(
            "ci",
            TEST_TIMEOUT,
            Cursor::new(client_bytes),
            SharedBuf::default(),
            move || Ok((gw, Cursor::new(vec![]))),
        )
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
        let sent = to_gateway.0.lock().unwrap().clone();
        let hello: Hello = protocol::read_frame(&mut &sent[..]).unwrap();
        assert_eq!(hello.version, 99);
    }

    #[test]
    fn relay_times_out_when_no_hello_arrives() {
        let start = Instant::now();
        let mut connected = false;
        let err = relay("ci", TEST_TIMEOUT, Silent, SharedBuf::default(), || {
            connected = true;
            Ok((SharedBuf::default(), Cursor::new(vec![])))
        })
        .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().starts_with(NO_HELLO), "{err}");
        assert!(!connected, "no gateway connection without a hello");
    }

    #[test]
    fn relay_reports_no_request_when_client_closes_without_hello() {
        let err = relay(
            "ci",
            TEST_TIMEOUT,
            Cursor::new(vec![]),
            SharedBuf::default(),
            || Ok((SharedBuf::default(), Cursor::new(vec![]))),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), NO_HELLO);
    }

    #[test]
    fn relay_proceeds_when_hello_arrives_before_the_timeout() {
        let hello = frames(&[Hello {
            version: VERSION,
            id: "x".into(),
        }]);
        let to_gateway = SharedBuf::default();
        let gw = to_gateway.clone();
        relay(
            "ci",
            Duration::from_secs(5),
            Delayed {
                delay: Some(Duration::from_millis(50)),
                bytes: Cursor::new(hello),
            },
            SharedBuf::default(),
            move || Ok((gw, Cursor::new(vec![]))),
        )
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
        let sent = to_gateway.0.lock().unwrap().clone();
        let hello: Hello = protocol::read_frame(&mut &sent[..]).unwrap();
        assert_eq!(hello.id, "ci");
    }

    /// The timeout covers only the hello: a session that then stays quiet for longer
    /// than it (like `logs -f` between lines) is relayed in full.
    #[test]
    fn relay_has_no_timeout_after_the_hello() {
        let mut client = frames(&[Hello {
            version: VERSION,
            id: "x".into(),
        }]);
        client.extend(b"late");
        let gateway_reply = b"streamed".to_vec();
        let to_client = SharedBuf::default();
        let to_gateway = SharedBuf::default();
        let gw = to_gateway.clone();
        let reply = gateway_reply.clone();
        relay(
            "ci",
            TEST_TIMEOUT,
            Cursor::new(client),
            to_client.clone(),
            move || {
                Ok((
                    gw,
                    Delayed {
                        delay: Some(TEST_TIMEOUT * 3),
                        bytes: Cursor::new(reply),
                    },
                ))
            },
        )
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
        assert_eq!(*to_client.0.lock().unwrap(), gateway_reply);
        assert!(to_gateway.0.lock().unwrap().ends_with(b"late"));
    }

    #[test]
    fn relay_forwards_nothing_when_hello_is_malformed() {
        let mut bad = 3u32.to_be_bytes().to_vec();
        bad.extend(b"{{{");
        let to_gateway = SharedBuf::default();
        let gw = to_gateway.clone();
        assert!(
            relay(
                "ci",
                TEST_TIMEOUT,
                Cursor::new(bad),
                SharedBuf::default(),
                move || Ok((gw, Cursor::new(vec![]))),
            )
            .is_err()
        );
        assert!(to_gateway.0.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod socket_tests {
    use super::*;
    use crate::skatelet::gateway_io::tests::SharedBuf;
    use crate::skatelet::protocol::{Response, VERSION};
    use std::io::Cursor;
    use std::os::unix::net::UnixStream;

    /// The gateway sends a frame mid-session and waits for the client's answer (a
    /// volume move's sign request), so the frame must reach the client while the
    /// gateway's side is still open. The client side is a `LineWriter`, as the
    /// process's stdout is: it would hold a short frame without a newline until the
    /// session ends, and the gateway would wait for an answer that can't come.
    #[test]
    fn relay_delivers_each_frame_before_the_gateway_finishes() {
        let mut hello = vec![];
        protocol::write_frame(
            &mut hello,
            &Hello {
                version: VERSION,
                id: "x".into(),
            },
        )
        .unwrap();
        let mut event = vec![];
        protocol::write_frame(
            &mut event,
            &Response::Event {
                data: serde_json::json!({"sign-request": "short, no newline"}),
            },
        )
        .unwrap();
        assert!(!event.contains(&b'\n'));

        let (gateway_side, mut server_side) = UnixStream::pair().unwrap();
        let gateway_out = gateway_side.try_clone().unwrap();
        let to_client = SharedBuf::default();
        let client_out = io::LineWriter::new(to_client.clone());
        let relay_thread = std::thread::spawn(move || {
            relay(
                "x",
                HELLO_TIMEOUT,
                Cursor::new(hello),
                client_out,
                move || Ok((gateway_side, gateway_out)),
            )
            .map(|_| ())
        });

        // read the whole hello: on Linux, closing a Unix socket with unread data makes
        // the peer's next read fail with ECONNRESET instead of returning end-of-file
        let bound: Hello = protocol::read_frame(&mut server_side).unwrap();
        assert_eq!(bound.id, "x");
        server_side.write_all(&event).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while to_client.0.lock().unwrap().len() < event.len() {
            assert!(
                std::time::Instant::now() < deadline,
                "the frame didn't reach the client while the gateway waited"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(*to_client.0.lock().unwrap(), event);
        drop(server_side);
        relay_thread.join().unwrap().unwrap();
    }

    #[test]
    fn relay_round_trips_over_a_real_unix_stream_pair() {
        let mut outbound = vec![];
        protocol::write_frame(
            &mut outbound,
            &Hello {
                version: VERSION,
                id: "ignored".into(),
            },
        )
        .unwrap();
        outbound.extend_from_slice(b"opaque request bytes");
        let (client_side, mut server_side) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let hello: Hello = protocol::read_frame(&mut server_side).unwrap();
            assert_eq!(hello.id, "socket-bound");
            let mut request = [0u8; 20];
            server_side.read_exact(&mut request).unwrap();
            assert_eq!(&request, b"opaque request bytes");
            let mut reply = Vec::new();
            protocol::write_frame(
                &mut reply,
                &Response::Status {
                    success: true,
                    error: None,
                },
            )
            .unwrap();
            server_side.write_all(&reply).unwrap();
        });
        let gateway_out = client_side.try_clone().unwrap();
        let client_out = SharedBuf::default();
        relay(
            "socket-bound",
            HELLO_TIMEOUT,
            Cursor::new(outbound),
            client_out.clone(),
            move || Ok((client_side, gateway_out)),
        )
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
        server.join().unwrap();
        let mut reply = &client_out.0.lock().unwrap()[..];
        let frame: Response = protocol::read_frame(&mut reply).unwrap();
        assert_eq!(
            frame,
            Response::Status {
                success: true,
                error: None
            }
        );
    }

    /// The relay reads the gateway through a clone of the socket, so the gateway only sees
    /// the client's end of input because dropping its input shuts down writing.
    #[test]
    fn dropping_the_gateway_input_ends_the_gateway_s_input() {
        let (relay_side, mut gateway_side) = UnixStream::pair().unwrap();
        let reader = relay_side.try_clone().unwrap();
        let mut input = GatewayInput(relay_side);
        input.write_all(b"x").unwrap();
        drop(input);
        let mut got = vec![];
        gateway_side.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"x");
        drop(reader);
    }
}
