//! Framed protocol used by deploy clients and the privileged gateway.
use crate::skatelet::database::resource::ResourceType;
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

pub const VERSION: u16 = 5;
pub const MAX_FRAME: usize = 1024 * 1024;
pub const MAX_TOTAL: usize = 8 * 1024 * 1024;

/// What a `GetInfo` gathers: only the parts a command uses are worked out on the node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InfoScope {
    /// The stored object kinds to report, `None` for every kind. Secrets are read from
    /// podman only when they're included.
    pub kinds: Option<Vec<ResourceType>>,
    /// List the node's pods.
    pub pods: bool,
    /// Report memory, CPU, disk, the internal IP and the podman and OVS versions.
    pub host: bool,
    /// With `pods`, list only the pods with these podman names (`<name>.<namespace>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_names: Option<Vec<String>>,
}

impl InfoScope {
    /// Everything the node knows.
    pub fn everything() -> Self {
        InfoScope {
            kinds: None,
            pods: true,
            host: true,
            pod_names: None,
        }
    }

    /// What the readiness check of pod `name` (a podman name) asks its node: that pod,
    /// and no objects or host figures (statefulsets design D6).
    pub fn one_pod(name: &str) -> Self {
        InfoScope {
            kinds: Some(vec![]),
            pods: true,
            host: false,
            pod_names: Some(vec![name.to_string()]),
        }
    }

    /// Whether objects of `kind` are included.
    pub fn includes(&self, kind: &ResourceType) -> bool {
        self.kinds.as_ref().is_none_or(|k| k.contains(kind))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub version: u16,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectRef {
    pub kind: String,
    pub namespace: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Request {
    NamespaceInventoryV1 {},
    MutateNamespaceV1 {
        mutation: crate::namespaces::Mutation,
    },
    Apply {
        manifest: String,
        prune: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<Expected>,
    },
    Delete {
        manifest: Option<String>,
        kind: Option<String>,
        name: Option<String>,
        namespace: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tombstone: Option<i64>,
    },
    ForgetTombstones {
        objects: Vec<ObjectRef>,
    },
    /// What the node knows, limited to `scope` (openspec change `scoped-refresh`, D1).
    GetInfo {
        scope: InfoScope,
    },
    // Empty struct variants, not unit variants: serde ignores deny_unknown_fields on
    // unit variants of internally tagged enums, so extra fields would be accepted.
    /// Figures only `skate ui`'s refresh asks for, kept off `GetInfo`'s path so commands
    /// and actions aren't slowed (openspec change `web-ui-node-detail`, design D1).
    GetNodeDetails {},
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
    /// Imports a volume moved from another node into podman volume `volume` of PVC
    /// `namespace/claim`. The request is followed by the volume's export (a tar),
    /// compressed as `compression` says, in [`write_chunk`] chunks ending with an empty
    /// one (openspec change `add-movable-storage-class`).
    VolumeImport {
        namespace: String,
        claim: String,
        volume: String,
        compression: String,
    },
    /// Sends volumes of PVCs that live on this node directly to `target`'s gateway, as
    /// `VolumeImport` requests over one SSH connection to the target's deploy user. The
    /// connection is authenticated with one of `keys`: the gateway relays the single
    /// signature it needs to the client as a [`SIGN_REQUEST_EVENT`] and reads the
    /// client's [`SignReply`] frame from its input. With `check_only`, it only checks
    /// that the target's SSH port answers (openspec change `add-movable-storage-class`,
    /// design D5).
    VolumeSend {
        namespace: String,
        volumes: Vec<SendVolume>,
        compression: String,
        target: SendTarget,
        /// OpenSSH public keys to offer the target, in order.
        keys: Vec<String>,
        check_only: bool,
    },
    /// Measures how fast this node sends to `target`: logs in to the target's deploy user
    /// as `VolumeSend` does, sends `bytes` of random data to its `ProbeSink`, and reports
    /// the bytes and milliseconds under [`TRANSFER_PROBE_EVENT`] (openspec change
    /// `add-movable-storage-class`, design D1).
    TransferProbe {
        target: SendTarget,
        /// OpenSSH public keys to offer the target, in order.
        keys: Vec<String>,
        bytes: u64,
    },
    /// Reads a `TransferProbe`'s data, in [`write_chunk`] chunks ending with an empty one,
    /// and discards it.
    ProbeSink {},
    Lease {
        command: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Expected {
    Absent {},
    Copy { generation: i64, hash: String },
}

impl std::fmt::Display for Expected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Expected::Absent {} => write!(f, "no copy"),
            Expected::Copy { generation, .. } => write!(f, "generation {}", generation),
        }
    }
}

pub const LEASE_EVENT: &str = "lease";
pub const LEASE_HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseHolder {
    pub deployer: String,
    pub command: String,
    pub since: String,
}

impl std::fmt::Display for LeaseHolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} ({}) since {}",
            self.deployer, self.command, self.since
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseAnswer {
    pub granted: bool,
    pub holder: Option<LeaseHolder>,
}

/// One volume of a `VolumeSend`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendVolume {
    pub claim: String,
    pub volume: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendTarget {
    pub node: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_key: Option<String>,
}

/// Key of the `Event` frame carrying a [`SignRequest`].
pub const SIGN_REQUEST_EVENT: &str = "sign-request";
/// Key of the `Event` frame a `VolumeSend` reports the bytes it sent under, as a number.
pub const VOLUME_SENT_EVENT: &str = "volume-sent";
/// Key of the `Event` frame a `VolumeSend` with `check_only` reports the volumes' total
/// size on disk under, in bytes, as a number. Missing if the size couldn't be measured.
pub const VOLUME_SIZE_EVENT: &str = "volume-size";
/// Key of the `Event` frame a `TransferProbe` reports under, as [`ProbeResult`].
pub const TRANSFER_PROBE_EVENT: &str = "transfer-probe";
/// Most bytes one `TransferProbe` sends.
pub const MAX_PROBE_BYTES: u64 = 256 * 1024 * 1024;

/// What a `TransferProbe` measured: `bytes` sent in `millis`, login excluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeResult {
    pub bytes: u64,
    pub millis: u64,
}

