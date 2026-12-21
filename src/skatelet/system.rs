pub(crate) mod podman;
pub(crate) mod usage;

use std::collections::BTreeMap;
use std::env::consts::ARCH;
use std::error::Error;
use sysinfo::{CpuRefreshKind, DiskKind, Disks, MemoryRefreshKind, RefreshKind, System};

use anyhow::anyhow;
use clap::{Args, Subcommand};

use crate::deps::{With, WithDB};
use crate::errors::SkateError;
use crate::exec::ShellExec;
use crate::object_list_item::ObjectListItem;
use crate::skate::{Distribution, Platform};
use crate::skatelet::cordon::is_cordoned;
use crate::skatelet::database::resource::{ResourceType, list_resources};
use crate::skatelet::protocol::InfoScope;
use crate::skatelet::system::podman::PodmanSecret;
use crate::util::{NamespacedName, SkateLabels, TryVecInto, get_skate_label_value};
use k8s_openapi::api::core::v1::Secret;
use log::error;
use podman::PodmanPodInfo;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

#[derive(Debug, Args)]
pub struct SystemArgs {
    #[command(subcommand)]
    command: SystemCommands,
}

#[derive(Debug, Subcommand)]
pub enum SystemCommands {
    #[command(about = "report system information")]
    Info(InfoArgs),
}

#[derive(Debug, Args, Clone, Copy, Default)]
pub struct InfoArgs {
    /// Include Secret values (for node administration only)
    #[arg(long)]
    pub include_secret_values: bool,
}

pub trait SystemDeps: With<dyn ShellExec> + WithDB {}

