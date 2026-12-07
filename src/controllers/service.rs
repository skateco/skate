use crate::exec::ShellExec;

use crate::skatelet::database::resource::{
    Resource, ResourceType, delete_resource, get_resource, upsert_resource,
};
use crate::skatelet::services::dns::DnsService;
use crate::util::{SkateLabels, get_skate_label_value, lock_file, metadata_name};
use anyhow::anyhow;
use k8s_openapi::api::core::v1::Service;
use log::{error, info};
use sqlx::SqlitePool;
use std::error::Error;
use std::fs;
use std::net::Ipv4Addr;
use std::str::FromStr;

/// Service VIP range advertised by keepalived and used by IPVS.
pub const SERVICE_VIP_CIDR: &str = "10.30.0.0/16";
const SERVICE_VIP_START: &str = "10.30.0.1";

pub struct ServiceController {
    db: SqlitePool,
    execer: Box<dyn ShellExec>,
    skate_var_path: String, // /var/lib/skate
}

impl ServiceController {
    pub fn new(db: SqlitePool, execer: Box<dyn ShellExec>, var_path: &str) -> Self {
        ServiceController {
            db,
            execer,
            skate_var_path: var_path.to_string(),
        }
    }

    pub async fn apply(&self, service: &Service) -> Result<(), Box<dyn Error>> {
        let name = metadata_name(service);
        if name.name == "" || name.namespace == "" {
            return Err(anyhow!("invalid name or namespace: {}", name).into());
        }

        // the node keeps the VIP it gave the service; any applied clusterIP is replaced
        let stored = get_resource(
            &self.db,
            &ResourceType::Service,
            &name.name,
            &name.namespace,
        )
        .await?;
        let ip = match stored.as_ref().and_then(stored_vip) {
            Some(ip) => ip,
            None => self.allocate_vip()?,
        };
        let mut service = service.clone();
        let spec = service.spec.get_or_insert_with(Default::default);
        spec.cluster_ip = Some(ip.clone());
        spec.cluster_ips = None;

        let manifest = serde_json::to_value(&service)
            .map_err(|e| anyhow!(e).context("failed to serialize manifest to json"))?;
        let hash = get_skate_label_value(&service.metadata.labels, &SkateLabels::Hash)
            .unwrap_or("".to_string());
        let generation = service.metadata.generation.unwrap_or_default();

        let object = Resource {
            name: name.name.clone(),
            namespace: name.namespace.clone(),
            resource_type: ResourceType::Service,
            manifest,
            generation,
            hash,
            ..Default::default()
        };

        upsert_resource(&self.db, &object).await?;

        let domain = format!("{}.svc.cluster.skate", name);
        let dns = DnsService::new(&format!("{}/dns", self.skate_var_path), &self.execer);
        // replaced, not appended, so a re-apply doesn't add a second entry
        dns.remove(Some(domain.clone()), None)?;
        dns.add_misc_host(ip, domain.clone(), domain)?;

        self.start_sync();
        Ok(())
    }

    /// The next VIP from the node's counter. 10.30.0.1 is reserved for the empty lvs in
    /// the root keepalived conf that makes it start.
    fn allocate_vip(&self) -> Result<String, Box<dyn Error>> {
        let lock_path = format!("{}/keepalived/service-ips.lock", self.skate_var_path);
        let ips_path = format!("{}/keepalived/service-ips", self.skate_var_path);

        lock_file(
            &lock_path,
            Box::new(move || {
                let last_ip = fs::read_to_string(&ips_path).unwrap_or_default();
                let last_ip = Ipv4Addr::from_str(last_ip.trim())
                    .unwrap_or_else(|_| Ipv4Addr::from_str(SERVICE_VIP_START).unwrap());

                let mut octets = last_ip.octets();

                if octets[3] == 255 {
                    if octets[2] == 255 {
                        return Err(anyhow!(
                            "no more ips available on subnet {}",
                            SERVICE_VIP_CIDR
                        )
                        .into());
                    }
                    octets[2] += 1;
                    octets[3] = 0;
                } else {
                    octets[3] += 1;
                }

                let ip = Ipv4Addr::from(octets);
                info!("allocated service ip {}", ip);
                fs::write(&ips_path, ip.to_string())?;
                Ok(ip.to_string())
            }),
        )
    }

    /// Starts the shared sync without waiting for it, so a new or deleted service's
    /// keepalived config follows straight away rather than on the next timer tick.
    fn start_sync(&self) {
        if let Err(e) = self
            .execer
            .exec("systemctl", &["start", "--no-block", IPVSMON_UNIT], None)
        {
            error!("failed to start {}: {}", IPVSMON_UNIT, e);
        }
    }