/// A request to sign one SSH public-key login, relayed from a node to the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignRequest {
    /// The node the login is for, as the requesting node declares it.
    pub target: String,
    /// OpenSSH public key to sign with.
    pub key: String,
    /// RSA hash algorithm (`sha256`, `sha512`), if any.
    pub hash_alg: Option<String>,
    /// The data to sign, base64: the SSH userauth request including the session id.
    pub data: String,
}

/// The client's answer to a [`SignRequest`]: the SSH signature blob, base64, or why it
/// refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignReply {
    pub signature: Option<String>,
    pub error: Option<String>,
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
    /// `/etc/machine-id`, trimmed: a stable id for the machine whatever the node is
    /// called, which names its DaemonSet pods.
    pub machine_id: String,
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

/// Largest data chunk following a request.
pub const MAX_CHUNK: usize = 1024 * 1024;

/// Writes one chunk of a data stream: a big-endian u32 length, then the bytes. An empty
/// chunk ends the stream.
pub fn write_chunk<W: Write + ?Sized>(w: &mut W, data: &[u8]) -> io::Result<()> {
    if data.len() > MAX_CHUNK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "chunk exceeds maximum size",
        ));
    }
    w.write_all(&(data.len() as u32).to_be_bytes())?;
    w.write_all(data)
}

/// Reads one chunk into `buf`. Returns `false` for the empty chunk ending the stream.
/// A stream that ends without one is an `UnexpectedEof` error: the sender went away.
pub fn read_chunk<R: Read + ?Sized>(r: &mut R, buf: &mut Vec<u8>) -> io::Result<bool> {
    let mut header = [0u8; 4];
    r.read_exact(&mut header)?;
    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_CHUNK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "chunk exceeds maximum size",
        ));
    }
    buf.resize(len, 0);
    r.read_exact(buf)?;
    Ok(len > 0)
}

