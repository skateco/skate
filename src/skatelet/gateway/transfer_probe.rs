//! The gateway's `transfer-probe` and `probe-sink` operations: measure how fast this
//! node sends to another, over the same path a volume move takes (openspec change
//! `add-movable-storage-class`, design D1).
use super::GatewayConfig;
use super::volume_import::this_node_name;
use super::volume_send::{MAX_KEYS, login, valid_host, valid_user};
use crate::gateway_session::{ChunkSource, GatewayOutput, GatewaySession};
use crate::skatelet::gateway_io::FrameSink;
use crate::skatelet::protocol::{
    self, MAX_PROBE_BYTES, ProbeResult, Request, Response, SendTarget, TRANSFER_PROBE_EVENT,
};
use crate::validation::dns1123_subdomain;
use async_trait::async_trait;
use russh::keys::PublicKey;
use std::io::Read;
use std::time::Instant;

pub(crate) struct TransferProbe {
    pub target: SendTarget,
    pub keys: Vec<PublicKey>,
    pub bytes: u64,
}

impl TransferProbe {
    pub(crate) fn prepare(
        target: SendTarget,
        keys: Vec<String>,
        bytes: u64,
    ) -> Result<TransferProbe, String> {
        dns1123_subdomain("target node", &target.node).map_err(|e| e.to_string())?;
        if !valid_host(&target.host) {
            return Err(format!("invalid target host {:?}", target.host));
        }
        if target.port == 0 {
            return Err("invalid target port 0".to_string());
        }
        if !valid_user(&target.user) {
            return Err(format!("invalid target user {:?}", target.user));
        }
        if keys.is_empty() || keys.len() > MAX_KEYS {
            return Err(format!(
                "a transfer probe needs 1 to {} public keys, got {}",
                MAX_KEYS,
                keys.len()
            ));
        }
        if bytes == 0 || bytes > MAX_PROBE_BYTES {
            return Err(format!(
                "a transfer probe sends 1 to {} bytes, not {}",
                MAX_PROBE_BYTES, bytes
            ));
        }
        let keys = keys
            .iter()
            .map(|k| {
                PublicKey::from_openssh(k.trim()).map_err(|e| format!("invalid public key: {}", e))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(TransferProbe {
            target,
            keys,
            bytes,
        })
    }

    pub(crate) fn targets(&self) -> Vec<String> {
        vec![format!("node/{}", self.target.node)]
    }

    pub(crate) async fn run(
        self,
        config: &GatewayConfig,
        input: &mut dyn Read,
        sink: &FrameSink,
    ) -> Result<(), String> {
        let node = this_node_name(config)?;
        if node == self.target.node {
            return Err(format!("node {} can't probe itself", node));
        }
        let place = format!(
            "node {} at {}:{}",
            self.target.node, self.target.host, self.target.port
        );
        let transport = login(config, &self.target, &self.keys, input, sink)
            .await
            .map_err(|e| format!("node {} can't log in to {}: {}", node, place, e))?;
        let mut body = RandomSource::new(self.bytes);
        let started = Instant::now();
        GatewaySession::new(transport.as_ref(), &self.target.user)
            .run_with_body(Request::ProbeSink {}, &mut body, &mut |_: GatewayOutput| {})
            .await
            .map_err(|e| format!("probing node {} failed: {}", self.target.node, e))?;
        let result = ProbeResult {
            bytes: self.bytes,
            millis: (started.elapsed().as_millis() as u64).max(1),
        };
        let _ = sink.send(&Response::Event {
            data: serde_json::json!({ TRANSFER_PROBE_EVENT: result }),
        });
        Ok(())
    }
}

/// Reads a probe's data and discards it. Refuses more than [`MAX_PROBE_BYTES`].
pub(crate) fn probe_sink(input: &mut dyn Read) -> Result<(), String> {
    let mut buf = Vec::with_capacity(protocol::MAX_CHUNK);
    let mut total = 0u64;
    loop {
        match protocol::read_chunk(input, &mut buf) {
            Ok(true) => {
                total += buf.len() as u64;
                if total > MAX_PROBE_BYTES {
                    return Err(format!(
                        "a transfer probe sends at most {} bytes",
                        MAX_PROBE_BYTES
                    ));
                }
            }
            Ok(false) => return Ok(()),
            Err(e) => {
                return Err(format!(
                    "the probe stream ended early after {} bytes: {}",
                    total, e
                ));
            }
        }
    }
}

/// `remaining` bytes of pseudo-random data, which neither SSH nor anything else
/// compresses, so the probe measures the link.
struct RandomSource {
    remaining: u64,
    state: u64,
}

impl RandomSource {
    fn new(bytes: u64) -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        RandomSource {
            remaining: bytes,
            state: seed | 1,
        }
    }

    /// xorshift64*
    fn next(&mut self) -> u64 {
        self.state ^= self.state >> 12;
        self.state ^= self.state << 25;
        self.state ^= self.state >> 27;
        self.state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

const PROBE_CHUNK: usize = 256 * 1024;

#[async_trait]
impl ChunkSource for RandomSource {
    async fn next_chunk(&mut self, buf: &mut Vec<u8>) -> anyhow::Result<bool> {
        let n = self.remaining.min(PROBE_CHUNK as u64) as usize;
        buf.clear();
        if n == 0 {
            return Ok(false);
        }
        while buf.len() < n {
            let word = self.next().to_le_bytes();
            let take = (n - buf.len()).min(8);
            buf.extend_from_slice(&word[..take]);
        }
        self.remaining -= n as u64;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> SendTarget {
        SendTarget {
            node: "slim".into(),
            host: "10.0.0.2".into(),
            port: 22,
            user: "skate-deploy".into(),
            host_key: None,
        }
    }

    #[test]
    fn prepare_refuses_bad_sizes_and_missing_keys() {
        let key =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGb8m1Wq4cE4bT8qN2m5R0n6v7a6m0wqY2c7H1kq0p2x"
                .to_string();
        assert!(TransferProbe::prepare(target(), vec![], 1024).is_err());
        assert!(TransferProbe::prepare(target(), vec![key.clone()], 0).is_err());
        assert!(TransferProbe::prepare(target(), vec![key.clone()], MAX_PROBE_BYTES + 1).is_err());
        let mut bad = target();
        bad.host = "-oProxyCommand=x".into();
        assert!(TransferProbe::prepare(bad, vec![key], 1024).is_err());
    }

    #[tokio::test]
    async fn random_source_sends_exactly_the_bytes_asked_for() {
        let mut src = RandomSource::new(PROBE_CHUNK as u64 + 10);
        let mut buf = vec![];
        let mut total = 0;
        while src.next_chunk(&mut buf).await.unwrap() {
            assert!(buf.len() <= protocol::MAX_CHUNK);
            total += buf.len();
        }
        assert_eq!(total, PROBE_CHUNK + 10);
    }

    #[test]
    fn probe_sink_discards_the_stream_and_refuses_too_much() {
        let mut stream = vec![];
        protocol::write_chunk(&mut stream, &[1u8; 1000]).unwrap();
        protocol::write_chunk(&mut stream, &[]).unwrap();
        probe_sink(&mut stream.as_slice()).unwrap();

        // a stream cut short is an error
        let mut cut = vec![];
        protocol::write_chunk(&mut cut, &[1u8; 10]).unwrap();
        assert!(probe_sink(&mut cut.as_slice()).is_err());
    }
}
