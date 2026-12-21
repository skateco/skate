//! `skatelet gateway`: the only node entry point for deploy credentials.
//!
//! Reads a hello and exactly one request (see `protocol`), validates names, rejects
//! the admin-only `skate` namespace, dispatches to the existing skatelet handlers as
//! Rust calls (never via a shell or a skatelet subprocess), streams handler output
//! back as frames, finishes with a status frame and writes one audit record.
use crate::deps::With;
use crate::exec::ShellExec;
use crate::skatelet::VAR_PATH;
use crate::skatelet::apply::{ApplyDeps, apply_supported_resource, parse_resources};
use crate::skatelet::cordon::{cordon_at, uncordon_at};
use crate::skatelet::create::{CreateArgs, CreateDeps, JobArgs, create};
use crate::skatelet::database::resource::{ResourceType, get_resource, list_resources};
use crate::skatelet::database::tombstone::{
    Tombstone, delete_tombstone, get_tombstone, prune_tombstones, upsert_tombstone,
};
use crate::skatelet::delete::{DeleteArgs, DeleteDeps, Deleter};
use crate::skatelet::gateway_io::{Capture, FrameSink, Stream, dup, dup2, spawn_pump};
use crate::skatelet::protocol::{self, Hello, HostFacts, Request, Response};
use crate::skatelet::system::{SystemDeps, info_json, list_secrets, node_details};
use crate::supported_resources::SupportedResources;
use crate::util::{SkateLabels, get_skate_label_value};
use crate::validation::{dns1123_label, dns1123_subdomain, validate_resource_names};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufReader, Read};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::Stdio;
use std::str::FromStr;

/// Namespaces only the admin path (`sudo skatelet ...`) may write to.
pub(crate) const RESERVED_NAMESPACES: &[&str] = &["skate"];

pub(crate) const AUDIT_TARGET: &str = "skatelet-audit";

/// File under the var path holding this node's name in the cluster, written by node
/// setup.
pub(crate) const NODE_NAME_FILE: &str = "node_name";

/// Idle limit on each read of a socket session's input. The gateway reads only the
/// hello and the request, which a client sends at once, so this bounds a connection
/// that sends nothing without limiting how long a handler (or `logs -f`) runs: once
/// the request is read, input is never read again. `gateway-client` has its own,
/// shorter, hello timeout, so a deploy key sees its error first.
pub(crate) const SESSION_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Sets `SO_RCVTIMEO` on `fd` if it's a socket. Returns whether it was set: plain
/// stdin (direct invocation, tests) is left alone.
fn set_receive_timeout(fd: libc::c_int, timeout: std::time::Duration) -> std::io::Result<bool> {
    let tv = libc::timeval {
        tv_sec: timeout.as_secs() as libc::time_t,
        tv_usec: timeout.subsec_micros() as libc::suseconds_t,
    };
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            &tv as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ENOTSOCK) {
        return Ok(false);
    }
    Err(e)
}

/// The reason a hello read failed, naming a receive timeout plainly.
fn hello_error(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
            "no hello received before the timeout".to_string()
        }
        _ => format!("invalid hello: {}", e),
    }
}

pub(crate) trait GatewayDeps:
    ApplyDeps + DeleteDeps + SystemDeps + CreateDeps + Clone
{
}