/// Copies `r` to `w` as chunks, ending with the empty chunk. Returns the bytes sent.
#[cfg(test)]
pub fn copy_chunked<R: Read, W: Write>(r: &mut R, w: &mut W) -> io::Result<u64> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            write_chunk(w, &[])?;
            return Ok(total);
        }
        write_chunk(w, &buf[..n])?;
        total += n as u64;
    }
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
    fn a_one_pod_scope_carries_its_pod_name() {
        let json = serde_json::to_string(&InfoScope::one_pod("sts-db-0.web")).unwrap();
        assert_eq!(
            json,
            r#"{"kinds":[],"pods":true,"host":false,"pod_names":["sts-db-0.web"]}"#
        );
        let back: InfoScope = serde_json::from_str(&json).unwrap();
        assert_eq!(back, InfoScope::one_pod("sts-db-0.web"));
        // a scope without a filter leaves the field out
        let all = serde_json::to_string(&InfoScope::everything()).unwrap();
        assert!(!all.contains("pod_names"), "{all}");
    }

    #[test]
    fn every_request_variant_rejects_extra_fields() {
        for json in [
            r#"{"operation":"apply","manifest":"x","prune":false,"extra":1}"#,
            r#"{"operation":"apply","manifest":"x","prune":false,"expect":{"state":"absent","extra":1}}"#,
            r#"{"operation":"apply","manifest":"x","prune":false,"expect":{"state":"copy","generation":1,"hash":"h","extra":1}}"#,
            r#"{"operation":"lease","command":"apply","extra":1}"#,
            r#"{"operation":"delete","manifest":null,"kind":null,"name":null,"namespace":null,"extra":1}"#,
            r#"{"operation":"get-info","scope":{"kinds":null,"pods":true,"host":true},"extra":1}"#,
            r#"{"operation":"get-info","scope":{"kinds":null,"pods":true,"host":true,"extra":1}}"#,
            // the scope is required: older CLIs' empty requests are refused
            r#"{"operation":"get-info"}"#,
            r#"{"operation":"get-node-details","extra":1}"#,
            r#"{"operation":"logs","kind":"pod","name":"a","namespace":"b","follow":false,"extra":1}"#,
            r#"{"operation":"cordon","extra":1}"#,
            r#"{"operation":"uncordon","extra":1}"#,
            r#"{"operation":"create-job","namespace":"a","from":"cronjob/b","name":"c","wait":false,"extra":1}"#,
            r#"{"operation":"volume-import","namespace":"a","claim":"b","volume":"skate-a_b","compression":"zstd","extra":1}"#,
            r#"{"operation":"volume-send","namespace":"a","volumes":[],"compression":"zstd","target":{"node":"n","host":"h","port":22,"user":"u"},"keys":[],"check_only":false,"extra":1}"#,
            r#"{"operation":"volume-send","namespace":"a","volumes":[{"claim":"b","volume":"v","extra":1}],"compression":"zstd","target":{"node":"n","host":"h","port":22,"user":"u"},"keys":[],"check_only":false}"#,
            r#"{"operation":"volume-send","namespace":"a","volumes":[],"compression":"zstd","target":{"node":"n","host":"h","port":22,"user":"u","extra":1},"keys":[],"check_only":false}"#,
        ] {
            assert!(
                serde_json::from_str::<Request>(json).is_err(),
                "accepted extra field: {json}"
            );
        }
        // the plain forms still decode
        for json in [
            r#"{"operation":"get-info","scope":{"kinds":["Pod","Secret"],"pods":false,"host":false}}"#,
            r#"{"operation":"get-node-details"}"#,
            r#"{"operation":"apply","manifest":"x","prune":false,"expect":{"state":"absent"}}"#,
            r#"{"operation":"lease","command":"skate apply"}"#,
            r#"{"operation":"cordon"}"#,
            r#"{"operation":"uncordon"}"#,
        ] {
            serde_json::from_str::<Request>(json).unwrap();
        }
    }
    #[test]
    fn chunks_round_trip_and_end_with_an_empty_chunk() {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut wire = vec![];
        assert_eq!(copy_chunked(&mut &data[..], &mut wire).unwrap(), 200_000);
        let mut r = &wire[..];
        let mut out = vec![];
        let mut buf = vec![];
        while read_chunk(&mut r, &mut buf).unwrap() {
            out.extend_from_slice(&buf);
        }
        assert_eq!(out, data);
        assert!(r.is_empty());
    }

    #[test]
    fn a_stream_without_its_end_chunk_is_an_error() {
        let mut wire = vec![];
        write_chunk(&mut wire, b"partial").unwrap();
        let mut r = &wire[..];
        let mut buf = vec![];
        assert!(read_chunk(&mut r, &mut buf).unwrap());
        let err = read_chunk(&mut r, &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        let oversize = ((MAX_CHUNK as u32) + 1).to_be_bytes();
        assert!(read_chunk(&mut &oversize[..], &mut buf).is_err());
    }

    #[test]
    fn frame_round_trip() {
        let req = Request::Apply {
            manifest: "apiVersion: v1".into(),
            prune: false,
            expect: None,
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