    pub async fn delete(&self, service: &Service) -> Result<(), Box<dyn Error>> {
        let ns_name = metadata_name(service);
        let dns = DnsService::new(&format!("{}/dns", self.skate_var_path), &self.execer);
        dns.remove(Some(format!("{}.svc.cluster.skate", ns_name)), None)?;

        delete_resource(
            &self.db,
            &ResourceType::Service,
            &ns_name.name,
            &ns_name.namespace,
        )
        .await?;

        let conf = format!("{}/keepalived/{}.conf", self.skate_var_path, ns_name);
        match fs::remove_file(&conf) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => error!("failed to remove {}: {}", conf, e),
        }

        self.start_sync();
        Ok(())
    }
}

/// The shared unit that syncs every service with keepalived.
pub const IPVSMON_UNIT: &str = "skate-ipvsmon.service";

/// The VIP a stored service record holds, if it is one of ours.
fn stored_vip(record: &Resource) -> Option<String> {
    let ip = record.manifest["spec"]["clusterIP"].as_str()?;
    let ip = Ipv4Addr::from_str(ip).ok()?;
    let [a, b, ..] = ip.octets();
    let start = Ipv4Addr::from_str(SERVICE_VIP_START).ok()?;
    let [sa, sb, ..] = start.octets();
    (a == sa && b == sb && ip != start).then(|| ip.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skatelet::database::resource::get_resource;
    use crate::test_helpers::deps::TestDeps;
    use crate::test_helpers::tempdir::TempDir;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
    use std::collections::BTreeMap;

    fn service(cluster_ip: Option<&str>) -> Service {
        Service {
            metadata: ObjectMeta {
                name: Some("web".into()),
                namespace: Some("default".into()),
                labels: Some(BTreeMap::from([
                    ("skate.io/name".to_string(), "web".to_string()),
                    ("skate.io/namespace".to_string(), "default".to_string()),
                ])),
                ..Default::default()
            },
            spec: Some(k8s_openapi::api::core::v1::ServiceSpec {
                cluster_ip: cluster_ip.map(String::from),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    async fn stored_ip(deps: &TestDeps) -> Option<String> {
        let r = get_resource(&deps.db, &ResourceType::Service, "web", "default")
            .await
            .unwrap()?;
        r.manifest["spec"]["clusterIP"].as_str().map(String::from)
    }

    fn controller(deps: &TestDeps, dir: &TempDir) -> ServiceController {
        let var = dir.path().to_str().unwrap();
        fs::create_dir_all(dir.path().join("keepalived")).unwrap();
        ServiceController::new(deps.db.clone(), Box::new(deps.exec.clone()), var)
    }

    fn dns_lines(dir: &TempDir) -> Vec<String> {
        fs::read_to_string(dir.path().join("dns/addnhosts"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    #[tokio::test]
    async fn first_apply_stores_an_allocated_cluster_ip() {
        let deps = TestDeps::new(None).await;
        let dir = TempDir::new();
        controller(&deps, &dir).apply(&service(None)).await.unwrap();
        assert_eq!(stored_ip(&deps).await.as_deref(), Some("10.30.0.2"));
        assert_eq!(
            dns_lines(&dir),
            ["10.30.0.2 web.default.svc.cluster.skate # web.default.svc.cluster.skate"]
        );
    }

    #[tokio::test]
    async fn reapply_keeps_the_cluster_ip_and_dns_entry() {
        let deps = TestDeps::new(None).await;
        let dir = TempDir::new();
        let ctrl = controller(&deps, &dir);
        ctrl.apply(&service(None)).await.unwrap();
        ctrl.apply(&service(None)).await.unwrap();
        assert_eq!(stored_ip(&deps).await.as_deref(), Some("10.30.0.2"));
        assert_eq!(dns_lines(&dir).len(), 1, "{:?}", dns_lines(&dir));
    }

    #[tokio::test]
    async fn applied_cluster_ip_is_replaced() {
        let deps = TestDeps::new(None).await;
        let dir = TempDir::new();
        controller(&deps, &dir)
            .apply(&service(Some("10.96.0.10")))
            .await
            .unwrap();
        assert_eq!(stored_ip(&deps).await.as_deref(), Some("10.30.0.2"));
    }

    #[tokio::test]
    async fn apply_and_delete_touch_no_units() {
        let deps = TestDeps::new(None).await;
        let dir = TempDir::new();
        let ctrl = controller(&deps, &dir);
        ctrl.apply(&service(None)).await.unwrap();
        let conf = dir.path().join("keepalived/web.default.conf");
        fs::write(&conf, "x").unwrap();
        ctrl.delete(&service(None)).await.unwrap();

        assert_eq!(
            deps.exec.calls(),
            [
                "systemctl start --no-block skate-ipvsmon.service",
                "systemctl start --no-block skate-ipvsmon.service",
            ]
        );
        assert!(fs::read_dir(dir.path()).unwrap().all(|e| {
            !e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("skate-ipvsmon")
        }));
        assert!(!conf.exists());
        assert!(stored_ip(&deps).await.is_none());
        assert!(dns_lines(&dir).is_empty());
    }
}