pub(crate) struct GatewayConfig {
    /// Directory holding the CORDON marker.
    pub var_path: PathBuf,
    /// Program used for pod listing and pod logs.
    pub podman: String,
    /// Program used for cronjob logs.
    pub journalctl: String,
    /// Program used to compress sent and decompress imported volumes.
    pub zstd: String,
    pub capture: Capture,
    /// How `volume-send` reaches other nodes.
    pub connector: std::sync::Arc<dyn volume_send::TargetConnector>,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        GatewayConfig {
            var_path: PathBuf::from(VAR_PATH),
            podman: "podman".to_string(),
            journalctl: "journalctl".to_string(),
            zstd: "zstd".to_string(),
            capture: Capture::ProcessFds,
            connector: std::sync::Arc::new(volume_send::RusshConnector),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Ok,
    /// Refused before any handler ran.
    Rejected(String),
    /// A handler ran and failed (this includes admission rejections).
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuditRecord {
    pub deployer: String,
    pub operation: String,
    pub targets: Vec<String>,
    pub outcome: Outcome,
}

/// Writes an audit record to the skatelet logger (journald via syslog) under
/// `AUDIT_TARGET`. Caller-supplied strings are `{:?}`-escaped so they can't forge lines.
pub(crate) fn log_audit(record: AuditRecord) {
    let (level, outcome) = match &record.outcome {
        Outcome::Ok => (log::Level::Info, "ok".to_string()),
        Outcome::Rejected(e) => (log::Level::Warn, format!("rejected: {:?}", e)),
        Outcome::Failed(e) => (log::Level::Warn, format!("failed: {:?}", e)),
    };
    log::log!(
        target: AUDIT_TARGET,
        level,
        "audit deployer={:?} operation={:?} targets={:?} outcome={}",
        record.deployer,
        record.operation,
        record.targets,
        outcome
    );
}

enum LogSource {
    /// `podman pod logs` for one pod.
    Pod(String),
    /// `podman pod logs` for every pod labelled `skate.io/<kind>=<name>` in `namespace`.
    Owned {
        kind: String,
        name: String,
        namespace: String,
    },
    /// `journalctl -u <unit>`.
    Unit(String),
}

enum Action {
    Inventory,
    Namespace(crate::namespaces::Mutation),
    Apply(Vec<SupportedResources>, Option<protocol::Expected>),
    DeleteManifest(Vec<SupportedResources>),
    DeleteNamed {
        args: DeleteArgs,
        target: NamedTarget,
        tombstone: Option<i64>,
        deployer: String,
    },
    ForgetTombstones(Vec<(ResourceType, String, String)>),
    GetInfo(protocol::InfoScope),
    GetNodeDetails,
    Logs {
        source: LogSource,
        follow: bool,
        tail: Option<u32>,
    },
    Cordon,
    Uncordon,
    CreateJob {
        namespace: String,
        job: JobArgs,
    },
    VolumeImport(volume_import::VolumeImport),
    VolumeSend(volume_send::VolumeSend),
    TransferProbe(transfer_probe::TransferProbe),
    ProbeSink,
    Lease(lease::Lease),
}

struct NamedTarget {
    kind: String,
    namespace: String,
    name: String,
}

struct Prepared {
    action: Action,
    targets: Vec<String>,
    namespaces: BTreeSet<String>,
}

fn operation_name(req: &Request) -> String {
    serde_json::to_value(req)
        .ok()
        .and_then(|v| v.get("operation")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_string())
}

fn resource_metadata(r: &SupportedResources) -> &ObjectMeta {
    match r {
        SupportedResources::Pod(r) => &r.metadata,
        SupportedResources::Deployment(r) => &r.metadata,
        SupportedResources::DaemonSet(r) => &r.metadata,
        SupportedResources::StatefulSet(r) => &r.metadata,
        SupportedResources::Ingress(r) => &r.metadata,
        SupportedResources::CronJob(r) => &r.metadata,
        SupportedResources::Secret(r) => &r.metadata,
        SupportedResources::ConfigMap(r) => &r.metadata,
        SupportedResources::Service(r) => &r.metadata,
        SupportedResources::ClusterIssuer(r) => &r.metadata,
        SupportedResources::Namespace(r) => &r.metadata,
        SupportedResources::PersistentVolumeClaim(r) => &r.metadata,
        SupportedResources::IngressClass(r) => &r.metadata,
        SupportedResources::StorageClass(r) => &r.metadata,
    }
}

/// Metadata of the pods a resource creates, which carry their own namespace.
fn template_metadata(r: &SupportedResources) -> Option<&ObjectMeta> {
    match r {
        SupportedResources::Deployment(d) => d.spec.as_ref()?.template.metadata.as_ref(),
        SupportedResources::DaemonSet(d) => d.spec.as_ref()?.template.metadata.as_ref(),
        SupportedResources::StatefulSet(d) => d.spec.as_ref()?.template.metadata.as_ref(),
        SupportedResources::CronJob(c) => c
            .spec
            .as_ref()?
            .job_template
            .spec
            .as_ref()?
            .template
            .metadata
            .as_ref(),
        _ => None,
    }
}

fn meta_namespaces(meta: &ObjectMeta, out: &mut BTreeSet<String>) {
    // the same default skate applies in `SupportedResources::fixup`
    out.insert(
        meta.namespace
            .clone()
            .unwrap_or_else(|| "default".to_string()),
    );
    if let Some(ns) = get_skate_label_value(&meta.labels, &SkateLabels::Namespace) {
        out.insert(ns);
    }
}

/// Every namespace a resource could act on: its `metadata.namespace` (defaulting to
/// `default`), its `skate.io/namespace` label, the same for any pod template, and the
/// namespace itself for a Namespace resource.
pub(crate) fn resource_namespaces(r: &SupportedResources) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let meta = resource_metadata(r);
    if matches!(r, SupportedResources::Namespace(_)) {
        return meta.name.iter().cloned().collect();
    }
    meta_namespaces(meta, &mut out);
    if let Some(t) = template_metadata(r) {
        meta_namespaces(t, &mut out);
    }
    out
}

fn describe(r: &SupportedResources) -> String {
    if let SupportedResources::Namespace(ns) = r {
        return format!(
            "namespace/{}",
            ns.metadata.name.as_deref().unwrap_or_default()
        );
    }
    let meta = resource_metadata(r);
    let ns = get_skate_label_value(&meta.labels, &SkateLabels::Namespace).unwrap_or_default();
    let name = get_skate_label_value(&meta.labels, &SkateLabels::Name).unwrap_or_default();
    format!("{}/{}/{}", r.to_string().to_lowercase(), ns, name)
}

/// Resources from a manifest, their audit descriptions and every namespace they touch.
type ManifestPlan = (Vec<SupportedResources>, Vec<String>, BTreeSet<String>);

/// Parses and validates a manifest.
fn prepare_manifest(manifest: &str) -> Result<ManifestPlan, String> {
    let resources = parse_resources(manifest).map_err(|e| format!("invalid manifest: {}", e))?;
    if resources.is_empty() {
        return Err("manifest contains no resources".to_string());
    }
    let mut namespaces = BTreeSet::new();
    for r in &resources {
        validate_resource_names(r).map_err(|e| format!("{}: {}", r, e))?;
        if let Some(t) = template_metadata(r)
            && let Some(ns) = &t.namespace
        {
            dns1123_label("template metadata.namespace", ns).map_err(|e| e.to_string())?;
        }
        namespaces.extend(resource_namespaces(r));
    }
    let targets = resources.iter().map(describe).collect();
    Ok((resources, targets, namespaces))
}

fn prepare(req: Request) -> Result<Prepared, (Vec<String>, String)> {
    let no_targets = |e: String| (vec![], e);
    match req {
        Request::NamespaceInventoryV1 {} => Ok(node_action(Action::Inventory)),
        Request::MutateNamespaceV1 { mutation } => {
            dns1123_label("name", &mutation.name).map_err(|e| no_targets(e.to_string()))?;
            Ok(Prepared {
                targets: vec![format!("namespace/{}", mutation.name)],
                namespaces: BTreeSet::from([mutation.name.clone()]),
                action: Action::Namespace(mutation),
            })
        }
        Request::Apply {
            manifest,
            prune: _,
            expect,
        } => {
            let (resources, targets, namespaces) =
                prepare_manifest(&manifest).map_err(no_targets)?;
            if expect.is_some() && resources.len() != 1 {
                return Err((
                    targets,
                    "an apply with an expected copy must hold exactly one resource".to_string(),
                ));
            }
            Ok(Prepared {
                action: Action::Apply(resources, expect),
                targets,
                namespaces,
            })
        }
        Request::Delete {
            manifest: Some(manifest),
            kind: None,
            name: None,
            namespace: None,
            tombstone: None,
        } => {
            let (resources, targets, namespaces) =
                prepare_manifest(&manifest).map_err(no_targets)?;
            Ok(Prepared {
                action: Action::DeleteManifest(resources),
                targets,
                namespaces,
            })
        }
        Request::Delete {
            manifest: None,
            kind: Some(kind),
            name: Some(name),
            namespace: Some(namespace),
            tombstone,
        } => {
            dns1123_label("namespace", &namespace).map_err(|e| no_targets(e.to_string()))?;
            dns1123_label("name", &name).map_err(|e| no_targets(e.to_string()))?;
            let target = format!("{}/{}/{}", kind, namespace, name);
            let args = DeleteArgs::named(&kind, &name, &namespace)
                .map_err(|e| (vec![target.clone()], e))?;
            let named = NamedTarget {
                kind: kind.clone(),
                namespace: namespace.clone(),
                name: name.clone(),
            };
            let mut namespaces = BTreeSet::from([namespace]);
            if kind == "namespace" {
                namespaces.insert(name);
            }
            Ok(Prepared {
                action: Action::DeleteNamed {
                    args,
                    target: named,
                    tombstone,
                    deployer: String::new(),
                },
                targets: vec![target],
                namespaces,
            })
        }
        Request::Delete {
            manifest: Some(_),
            tombstone: Some(_),
            ..
        } => Err(no_targets(
            "a tombstone needs a delete by kind, name and namespace".to_string(),
        )),
        Request::Delete { .. } => Err(no_targets(
            "delete needs either a manifest or kind, name and namespace".to_string(),
        )),
        Request::ForgetTombstones { objects } => {
            let mut forget = vec![];
            let mut targets = vec![];
            let mut namespaces = BTreeSet::new();
            for o in objects {
                let target = format!("{}/{}/{}", o.kind, o.namespace, o.name);
                let kind = ResourceType::from_str(&o.kind)
                    .map_err(|_| (vec![target.clone()], format!("unknown kind {:?}", o.kind)))?;
                if kind == ResourceType::Namespace {
                    return Err((vec![target], "Namespaces cannot be tombstoned".into()));
                }
                dns1123_label("namespace", &o.namespace)
                    .map_err(|e| (vec![target.clone()], e.to_string()))?;
                dns1123_subdomain("name", &o.name)
                    .map_err(|e| (vec![target.clone()], e.to_string()))?;
                namespaces.insert(o.namespace.clone());
                targets.push(target);
                forget.push((kind, o.namespace, o.name));
            }
            Ok(Prepared {
                action: Action::ForgetTombstones(forget),
                targets,
                namespaces,
            })
        }
        Request::GetInfo { scope } => Ok(node_action(Action::GetInfo(scope))),
        Request::GetNodeDetails {} => Ok(node_action(Action::GetNodeDetails)),
        Request::Cordon {} => Ok(node_action(Action::Cordon)),
        Request::Uncordon {} => Ok(node_action(Action::Uncordon)),
        Request::Logs {
            kind,
            name,
            namespace,
            follow,
            tail,
        } => {
            dns1123_label("namespace", &namespace).map_err(|e| no_targets(e.to_string()))?;
            let source = match kind.as_str() {
                "pod" => {
                    dns1123_subdomain("name", &name).map_err(|e| no_targets(e.to_string()))?;
                    LogSource::Pod(format!("{}.{}", name, namespace))
                }
                "deployment" | "statefulset" | "daemonset" | "cronjob" => {
                    dns1123_label("name", &name).map_err(|e| no_targets(e.to_string()))?;
                    if kind == "cronjob" {
                        LogSource::Unit(format!("skate-cronjob-{}.{}.service", name, namespace))
                    } else {
                        LogSource::Owned {
                            kind: kind.clone(),
                            name: name.clone(),
                            namespace: namespace.clone(),
                        }
                    }
                }
                _ => return Err(no_targets(format!("unsupported kind for logs: {:?}", kind))),
            };
            Ok(Prepared {
                action: Action::Logs {
                    source,
                    follow,
                    tail,
                },
                targets: vec![format!("{}/{}/{}", kind, namespace, name)],
                namespaces: BTreeSet::from([namespace]),
            })
        }
        Request::VolumeImport {
            namespace,
            claim,
            volume,
            compression,
        } => {
            let import =
                volume_import::VolumeImport::prepare(namespace, claim, volume, &compression)
                    .map_err(no_targets)?;
            Ok(Prepared {
                targets: import.targets(),
                namespaces: BTreeSet::from([import.namespace.clone()]),
                action: Action::VolumeImport(import),
            })
        }
        Request::VolumeSend {
            namespace,
            volumes,
            compression,
            target,
            keys,
            check_only,
        } => {
            let send = volume_send::VolumeSend::prepare(
                namespace,
                volumes,
                &compression,
                target,
                keys,
                check_only,
            )
            .map_err(no_targets)?;
            Ok(Prepared {
                targets: send.targets(),
                namespaces: BTreeSet::from([send.namespace.clone()]),
                action: Action::VolumeSend(send),
            })
        }
        Request::TransferProbe {
            target,
            keys,
            bytes,
        } => {
            let probe =
                transfer_probe::TransferProbe::prepare(target, keys, bytes).map_err(no_targets)?;
            Ok(Prepared {
                targets: probe.targets(),
                namespaces: BTreeSet::new(),
                action: Action::TransferProbe(probe),
            })
        }
        Request::ProbeSink {} => Ok(node_action(Action::ProbeSink)),
        Request::Lease { command } => Ok(Prepared {
            action: Action::Lease(lease::Lease::prepare(command).map_err(no_targets)?),
            targets: vec!["lease".to_string()],
            namespaces: BTreeSet::new(),
        }),
        Request::CreateJob {
            namespace,
            from,
            name,
            wait,
        } => {
            dns1123_label("namespace", &namespace).map_err(|e| no_targets(e.to_string()))?;
            dns1123_label("name", &name).map_err(|e| no_targets(e.to_string()))?;
            let target = format!("job/{}/{}", namespace, name);
            let from_name = match from.split_once('/') {
                Some(("cronjob", from_name)) => from_name,
                _ => {
                    return Err((
                        vec![target],
                        format!("invalid from {:?}: only cronjob/<name> is supported", from),
                    ));
                }
            };
            dns1123_label("from name", from_name)
                .map_err(|e| (vec![target.clone()], e.to_string()))?;
            Ok(Prepared {
                targets: vec![target, format!("cronjob/{}/{}", namespace, from_name)],
                action: Action::CreateJob {
                    namespace: namespace.clone(),
                    job: JobArgs {
                        from: from.clone(),
                        name,
                        wait,
                    },
                },
                namespaces: BTreeSet::from([namespace]),
            })
        }
    }
}

fn node_action(action: Action) -> Prepared {
    Prepared {
        action,
        targets: vec!["node".to_string()],
        namespaces: BTreeSet::new(),
    }
}

/// Runs a set of fixed-argv commands concurrently, streaming their stdout and stderr
/// as frames. Fails if any could not start or exited unsuccessfully.
fn stream_commands(program: &str, argvs: Vec<Vec<String>>, sink: &FrameSink) -> Result<(), String> {
    let mut children = vec![];
    let mut pumps = vec![];
    let mut errors = vec![];
    for argv in argvs {
        match crate::exec::command(program)
            .args(&argv)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(mut child) => {
                if let Some(out) = child.stdout.take() {
                    pumps.push(spawn_pump(out, Stream::Stdout, sink.clone()));
                }
                if let Some(err) = child.stderr.take() {
                    pumps.push(spawn_pump(err, Stream::Stderr, sink.clone()));
                }
                children.push(child);
            }
            Err(e) => errors.push(format!("failed to run {}: {}", program, e)),
        }
    }
    for mut child in children {
        match child.wait() {
            Ok(status) if status.success() => {}
            Ok(status) => errors.push(format!("{} exited with {}", program, status)),
            Err(e) => errors.push(format!("failed to wait for {}: {}", program, e)),
        }
    }
    for pump in pumps {
        let _ = pump.join();
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn podman_logs_argv(follow: bool, tail: Option<u32>, pod: &str) -> Vec<String> {
    let mut argv: Vec<String> = ["pod", "logs", "--names", "--timestamps"]
        .map(String::from)
        .to_vec();
    if follow {
        argv.push("--follow".to_string());
    }
    if let Some(tail) = tail {
        argv.push("--tail".to_string());
        argv.push(tail.to_string());
    }
    argv.push("--".to_string());
    argv.push(pod.to_string());
    argv
}

fn run_logs<D: GatewayDeps>(
    deps: &D,
    config: &GatewayConfig,
    source: LogSource,
    follow: bool,
    tail: Option<u32>,
    sink: &FrameSink,
) -> Result<(), String> {
    match source {
        LogSource::Pod(pod) => stream_commands(
            &config.podman,
            vec![podman_logs_argv(follow, tail, &pod)],
            sink,
        ),
        LogSource::Owned {
            kind,
            name,
            namespace,
        } => {
            let execer = With::<dyn ShellExec>::get(deps);
            let kind_filter = format!("label=skate.io/{}={}", kind, name);
            let ns_filter = format!("label=skate.io/namespace={}", namespace);
            let ids = execer
                .exec(
                    &config.podman,
                    &[
                        "pod",
                        "ls",
                        "--filter",
                        &kind_filter,
                        "--filter",
                        &ns_filter,
                        "-q",
                    ],
                    None,
                )
                .map_err(|e| format!("failed to list pods: {}", e))?;
            let argvs: Vec<_> = ids
                .lines()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(|id| podman_logs_argv(follow, tail, id))
                .collect();
            if argvs.is_empty() {
                let _ = sink.output(
                    Stream::Stderr,
                    format!("no pods found for {} {}.{}\n", kind, name, namespace),
                );
                return Ok(());
            }
            stream_commands(&config.podman, argvs, sink)
        }
        LogSource::Unit(unit) => {
            let mut argv: Vec<String> = ["--output", "short-iso-precise", "--quiet"]
                .map(String::from)
                .to_vec();
            if follow {
                argv.push("-f".to_string());
            }
            argv.push("-u".to_string());
            argv.push(unit);
            stream_commands(&config.journalctl, vec![argv], sink)
        }
    }
}

/// Last whitespace-separated word of the first line, eg the version in
/// `podman version 5.2.1`. `None` if the command failed or printed nothing.
fn version_word(output: Result<String, Box<dyn std::error::Error>>) -> Option<String> {
    output
        .ok()?
        .lines()
        .next()?
        .split_whitespace()
        .last()
        .map(str::to_owned)
}

/// Host facts for `GetInfo`. Commands run with fixed argv and no caller input, and the
/// version commands only when the host's figures are asked for.
fn host_facts(execer: &dyn ShellExec, host: bool) -> HostFacts {
    let version = |cmd: &str| match host {
        true => version_word(execer.exec(cmd, &["--version"], None)),
        false => None,
    };
    HostFacts {
        hostname: sysinfo::System::host_name().unwrap_or_default(),
        machine_id: std::fs::read_to_string("/etc/machine-id")
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
        arch: std::env::consts::ARCH.to_string(),
        os: std::env::consts::OS.to_string(),
        os_release: std::fs::read_to_string("/etc/os-release").unwrap_or_default(),
        skatelet_version: crate::util::version(false),
        podman_version: version("podman"),
        ovs_version: version("ovs-vsctl"),
    }
}

async fn dispatch<D: GatewayDeps>(
    deps: &D,
    config: &GatewayConfig,
    action: Action,
    input: &mut dyn Read,
    sink: &FrameSink,
) -> Result<(), String> {
    match action {
        Action::Inventory => {
            let items = super::namespaces::inventory(&deps.get_db(), false)
                .await
                .map_err(|e| e.to_string())?;
            let json = serde_json::to_string(&items).map_err(|e| e.to_string())?;
            sink.output(Stream::Stdout, json).map_err(|e| e.to_string())
        }
        Action::Namespace(request) => super::namespaces::mutate(&deps.get_db(), &request, false)
            .await
            .map_err(|e| e.to_string()),
        Action::Apply(resources, expect) => {
            let _locked = match &expect {
                Some(expected) => {
                    let r = &resources[0];
                    let locked = lease::lock_object(&config.var_path, r)?;
                    let found = node_copy(deps, r).await?;
                    if found != *expected {
                        return Err(format!(
                            "{}: changed on this node since it was planned (expected {}, found {}); another command may be changing it, so run yours again to plan from the current state",
                            describe(r),
                            expected,
                            found
                        ));
                    }
                    Some(locked)
                }
                None => None,
            };
            for r in &resources {
                apply_supported_resource(deps.clone(), r)
                    .await
                    .map_err(|e| format!("{}: {}", describe(r), e))?;
                let kind: ResourceType = r.into();
                let name = r.name();
                delete_tombstone(&deps.get_db(), &kind, &name.namespace, &name.name)
                    .await
                    .map_err(|e| {
                        format!("{}: failed to clear its tombstone: {}", describe(r), e)
                    })?;
            }
            Ok(())
        }
        Action::DeleteManifest(resources) => {
            let deleter = Deleter { deps: deps.clone() };
            for r in &resources {
                deleter
                    .manifest_delete(r, None)
                    .await
                    .map_err(|e| format!("{}: {}", describe(r), e))?;
            }
            Ok(())
        }
        Action::DeleteNamed {
            args,
            target,
            tombstone,
            deployer,
        } => {
            let doomed = match tombstone {
                Some(_) => tombstone_targets(deps, &target).await?,
                None => vec![],
            };
            Deleter { deps: deps.clone() }
                .delete(args)
                .await
                .map_err(|e| e.to_string())?;
            match tombstone {
                Some(floor) => record_tombstones(deps, doomed, floor, &deployer).await,
                None => Ok(()),
            }
        }
        Action::ForgetTombstones(objects) => {
            let db = deps.get_db();
            for (kind, namespace, name) in &objects {
                delete_tombstone(&db, kind, namespace, name)
                    .await
                    .map_err(|e| format!("failed to forget a tombstone: {}", e))?;
            }
            Ok(())
        }
        Action::GetInfo(scope) => {
            let facts = host_facts(With::<dyn ShellExec>::get(deps).as_ref(), scope.host);
            sink.send(&Response::Event {
                data: serde_json::json!({ protocol::HOST_FACTS_EVENT: facts }),
            })
            .map_err(|e| e.to_string())?;
            // deploy path: Secret values are always redacted
            let json = info_json(
                deps.get_db(),
                With::<dyn ShellExec>::get(deps),
                false,
                &scope,
            )
            .await
            .map_err(|e| e.to_string())?;
            sink.output(Stream::Stdout, format!("{}\n", json))
                .map_err(|e| e.to_string())
        }
        Action::GetNodeDetails => {
            let details = node_details(With::<dyn ShellExec>::get(deps).as_ref());
            let json = serde_json::to_string(&details).map_err(|e| e.to_string())?;
            sink.output(Stream::Stdout, format!("{}\n", json))
                .map_err(|e| e.to_string())
        }
        Action::Logs {
            source,
            follow,
            tail,
        } => run_logs(deps, config, source, follow, tail, sink),
        Action::Cordon => cordon_at(&config.var_path).map_err(|e| e.to_string()),
        Action::Uncordon => uncordon_at(&config.var_path).map_err(|e| e.to_string()),
        Action::CreateJob { namespace, job } => {
            create(deps.clone(), CreateArgs::job(&namespace, job))
                .await
                .map_err(|e| e.to_string())
        }
        Action::VolumeImport(import) => import.run(deps, config, input, sink).await,
        Action::VolumeSend(send) => send.run(deps, config, input, sink).await,
        Action::TransferProbe(probe) => probe.run(config, input, sink).await,
        Action::ProbeSink => transfer_probe::probe_sink(input),
        Action::Lease(lease) => lease.run(&config.var_path, input, sink),
    }
}

async fn tombstone_targets<D: GatewayDeps>(
    deps: &D,
    target: &NamedTarget,
) -> Result<Vec<(ResourceType, String, String, i64)>, String> {
    let secrets = |namespace: &str| -> Result<Vec<_>, String> {
        Ok(
            list_secrets(With::<dyn ShellExec>::get(deps).as_ref(), false)
                .map_err(|e| format!("failed to list secrets: {}", e))?
                .into_iter()
                .filter(|s| s.name.namespace == namespace)
                .collect(),
        )
    };
    if target.kind == "namespace" {
        let stored = list_resources(&deps.get_db())
            .await
            .map_err(|e| format!("failed to list stored objects: {}", e))?
            .into_iter()
            .filter(|r| r.namespace == target.name && r.resource_type != ResourceType::Pod)
            .map(|r| (r.resource_type, r.namespace, r.name, r.generation));
        let secrets = secrets(&target.name)?.into_iter().map(|s| {
            (
                ResourceType::Secret,
                s.name.namespace,
                s.name.name,
                s.generation,
            )
        });
        return Ok(stored.chain(secrets).collect());
    }
    let kind = ResourceType::from_str(&target.kind)
        .map_err(|_| format!("unknown kind {:?}", target.kind))?;
    let generation = match kind {
        ResourceType::Secret => secrets(&target.namespace)?
            .into_iter()
            .find(|s| s.name.name == target.name)
            .map(|s| s.generation),
        _ => get_resource(&deps.get_db(), &kind, &target.name, &target.namespace)
            .await
            .map_err(|e| format!("failed to read the stored copy: {}", e))?
            .map(|r| r.generation),
    };
    Ok(vec![(
        kind,
        target.namespace.clone(),
        target.name.clone(),
        generation.unwrap_or_default(),
    )])
}

async fn record_tombstones<D: GatewayDeps>(
    deps: &D,
    doomed: Vec<(ResourceType, String, String, i64)>,
    floor: i64,
    deployer: &str,
) -> Result<(), String> {
    let db = deps.get_db();
    let now = chrono::Utc::now();
    for (kind, namespace, name, generation) in doomed {
        let existing = get_tombstone(&db, &kind, &namespace, &name)
            .await
            .map_err(|e| format!("failed to read a tombstone: {}", e))?
            .map(|t| t.generation)
            .unwrap_or_default();
        let tombstone = Tombstone {
            resource_type: kind,
            namespace,
            name,
            generation: floor.max(generation + 1).max(existing),
            deleted_at: now,
            deleted_by: deployer.to_string(),
        };
        upsert_tombstone(&db, &tombstone)
            .await
            .map_err(|e| format!("failed to record a tombstone: {}", e))?;
    }
    prune_tombstones(&db, now)
        .await
        .map_err(|e| format!("failed to prune tombstones: {}", e))?;
    Ok(())
}

async fn node_copy<D: GatewayDeps>(
    deps: &D,
    resource: &SupportedResources,
) -> Result<protocol::Expected, String> {
    let kind: ResourceType = resource.into();
    let name = resource.name();
    let copy = if kind == ResourceType::Secret {
        list_secrets(With::<dyn ShellExec>::get(deps).as_ref(), false)
            .map_err(|e| format!("failed to list secrets: {}", e))?
            .into_iter()
            .find(|s| s.name == name)
            .map(|s| (s.generation, s.manifest_hash))
    } else {
        get_resource(&deps.get_db(), &kind, &name.name, &name.namespace)
            .await
            .map_err(|e| format!("failed to read the stored copy: {}", e))?
            .map(|r| (r.generation, r.hash))
    };
    Ok(match copy {
        Some((generation, hash)) => protocol::Expected::Copy { generation, hash },
        None => protocol::Expected::Absent {},
    })
}

/// Serves one session: a hello, then requests one after another, each answered with
/// output frames and a status frame and producing exactly one audit record. After a
/// request the gateway waits for the next; the session ends when the client closes its
/// input or sends nothing within the read timeout, or after a request that streams or
/// reads further input. Returns whether every request succeeded.
pub(crate) async fn serve<D: GatewayDeps, R: Read>(
    deps: &D,
    config: &GatewayConfig,
    input: &mut R,
    sink: &FrameSink,
    audit: &mut dyn FnMut(AuditRecord),
) -> bool {
    let finish = |success: bool, error: Option<String>| {
        let _ = sink.send(&Response::Status { success, error });
        success
    };

    let (hello, _): (Hello, usize) = match protocol::read_frame_counted(input) {
        Ok(v) => v,
        Err(e) => {
            let error = hello_error(&e);
            audit(AuditRecord {
                deployer: String::new(),
                operation: "hello".to_string(),
                targets: vec![],
                outcome: Outcome::Rejected(error.clone()),
            });
            return finish(false, Some(error));
        }
    };
    if let Err(e) = protocol::check_hello(&hello) {
        audit(AuditRecord {
            deployer: hello.id,
            operation: "hello".to_string(),
            targets: vec![],
            outcome: Outcome::Rejected(e.clone()),
        });
        return finish(false, Some(e));
    }
    let deployer = hello.id;
    let mut all_ok = true;
    let mut first = true;
    loop {
        let request = match first {
            // the first request must come: its absence is an error, as before
            true => protocol::read_frame_counted(input),
            false => match next_frame_start(input) {
                None => return all_ok,
                Some(byte) => protocol::read_frame_counted(&mut (&[byte][..]).chain(&mut *input)),
            },
        };
        first = false;
        let (ok, ends_session) =
            serve_request(deps, config, &deployer, request, input, sink, audit).await;
        all_ok &= ok;
        if ends_session {
            return all_ok;
        }
    }
}

/// Waits for the first byte of the next request. `None` when the client closed its
/// input or sent nothing within the read timeout: the session is over.
fn next_frame_start<R: Read>(input: &mut R) -> Option<u8> {
    let mut byte = [0u8; 1];
    loop {
        match input.read(&mut byte) {
            Ok(0) => return None,
            Ok(_) => return Some(byte[0]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
}

/// Serves one request of a session. Returns whether it succeeded, and whether the
/// session must end after it (it was unreadable, or it streams or reads more input).
async fn serve_request<D: GatewayDeps, R: Read>(
    deps: &D,
    config: &GatewayConfig,
    deployer: &str,
    request: std::io::Result<(serde_json::Value, usize)>,
    input: &mut R,
    sink: &FrameSink,
    audit: &mut dyn FnMut(AuditRecord),
) -> (bool, bool) {
    let finish = |success: bool, error: Option<String>| {
        let _ = sink.send(&Response::Status { success, error });
        success
    };
    let mut reject = |operation: String, targets: Vec<String>, error: String| {
        audit(AuditRecord {
            deployer: deployer.to_string(),
            operation,
            targets,
            outcome: Outcome::Rejected(error.clone()),
        });
        finish(false, Some(error))
    };

    // Decode in two steps so a rejected operation can still be named in the audit.
    let (raw, total): (serde_json::Value, usize) = match request {
        Ok(v) => v,
        // an unreadable frame leaves the stream out of step: end the session
        Err(e) => {
            return (
                reject("unknown".into(), vec![], format!("invalid request: {}", e)),
                true,
            );
        }
    };
    if total > protocol::MAX_TOTAL {
        return (
            reject(
                "unknown".into(),
                vec![],
                "request exceeds total size limit".into(),
            ),
            true,
        );
    }
    let attempted = raw
        .get("operation")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let req: Request = match serde_json::from_value(raw) {
        Ok(req) => req,
        Err(e) => {
            return (
                reject(
                    attempted,
                    vec![],
                    format!("invalid or unsupported request: {}", e),
                ),
                false,
            );
        }
    };
    let operation = operation_name(&req);
    // these stream or read more input after the request, so nothing can follow them on
    // the session, even when they're rejected (their input would be read as a request)
    let ends_session = matches!(
        req,
        Request::Logs { .. }
            | Request::VolumeImport { .. }
            | Request::VolumeSend { .. }
            | Request::TransferProbe { .. }
            | Request::ProbeSink {}
            | Request::Lease { .. }
    );

    let mut prepared = match prepare(req) {
        Ok(p) => p,
        Err((targets, e)) => return (reject(operation, targets, e), ends_session),
    };
    if let Some(ns) = prepared
        .namespaces
        .iter()
        .find(|ns| RESERVED_NAMESPACES.contains(&ns.as_str()))
    {
        let error = format!("namespace {:?} is reserved for admin operations", ns);
        return (reject(operation, prepared.targets, error), ends_session);
    }

    // Never let generic replication, a mixed document, or a tombstone bypass
    // Namespace authorization. The dedicated write rechecks the old copy under lock.
    let authorization = async {
        match &prepared.action {
            Action::Apply(resources, _) | Action::DeleteManifest(resources)
                if resources
                    .iter()
                    .any(|r| matches!(r, SupportedResources::Namespace(_))) =>
            {
                anyhow::bail!("use the versioned Namespace operation")
            }
            Action::DeleteNamed {
                target, tombstone, ..
            } if target.kind == "namespace" => {
                anyhow::ensure!(
                    tombstone.is_none() && target.namespace == target.name,
                    "invalid namespace cleanup or tombstone"
                );
                super::namespaces::check_cleanup(&deps.get_db(), &target.name, false).await?;
            }
            Action::Namespace(request) => {
                if let crate::namespaces::Action::Apply(ns) = &request.action {
                    crate::namespaces::validate(ns)?;
                    anyhow::ensure!(
                        ns.metadata.name.as_ref() == Some(&request.name)
                            && crate::namespaces::grants(ns)?.is_none(),
                        "Namespace grants require admin access"
                    );
                }
                let inventory = super::namespaces::inventory(&deps.get_db(), false).await?;
                anyhow::ensure!(
                    !inventory
                        .iter()
                        .any(|i| i.name.name == request.name && crate::namespaces::protected(i)),
                    "protected Namespace requires admin access"
                );
            }
            _ => {}
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(e) = authorization {
        return (
            reject(operation, prepared.targets, e.to_string()),
            ends_session,
        );
    }

    match &mut prepared.action {
        Action::Lease(lease) => lease.deployer = deployer.to_string(),
        Action::DeleteNamed { deployer: d, .. } => *d = deployer.to_string(),
        _ => {}
    }

    let result = match config.capture.start(sink) {
        Ok(guard) => {
            let result = dispatch(deps, config, prepared.action, input, sink).await;
            guard.finish();
            result
        }
        Err(e) => Err(format!("failed to capture output: {}", e)),
    };

    audit(AuditRecord {
        deployer: deployer.to_string(),
        operation,
        targets: prepared.targets,
        outcome: match &result {
            Ok(()) => Outcome::Ok,
            Err(e) => Outcome::Failed(e.clone()),
        },
    });
    let ok = match result {
        Ok(()) => finish(true, None),
        Err(e) => finish(false, Some(e)),
    };
    (ok, ends_session)
}

/// `skatelet gateway` on stdin/stdout. Takes private handles on fds 0 and 1 for the
/// protocol, then points fd 0 at /dev/null so nothing a handler spawns can read the
/// request stream; fds 1 and 2 are captured into frames while a handler runs.
pub(crate) async fn gateway_stdio<D: GatewayDeps>(deps: D) -> anyhow::Result<()> {
    if let Some((uid, groups)) = socket_peer_credentials(libc::STDIN_FILENO)? {
        if !peer_is_allowed(uid, &groups) {
            log_audit(AuditRecord {
                deployer: format!("uid:{}", uid),
                operation: "peer-credentials".into(),
                targets: vec![],
                outcome: Outcome::Rejected("peer is not root or a member of skate-deploy".into()),
            });
            anyhow::bail!("gateway peer is not authorized");
        }
    }
    let input = File::from(dup(libc::STDIN_FILENO)?);
    set_receive_timeout(input.as_raw_fd(), SESSION_READ_TIMEOUT)?;
    let output = File::from(dup(libc::STDOUT_FILENO)?);
    dup2(&File::open("/dev/null")?, libc::STDIN_FILENO)?;

    let sink = FrameSink::new(output);
    serve(
        &deps,
        &GatewayConfig::default(),
        &mut BufReader::new(input),
        &sink,
        &mut log_audit,
    )
    .await;
    // the outcome is carried by the status frame and the audit record
    Ok(())
}

/// Returns `None` for ordinary stdin (unit tests and direct invocation), and the
/// connected Unix socket peer's uid plus supplementary group ids for socket activation.
#[cfg(target_os = "linux")]
fn socket_peer_credentials(fd: libc::c_int) -> anyhow::Result<Option<(u32, Vec<u32>)>> {
    #[repr(C)]
    struct PeerCred {
        pid: libc::pid_t,
        uid: libc::uid_t,
        gid: libc::gid_t,
    }
    let mut address: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut address_len = std::mem::size_of_val(&address) as libc::socklen_t;
    if unsafe {
        libc::getsockname(
            fd,
            &mut address as *mut _ as *mut libc::sockaddr,
            &mut address_len,
        )
    } == -1
    {
        let e = std::io::Error::last_os_error();
        if matches!(e.raw_os_error(), Some(libc::ENOTSOCK) | Some(libc::EBADF)) {
            return Ok(None);
        }
        return Err(e.into());
    }
    if address.ss_family as libc::c_int != libc::AF_UNIX {
        return Ok(None);
    }
    let mut cred: PeerCred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&cred) as libc::socklen_t;
    // Linux SO_PEERCRED is 17; libc omits the Linux symbol on non-Linux targets.
    if unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            17,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    } == -1
    {
        return Err(std::io::Error::last_os_error().into());
    }
    let passwd = unsafe { libc::getpwuid(cred.uid) };
    if passwd.is_null() {
        return Ok(Some((cred.uid as u32, vec![cred.gid as u32])));
    }
    let user_name = unsafe { std::ffi::CStr::from_ptr((*passwd).pw_name) };
    let mut count: libc::c_int = 0;
    unsafe {
        libc::getgrouplist(
            user_name.as_ptr(),
            cred.gid,
            std::ptr::null_mut(),
            &mut count,
        );
    }
    let mut groups = vec![0 as libc::gid_t; count.max(1) as usize];
    if unsafe {
        libc::getgrouplist(
            user_name.as_ptr(),
            cred.gid,
            groups.as_mut_ptr(),
            &mut count,
        )
    } < 0
    {
        groups.truncate(count.max(0) as usize);
    } else {
        groups.truncate(count as usize);
    }
    Ok(Some((
        cred.uid as u32,
        groups.into_iter().map(|g| g as u32).collect(),
    )))
}

#[cfg(not(target_os = "linux"))]
fn socket_peer_credentials(_fd: libc::c_int) -> anyhow::Result<Option<(u32, Vec<u32>)>> {
    Ok(None)
}

fn peer_is_allowed(uid: u32, groups: &[u32]) -> bool {
    if uid == 0 {
        return true;
    }
    let name = std::ffi::CString::new("skate-deploy").unwrap();
    let entry = unsafe { libc::getgrnam(name.as_ptr()) };
    !entry.is_null() && groups.contains(&(unsafe { (*entry).gr_gid } as u32))
}

mod lease;
mod transfer_probe;
mod volume_import;
mod volume_send;

#[cfg(test)]
mod tests;
