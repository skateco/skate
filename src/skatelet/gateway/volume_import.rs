//! The gateway's `volume-import` operation: the target side of a volume move (openspec
//! change `add-movable-storage-class`, design D2, D5).
//!
//! It writes a volume sent by another node into a new podman volume. It accepts only a
//! PVC whose record on this node names this node as the target of a planned move, and
//! never a PVC that already lives here, so it can't overwrite a volume in use.
use super::{GatewayConfig, GatewayDeps, NODE_NAME_FILE};
use crate::skatelet::database::resource::{ResourceType, get_resource};
use crate::skatelet::gateway_io::{FrameSink, Stream, spawn_pump};
use crate::skatelet::protocol;
use crate::storage::{
    CLAIM_LABEL, Compression, UID_BASE_LABEL, parse_volume_name, pvc_home_node, pvc_move_target,
    pvc_uid_base,
};
use crate::util::SkateLabels;
use crate::validation::{dns1123_label, dns1123_subdomain};
use k8s_openapi::api::core::v1::PersistentVolumeClaim;
use std::io::{Read, Write};
use std::process::{Child, Stdio};

pub(crate) struct VolumeImport {
    pub namespace: String,
    pub claim: String,
    pub volume: String,
    pub compression: Compression,
}

impl VolumeImport {
    /// Validates a request: names, a volume that belongs to the PVC, a known compression.
    pub(crate) fn prepare(
        namespace: String,
        claim: String,
        volume: String,
        compression: &str,
    ) -> Result<VolumeImport, String> {
        dns1123_label("namespace", &namespace).map_err(|e| e.to_string())?;
        dns1123_subdomain("claim", &claim).map_err(|e| e.to_string())?;
        match parse_volume_name(&volume) {
            Some((ns, c, _)) if ns == namespace && c == claim => {}
            _ => {
                return Err(format!(
                    "volume {:?} is not a volume of PersistentVolumeClaim {}/{}",
                    volume, namespace, claim
                ));
            }
        }
        let compression = match compression {
            "zstd" => Compression::Zstd,
            "none" => Compression::None,
            other => return Err(format!("unsupported compression {:?}", other)),
        };
        Ok(VolumeImport {
            namespace,
            claim,
            volume,
            compression,
        })
    }

    pub(crate) fn targets(&self) -> Vec<String> {
        vec![
            format!("persistentvolumeclaim/{}/{}", self.namespace, self.claim),
            format!("volume/{}", self.volume),
        ]
    }

    pub(crate) async fn run<D: GatewayDeps>(
        self,
        deps: &D,
        config: &GatewayConfig,
        input: &mut dyn Read,
        sink: &FrameSink,
    ) -> Result<(), String> {
        let base = self.check_planned(deps, config).await?;
        let podman = |args: &[&str]| podman(&config.podman, args);
        if podman(&["volume", "exists", &self.volume]).is_ok() {
            // a stale copy or an earlier partial import: this node isn't the home node
            podman(&["volume", "rm", "--force", &self.volume])?;
        }
        podman(&[
            "volume",
            "create",
            "--label",
            &format!("{}={}", SkateLabels::Namespace, self.namespace),
            "--label",
            &format!("{}={}", CLAIM_LABEL, self.claim),
            "--label",
            &format!("{}={}", UID_BASE_LABEL, base),
            &self.volume,
        ])?;
        match self.import(config, input, sink) {
            Ok(bytes) => {
                let _ = sink.output(
                    Stream::Stdout,
                    format!("imported {} bytes into volume {}\n", bytes, self.volume),
                );
                Ok(())
            }
            Err(e) => {
                let cleanup = podman(&["volume", "rm", "--force", &self.volume]);
                Err(match cleanup {
                    Ok(()) => e,
                    Err(c) => format!("{}; removing the partial volume failed: {}", e, c),
                })
            }
        }
    }

    /// The PVC's UID base, if its record on this node plans a move to this node.
    async fn check_planned<D: GatewayDeps>(
        &self,
        deps: &D,
        config: &GatewayConfig,
    ) -> Result<u64, String> {
        let pvc_name = format!("PersistentVolumeClaim {}/{}", self.namespace, self.claim);
        let node = this_node_name(config)?;
        let record = get_resource(
            &deps.get_db(),
            &ResourceType::PersistentVolumeClaim,
            &self.claim,
            &self.namespace,
        )
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{} has no record on node {}", pvc_name, node))?;
        let pvc: PersistentVolumeClaim = serde_json::from_value(record.manifest)
            .map_err(|e| format!("{} record is invalid: {}", pvc_name, e))?;
        if pvc_move_target(&pvc) != Some(node.as_str()) {
            return Err(format!(
                "no move of {} to node {} is planned",
                pvc_name, node
            ));
        }
        if pvc_home_node(&pvc) == Some(node.as_str()) {
            return Err(format!(
                "{} already lives on node {}; its volume isn't replaced",
                pvc_name, node
            ));
        }
        pvc_uid_base(&pvc).ok_or_else(|| format!("{} has no UID base", pvc_name))
    }