pub async fn system<D: SystemDeps>(deps: D, args: SystemArgs) -> Result<(), SkateError> {
    match args.command {
        SystemCommands::Info(args) => {
            info(deps.get_db(), deps.get(), args.include_secret_values).await?
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskInfo {
    pub available_space_mib: u64,
    pub total_space_mib: u64,
    pub disk_kind: String,
}

/// Load average over 1, 5 and 15 minutes.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoadAverage {
    pub one: f64,
    pub five: f64,
    pub fifteen: f64,
}

/// What the gateway's `GetNodeDetails` reports: figures only `skate ui` shows, kept off
/// `GetInfo` so commands and actions don't wait for them (openspec change
/// `web-ui-node-detail`, design D1).
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeDetails {
    pub load_average: LoadAverage,
    pub uptime_secs: u64,
    pub kernel_version: Option<String>,
    /// What each running container uses, from `podman stats` (openspec change `pod-usage`,
    /// design D1). Empty when podman couldn't report it, or from an older skatelet.
    #[serde(default)]
    pub containers: Vec<usage::ContainerUsage>,
}

/// This node's [`NodeDetails`]: static `sysinfo` calls, and one `podman stats`.
pub(crate) fn node_details(execer: &dyn ShellExec) -> NodeDetails {
    let load = System::load_average();
    let host_memory = System::new_with_specifics(
        RefreshKind::nothing().with_memory(MemoryRefreshKind::everything()),
    )
    .total_memory();
    let containers = match execer.exec(
        "sudo",
        &["podman", "stats", "--no-stream", "--format", "json"],
        None,
    ) {
        Ok(json) => usage::parse_stats(&json, host_memory),
        Err(e) => {
            eprintln!("failed to read container usage: {e}");
            vec![]
        }
    };
    NodeDetails {
        load_average: LoadAverage {
            one: load.one,
            five: load.five,
            fifteen: load.fifteen,
        },
        uptime_secs: System::uptime(),
        kernel_version: System::kernel_version(),
        containers,
    }
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemInfo {
    pub platform: Platform,
    pub total_memory_mib: u64,
    pub used_memory_mib: u64,
    pub total_swap_mib: u64,
    pub used_swap_mib: u64,
    pub num_cpus: usize,
    pub root_disk: Option<DiskInfo>,
    pub pods: Option<Vec<PodmanPodInfo>>,
    pub resources: Vec<ObjectListItem>,
    pub cpu_freq_mhz: u64,
    pub cpu_usage: f32,
    pub cpu_brand: String,
    pub cpu_vendor_id: String,
    pub internal_ip_address: Option<String>,
    pub hostname: String,
    #[serde(default)]
    pub cordoned: bool,
    #[serde(default)]
    pub tombstones: Vec<crate::skatelet::database::tombstone::Tombstone>,
    /// The node's route status file (openspec change `node-route-heartbeat`). `None` from
    /// a skatelet older than that change.
    #[serde(default)]
    pub routes: Option<crate::skatelet::routes::RoutesReport>,
    /// Features this skatelet supports, eg `node-ports` (openspec change
    /// `add-node-port-service`). Empty from an older skatelet.
    #[serde(default)]
    pub features: Vec<String>,
}

// TODO - have more generic ObjectMeta type for explaining existing resources

// returns (external, internal)
fn internal_ip(execer: Box<dyn ShellExec>) -> Result<Option<String>, Box<dyn Error>> {
    let iface_cmd = match execer.exec("which", &["ifconfig"], None) {
        Ok(_) => Some(
            r#"ifconfig -a | awk '
/^[a-zA-Z0-9_\-]+:/ {
  sub(/:/, "");iface=$1}
/^[[:space:]]*inet / {
  split($2, a, "/")
  print iface"  "a[1]
}'"#,
        ),
        _ => Some(
            r#"ip address|awk '
/^[0-9]+: [a-zA-Z]+[a-zA-Z0-9_\-]+:/ {
  sub(/[0-9]+:/, "");sub(/:/, "");iface=$1}
/^[[:space:]]*inet / {
  split($2, a, "/")
  print iface"  "a[1]
}'"#,
        ),
    };

    let iface_ips: Vec<_> = match iface_cmd {
        Some(cmd) => execer
            .exec("bash", &["-c", cmd], None)
            .map(|s| {
                s.split("\n")
                    .map(|l| l.split("  ").collect::<Vec<&str>>())
                    .filter(|l| l.len() == 2)
                    .map(|l| (l[0].to_string(), l[1].to_string()))
                    .collect()
            })
            .map_err(|e| anyhow!("failed to get ips: {}", e))?,
        None => {
            vec![]
        }
    };

    let internal_ip = iface_ips
        .iter()
        .find(|(iface, _)| ["eth0", "eno1"].contains(&iface.as_str()))
        .map(|(_, ip)| ip.clone())
        .unwrap_or("".to_string());

    Ok(Some(internal_ip))
}

const BYTES_IN_MIB: u64 = 2u64.pow(20);

/// Adds each pod container's configuration from one `podman container inspect` call.
/// Best effort: on failure the pods are reported without it.
fn inspect_containers(execer: &dyn ShellExec, pods: &mut [PodmanPodInfo]) {
    let ids: Vec<String> = pods
        .iter()
        .flat_map(|p| p.containers.iter().flatten())
        .map(|c| c.id.clone())
        .filter(|id| !id.is_empty())
        .collect();
    if ids.is_empty() {
        return;
    }
    let args: Vec<&str> = ["podman", "container", "inspect"]
        .into_iter()
        .chain(ids.iter().map(String::as_str))
        .collect();
    let inspected = execer
        .exec("sudo", &args, None)
        .map_err(|e| e.to_string())
        .and_then(|out| {
            serde_json::from_str::<Vec<podman::PodmanContainerInspect>>(&out)
                .map_err(|e| e.to_string())
        });
    match inspected {
        Ok(inspected) => podman::attach_runtime_specs(pods, inspected),
        Err(e) => eprintln!("failed to inspect containers: {}", e),
    }
}

async fn info(
    db: SqlitePool,
    execer: Box<dyn ShellExec>,
    include_secret_values: bool,
) -> Result<(), Box<dyn Error>> {
    let scope = crate::skatelet::protocol::InfoScope::everything();
    println!(
        "{}",
        info_json(db, execer, include_secret_values, &scope).await?
    );
    Ok(())
}

/// Builds the `system info` report as JSON. Secret values are redacted unless
/// `include_secret_values` is set (admin propagation only; never from the gateway).
pub(crate) async fn info_json(
    db: SqlitePool,
    execer: Box<dyn ShellExec>,
    include_secret_values: bool,
    scope: &InfoScope,
) -> Result<String, Box<dyn Error>> {
    // memory and CPU only: no field comes from the process list, the costliest part
    let sys = scope.host.then(|| {
        System::new_with_specifics(
            RefreshKind::nothing()
                .with_memory(MemoryRefreshKind::everything())
                .with_cpu(CpuRefreshKind::everything()),
        )
    });

    let podman_pod_info = match scope.pods {
        true => Some(list_pods(execer.as_ref(), scope.pod_names.as_deref())?),
        false => None,
    };

    let resources: Vec<ObjectListItem> = list_resources(&db).await?.try_vec_into()?;
    let resources = resources.into_iter().filter(|r| {
        !matches!(
            r.resource_type,
            ResourceType::Secret | ResourceType::Namespace
        ) && scope.includes(&r.resource_type)
    });
    let secret_info = match scope.includes(&ResourceType::Secret) {
        true => list_secrets(execer.as_ref(), include_secret_values)?,
        false => vec![],
    };
    let namespaces = if scope.includes(&ResourceType::Namespace) {
        crate::skatelet::namespaces::inventory(&db, false).await?
    } else {
        Vec::new()
    };
    let resources: Vec<_> = resources.chain(secret_info).chain(namespaces).collect();
    let tombstones = crate::skatelet::database::tombstone::list_tombstones(&db)
        .await?
        .into_iter()
        .filter(|t| scope.includes(&t.resource_type))
        .collect();

    let (internal_ip_addr, root_disk) = match scope.host {
        true => host_addresses(execer),
        false => (None, None),
    };

    let cpu = sys.as_ref().and_then(|s| s.cpus().first());
    let info = SystemInfo {
        platform: Platform {
            arch: ARCH.to_string(),
            distribution: Distribution::Unknown, // TODO
        },
        total_memory_mib: sys.as_ref().map_or(0, |s| s.total_memory() / BYTES_IN_MIB),
        used_memory_mib: sys.as_ref().map_or(0, |s| s.used_memory() / BYTES_IN_MIB),
        total_swap_mib: sys.as_ref().map_or(0, |s| s.total_swap() / BYTES_IN_MIB),
        used_swap_mib: sys.as_ref().map_or(0, |s| s.used_swap() / BYTES_IN_MIB),
        num_cpus: sys.as_ref().map_or(0, |s| s.cpus().len()),
        cpu_freq_mhz: sys
            .as_ref()
            .map_or(0, |s| s.cpus().iter().map(|c| c.frequency()).sum()),
        cpu_usage: sys.as_ref().map_or(0.0, |s| s.global_cpu_usage()),
        cpu_brand: cpu.map(|c| c.brand().to_string()).unwrap_or_default(),
        cpu_vendor_id: cpu.map(|c| c.vendor_id().to_string()).unwrap_or_default(),
        root_disk,
        pods: podman_pod_info,
        resources,
        hostname: System::host_name().unwrap_or("".to_string()),
        internal_ip_address: internal_ip_addr,
        cordoned: is_cordoned(),
        tombstones,
        routes: Some(crate::skatelet::routes::read_routes_report(
            &std::path::Path::new(crate::skatelet::VAR_PATH)
                .join(crate::skatelet::routes::ROUTES_STATUS_FILE),
            chrono::Utc::now(),
        )),
        features: vec![
            crate::scheduler::NODE_PORTS_FEATURE.to_string(),
            crate::scheduler::INGRESS_TRANSPORT_FEATURE.to_string(),
            crate::ingress_access::FEATURE.to_string(),
        ],
    };
    Ok(serde_json::to_string(&info)?)
}

/// The node's pods as podman reports them, with their containers' runtime specs.
/// Only those named in `names`, when given.
fn list_pods(
    execer: &dyn ShellExec,
    names: Option<&[String]>,
) -> Result<Vec<PodmanPodInfo>, Box<dyn Error>> {
    let pod_list_result = match execer.exec(
        "sudo",
        &[
            "podman",
            "pod",
            "ps",
            "--filter",
            "label=skate.io/namespace",
            "--format",
            "json",
        ],
        None,
    ) {
        Ok(result) => match result.as_str() {
            "" => "[]".to_string(),
            "null" => "[]".to_string(),
            _ => result,
        },
        Err(err) => {
            eprintln!("failed to list pods: {}", err);
            "[]".to_string()
        }
    };

    let mut podman_pod_info: Vec<PodmanPodInfo> = serde_json::from_str(&pod_list_result)
        .map_err(|e| anyhow!(e).context("failed to deserialize pod info"))?;
    if let Some(names) = names {
        podman_pod_info.retain(|p| names.contains(&p.name));
    }
    inspect_containers(execer, &mut podman_pod_info);
    Ok(podman_pod_info)
}

/// The node's Secrets from podman, with their values redacted unless
/// `include_secret_values`.
pub(crate) fn list_secrets(
    execer: &dyn ShellExec,
    include_secret_values: bool,
) -> Result<Vec<ObjectListItem>, Box<dyn Error>> {
    let secrets = execer
        .exec("podman", &["secret", "ls", "--noheading"], None)
        .unwrap_or_else(|e| {
            eprintln!("failed to list secrets: {}", e);
            "".to_string()
        });

    let secret_names: Vec<&str> = secrets
        .split("\n")
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 5 {
                return None;
            }
            let secret_name = parts[1];
            secret_name.rsplit_once(".").map(|(_, _)| secret_name)
        })
        .collect();

    let secret_json = if secret_names.is_empty() {
        "[]".to_string()
    } else {
        execer
            .exec(
                "podman",
                &[
                    vec!["secret", "inspect", "--showsecret"],
                    secret_names.clone(),
                ]
                .concat(),
                None,
            )
            .unwrap_or_else(|e| {
                error!("failed to get secret info for {:?}: {}", secret_names, e);
                "[]".to_string()
            })
    };

    let secret_info: Vec<PodmanSecret> = serde_json::from_str(&secret_json)
        .map_err(|e| anyhow!(e).context("failed to deserialize secret info"))?;

    let secret_info: Vec<ObjectListItem> = secret_info
        .iter()
        .filter_map(|s| {
            let manifest = match serde_yaml::from_str::<Secret>(&s.secret_data) {
                Ok(secret) => secret,
                Err(_) => return None,
            };

            let hash = get_skate_label_value(&manifest.metadata.labels, &SkateLabels::Hash)
                .unwrap_or("".to_string());

            let manifest = redact_secret_values(manifest, include_secret_values);

            let yaml = serde_yaml::to_value(&manifest).unwrap();

            Some(ObjectListItem {
                resource_type: ResourceType::Secret,
                name: NamespacedName::from(s.spec.name.as_str()),
                manifest_hash: hash,
                manifest: Some(yaml),
                generation: manifest.metadata.generation.unwrap_or_default(),
                created_at: s.created_at,
                updated_at: s.updated_at,
            })
        })
        .collect();
    Ok(secret_info)
}

/// The node's internal IP and root disk.
fn host_addresses(execer: Box<dyn ShellExec>) -> (Option<String>, Option<DiskInfo>) {
    let internal_ip_addr = internal_ip(execer).unwrap_or_else(|e| {
        eprintln!("failed to get interface ipv4 addresses: {}", e);
        None
    });

    let root_disk = Disks::new_with_refreshed_list()
        .iter()
        .find(|d| d.mount_point().to_string_lossy() == "/")
        .map(|d| DiskInfo {
            available_space_mib: d.available_space() / BYTES_IN_MIB,
            total_space_mib: d.total_space() / BYTES_IN_MIB,
            disk_kind: match d.kind() {
                DiskKind::HDD => "hdd",
                DiskKind::SSD => "ssd",
                DiskKind::Unknown(_) => "unknown",
            }
            .to_string(),
        });

    (internal_ip_addr, root_disk)
}

/// Shown in place of every Secret value that has been redacted.
pub(crate) const REDACTED_SECRET_VALUE: &str = "<redacted>";

/// Replaces Secret values with [`REDACTED_SECRET_VALUE`] unless `include_secret_values` is set.
///
/// Keys from both `data` and `stringData` are moved into `stringData` (and `data` is
/// cleared), because `data` values are bytes and are printed base64-encoded, which would
/// hide the marker. Callers compare Secrets via the `skate.io/hash` label, not the
/// redacted manifest.
pub(crate) fn redact_secret_values(mut secret: Secret, include_secret_values: bool) -> Secret {
    if include_secret_values {
        return secret;
    }
    let keys: BTreeMap<String, String> = secret
        .data
        .take()
        .into_iter()
        .flat_map(|data| data.into_keys())
        .chain(
            secret
                .string_data
                .take()
                .into_iter()
                .flat_map(|data| data.into_keys()),
        )
        .map(|key| (key, REDACTED_SECRET_VALUE.to_string()))
        .collect();
    if !keys.is_empty() {
        secret.string_data = Some(keys);
    }
    secret
}

impl SystemInfo {
    pub fn cpu_total_millis(&self) -> usize {
        self.num_cpus * 1000
    }

    pub fn cpu_usage_millis(&self) -> usize {
        let factor = self.cpu_usage / 100.0;
        let total_millis = self.cpu_total_millis();

        let result = total_millis as f32 * factor;
        result as usize
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_pod_filter_lists_and_inspects_only_those_pods() {
        use super::*;
        let ps = r#"[{"Id":"p0","Name":"sts-db-0.web","Status":"Running","Created":"2026-12-01T10:00:00+01:00","Labels":{},"Containers":[{"Id":"c0","Names":"sts-db-0.web-app","Status":"running"}]},{"Id":"p1","Name":"sts-db-1.web","Status":"Running","Created":"2026-12-01T10:00:00+01:00","Labels":{},"Containers":[{"Id":"c1","Names":"sts-db-1.web-app","Status":"running"}]}]"#;
        let inspect =
            r#"[{"Id":"c0","IsInfra":false,"Config":{},"State":{"Health":{"Status":"starting"}}}]"#;
        let exec = crate::test_helpers::exec::RecordingExec::with_responses(&[ps, inspect]);
        let pods = list_pods(&exec, Some(&["sts-db-0.web".to_string()])).unwrap();
        assert_eq!(pods.len(), 1);
        assert_eq!(pods[0].name, "sts-db-0.web");
        let calls = exec.calls();
        assert_eq!(calls[1], "sudo podman container inspect c0", "{calls:?}");
        let c = &pods[0].containers.as_ref().unwrap()[0];
        assert_eq!(
            c.runtime.as_ref().unwrap().health.as_deref(),
            Some("starting")
        );
    }

    #[test]
    fn should_get_cpu_total_millis() {
        use super::*;
        let si = SystemInfo {
            num_cpus: 4,
            ..Default::default()
        };
        assert_eq!(si.cpu_total_millis(), 4000);
    }

    #[test]
    fn should_get_cpu_usage_millis() {
        use super::*;
        let si = SystemInfo {
            num_cpus: 4,
            cpu_usage: 50.0,
            ..Default::default()
        };
        assert_eq!(si.cpu_usage_millis(), 2000);
    }

    #[test]
    fn secret_values_are_redacted_by_default_but_available_for_admin_propagation() {
        use super::*;
        use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
        use std::collections::BTreeMap;

        let secret = Secret {
            metadata: ObjectMeta::default(),
            data: Some(BTreeMap::from([(
                "binary".to_string(),
                k8s_openapi::ByteString(b"secret".to_vec()),
            )])),
            string_data: Some(BTreeMap::from([(
                "text".to_string(),
                "secret-value".to_string(),
            )])),
            ..Default::default()
        };
        let redacted = redact_secret_values(secret.clone(), false);
        assert_eq!(redacted.data, None);
        let string_data = redacted.string_data.unwrap();
        assert_eq!(string_data.len(), 2);
        assert_eq!(string_data["binary"], REDACTED_SECRET_VALUE);
        assert_eq!(string_data["text"], REDACTED_SECRET_VALUE);
        let included = redact_secret_values(secret, true);
        assert_eq!(included.data.unwrap()["binary"].0, b"secret".to_vec());
        assert_eq!(included.string_data.unwrap()["text"], "secret-value");
    }

    /// Task 2.3: the deploy `system info` report never passes a stored Namespace row
    /// through, so its grants and other annotations cannot reach a deploy response.
    /// Namespaces only come from the redacted inventory.
    #[tokio::test]
    async fn deploy_system_info_never_carries_stored_namespace_rows() {
        use super::*;
        use crate::skatelet::database::resource::{Resource, upsert_resource};
        let db = crate::test_helpers::deps::test_db().await;
        upsert_resource(
            &db,
            &Resource {
                name: "monitoring".into(),
                resource_type: ResourceType::Namespace,
                manifest: serde_json::json!({
                    "apiVersion": "v1",
                    "kind": "Namespace",
                    "metadata": {
                        "name": "monitoring",
                        "annotations": {
                            crate::namespaces::GRANTS: "hostNetwork: true",
                            "owner": "ops-secret-team",
                        },
                    },
                }),
                hash: "h".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // a row of another kind passes, so the report does list stored rows
        upsert_resource(
            &db,
            &Resource {
                name: "api".into(),
                namespace: "monitoring".into(),
                resource_type: ResourceType::Deployment,
                manifest: serde_json::json!({"kind": "Deployment", "metadata": {"name": "api-marker"}}),
                hash: "d".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        for scope in [
            InfoScope::of(&[ResourceType::Namespace]),
            InfoScope::of(&[ResourceType::Namespace, ResourceType::Deployment]),
        ] {
            let exec = crate::test_helpers::exec::RecordingExec::default();
            let json = info_json(db.clone(), Box::new(exec), false, &scope)
                .await
                .unwrap();
            assert!(!json.contains("hostNetwork"), "{json}");
            assert!(!json.contains(crate::namespaces::GRANTS), "{json}");
            assert!(!json.contains("ops-secret-team"), "{json}");
            assert_eq!(
                json.contains("api-marker"),
                scope.includes(&ResourceType::Deployment),
                "{json}"
            );
        }
    }
}
