//! `skatelet gateway-client --id <name>`: the forced command for deploy keys.
//!
//! A relay only. It reads the client's hello, replaces its id with the key-bound
//! `--id`, forwards it, then copies bytes unchanged in both directions. It never
//! execs or touches files based on input. Until the gateway socket exists (group 7) it
//! connects to the socket-activated root gateway.
use crate::skatelet::protocol::{self, Hello};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::thread::JoinHandle;

/// Relays one session. Returns once the gateway's output has been fully copied to the
/// client. The upstream copy (client to gateway) runs on its own thread, since the
/// client may keep its side open after the gateway is done; its handle is returned so
/// callers can join it, or drop it to detach.
pub(crate) fn relay<CI, CO, GI, GO>(
    id: &str,
    mut client_in: CI,
    mut client_out: CO,
    mut gateway_in: GI,
    mut gateway_out: GO,
) -> io::Result<JoinHandle<io::Result<u64>>>
where
    CI: Read + Send + 'static,
    CO: Write,
    GI: Write + Send + 'static,
    GO: Read,
{
    let hello: Hello = protocol::read_frame(&mut client_in)?;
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
        // dropping gateway_in closes the gateway's input
        copied
    });

    io::copy(&mut gateway_out, &mut client_out)?;
    client_out.flush()?;
    Ok(upstream)
}

pub(crate) const GATEWAY_SOCKET: &str = "/run/skate/gateway.sock";

pub(crate) fn gateway_client(id: &str) -> anyhow::Result<()> {
    let gateway = UnixStream::connect(GATEWAY_SOCKET)?;
    let gateway_out = gateway.try_clone()?;
    let upstream = relay(id, io::stdin(), io::stdout(), gateway, gateway_out)?;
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
        let upstream = relay(
            "ci",
            Cursor::new(client_bytes),
            to_client.clone(),
            to_gateway.clone(),
            Cursor::new(gateway_reply.clone()),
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
        relay(
            "ci",
            Cursor::new(client_bytes),
            SharedBuf::default(),
            to_gateway.clone(),
            Cursor::new(vec![]),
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
    fn relay_forwards_nothing_when_hello_is_malformed() {
        let mut bad = 3u32.to_be_bytes().to_vec();
        bad.extend(b"{{{");
        let to_gateway = SharedBuf::default();
        assert!(
            relay(
                "ci",
                Cursor::new(bad),
                SharedBuf::default(),
                to_gateway.clone(),
                Cursor::new(vec![]),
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
            Cursor::new(outbound),
            client_out.clone(),
            client_side,
            gateway_out,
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
}