    /// Streams the chunked input through the decompressor into `podman volume import`.
    /// Returns the compressed bytes received.
    fn import(
        &self,
        config: &GatewayConfig,
        input: &mut dyn Read,
        sink: &FrameSink,
    ) -> Result<u64, String> {
        let spawn_err =
            |program: &str, e: std::io::Error| format!("failed to run {}: {}", program, e);
        let mut children: Vec<(String, Child)> = vec![];
        let mut pumps = vec![];
        let mut importer = crate::exec::command(&config.podman);
        importer
            .args(["volume", "import", &self.volume, "-"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // with zstd, chunks go to the decompressor, whose output is podman's input
        let mut decoder_input = None;
        match self.compression {
            Compression::Zstd => {
                let mut decoder = crate::exec::command(&config.zstd)
                    .args(["--decompress", "--stdout", "--quiet"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| spawn_err(&config.zstd, e))?;
                decoder_input = decoder.stdin.take();
                let decoded = decoder
                    .stdout
                    .take()
                    .ok_or_else(|| format!("{} has no output", config.zstd))?;
                if let Some(err) = decoder.stderr.take() {
                    pumps.push(spawn_pump(err, Stream::Stderr, sink.clone()));
                }
                children.push((config.zstd.clone(), decoder));
                importer.stdin(Stdio::from(decoded));
            }
            Compression::None => {
                importer.stdin(Stdio::piped());
            }
        }
        let mut importer = match importer.spawn() {
            Ok(i) => i,
            Err(e) => {
                for (_, mut c) in children {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                return Err(spawn_err(&config.podman, e));
            }
        };
        if let Some(out) = importer.stdout.take() {
            pumps.push(spawn_pump(out, Stream::Stdout, sink.clone()));
        }
        if let Some(err) = importer.stderr.take() {
            pumps.push(spawn_pump(err, Stream::Stderr, sink.clone()));
        }
        let feed: Option<Box<dyn Write>> = match decoder_input {
            Some(d) => Some(Box::new(d)),
            None => importer.stdin.take().map(|s| Box::new(s) as Box<dyn Write>),
        };
        children.push((config.podman.clone(), importer));

        let copied = match feed {
            Some(mut feed) => copy_stream(input, &mut feed),
            None => Err("the import has no input".to_string()),
        };
        // the feed is dropped by now: closing it lets the decompressor and podman finish
        let mut failures = vec![];
        for (program, mut child) in children {
            match child.wait() {
                Ok(status) if status.success() => {}
                Ok(status) => failures.push(format!("{} exited with {}", program, status)),
                Err(e) => failures.push(format!("failed to wait for {}: {}", program, e)),
            }
        }
        for pump in pumps {
            let _ = pump.join();
        }
        let bytes = copied?;
        if !failures.is_empty() {
            return Err(format!(
                "importing volume {} failed: {}",
                self.volume,
                failures.join("; ")
            ));
        }
        Ok(bytes)
    }
}

/// This node's name in the cluster, written by node setup.
pub(super) fn this_node_name(config: &GatewayConfig) -> Result<String, String> {
    let node = std::fs::read_to_string(config.var_path.join(NODE_NAME_FILE))
        .map(|n| n.trim().to_string())
        .unwrap_or_default();
    if node.is_empty() {
        return Err(
            "this node doesn't know its name in the cluster: run `skate upgrade node`".to_string(),
        );
    }
    Ok(node)
}

/// Copies chunks from `input` to `out` until the empty chunk ending the stream.
fn copy_stream(input: &mut dyn Read, out: &mut dyn Write) -> Result<u64, String> {
    let mut buf = Vec::with_capacity(protocol::MAX_CHUNK);
    let mut total = 0u64;
    loop {
        match protocol::read_chunk(input, &mut buf) {
            Ok(true) => {
                total += buf.len() as u64;
                out.write_all(&buf)
                    .map_err(|e| format!("writing the volume stream failed: {}", e))?;
            }
            Ok(false) => return Ok(total),
            Err(e) => {
                return Err(format!(
                    "the volume stream ended early after {} bytes: {}",
                    total, e
                ));
            }
        }
    }
}

fn podman(program: &str, args: &[&str]) -> Result<(), String> {
    let output = crate::exec::command(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to run {}: {}", program, e))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{} {} failed: {}",
            program,
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}
