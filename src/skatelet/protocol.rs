//! Framed protocol used by deploy clients and the privileged gateway.
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

pub const VERSION: u16 = 1;
pub const MAX_FRAME: usize = 1024 * 1024;
pub const MAX_TOTAL: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub version: u16,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Request {
    Apply {
        manifest: String,
        prune: bool,
    },
    Delete {
        manifest: Option<String>,
        kind: Option<String>,
        name: Option<String>,
        namespace: Option<String>,
    },
    // Empty struct variants, not unit variants: serde ignores deny_unknown_fields on
    // unit variants of internally tagged enums, so extra fields would be accepted.
    GetInfo {},
    Logs {
        kind: String,
        name: String,
        namespace: String,
        follow: bool,
        #[serde(default)]
        tail: Option<u32>,
    },
    Cordon {},
    Uncordon {},
    CreateJob {
        namespace: String,
        from: String,
        name: String,
        wait: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Response {
    Stdout {
        data: String,
    },
    Stderr {
        data: String,
    },
    Event {
        data: serde_json::Value,
    },
    Status {
        success: bool,
        error: Option<String>,
    },
}

/// Key of the `Event` frame a `GetInfo` response carries its [`HostFacts`] under.
pub const HOST_FACTS_EVENT: &str = "host-facts";

/// Facts about the node that `GetInfo` reports ahead of the system info JSON, so the
/// deploy path needs no other command on the node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct HostFacts {
    pub hostname: String,
    pub arch: String,
    pub os: String,
    /// Contents of `/etc/os-release`.
    pub os_release: String,
    pub skatelet_version: String,
    pub podman_version: Option<String>,
    pub ovs_version: Option<String>,
}

pub fn write_frame<W: Write, T: Serialize>(w: &mut W, value: &T) -> io::Result<()> {
    let payload = serde_json::to_vec(value).map_err(io::Error::other)?;
    if payload.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame exceeds maximum size",
        ));
    }
    w.write_all(&(payload.len() as u32).to_be_bytes())?;
    w.write_all(&payload)
}

pub fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(r: &mut R) -> io::Result<T> {
    read_frame_counted(r).map(|(value, _)| value)
}

pub fn read_frame_counted<R: Read, T: for<'de> Deserialize<'de>>(
    r: &mut R,
) -> io::Result<(T, usize)> {
    let mut header = [0u8; 4];
    r.read_exact(&mut header)?;
    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame exceeds maximum size",
        ));
    }
    let mut payload = vec![0; len];
    r.read_exact(&mut payload)?;
    let value = serde_json::from_slice(&payload).map_err(io::Error::other)?;
    Ok((value, len + 4))
}

pub fn check_hello(hello: &Hello) -> Result<(), String> {
    if hello.version != VERSION {
        Err(format!(
            "protocol version mismatch: client {}, gateway {}",
            hello.version, VERSION
        ))
    } else if hello.id.is_empty() || hello.id.len() > 253 {
        Err("invalid deployer id".into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_request_variant_rejects_extra_fields() {
        for json in [
            r#"{"operation":"apply","manifest":"x","prune":false,"extra":1}"#,
            r#"{"operation":"delete","manifest":null,"kind":null,"name":null,"namespace":null,"extra":1}"#,
            r#"{"operation":"get-info","extra":1}"#,
            r#"{"operation":"logs","kind":"pod","name":"a","namespace":"b","follow":false,"extra":1}"#,
            r#"{"operation":"cordon","extra":1}"#,
            r#"{"operation":"uncordon","extra":1}"#,
            r#"{"operation":"create-job","namespace":"a","from":"cronjob/b","name":"c","wait":false,"extra":1}"#,
        ] {
            assert!(
                serde_json::from_str::<Request>(json).is_err(),
                "accepted extra field: {json}"
            );
        }
        // the plain forms still decode
        for json in [
            r#"{"operation":"get-info"}"#,
            r#"{"operation":"cordon"}"#,
            r#"{"operation":"uncordon"}"#,
        ] {
            serde_json::from_str::<Request>(json).unwrap();
        }
    }
    #[test]
    fn frame_round_trip() {
        let req = Request::Apply {
            manifest: "apiVersion: v1".into(),
            prune: false,
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &req).unwrap();
        assert_eq!(read_frame::<_, Request>(&mut &buf[..]).unwrap(), req);
    }
    #[test]
    fn malformed_json_rejected() {
        let mut buf = 1u32.to_be_bytes().to_vec();
        buf.push(b'{');
        assert!(read_frame::<_, Request>(&mut &buf[..]).is_err());
    }
    #[test]
    fn oversize_rejected() {
        let buf = ((MAX_FRAME as u32) + 1).to_be_bytes();
        assert!(read_frame::<_, Request>(&mut &buf[..]).is_err());
    }
    #[test]
    fn hello_version_error_names_both_versions() {
        let err = check_hello(&Hello {
            version: 99,
            id: "ci".into(),
        })
        .unwrap_err();
        assert!(err.contains("99") && err.contains(&VERSION.to_string()));
    }
}
