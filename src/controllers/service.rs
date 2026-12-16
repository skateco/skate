use crate::exec::ShellExec;

use crate::scheduler::cluster_ips::{in_range, usable};
use crate::skatelet::database::resource::{
    Resource, ResourceType, delete_resource, get_resource, list_resources_by_type, upsert_resource,
};
use crate::skatelet::services::dns::DnsService;
use crate::util::{NamespacedName, SkateLabels, get_skate_label_value, lock_file, metadata_name};
use anyhow::anyhow;
use k8s_openapi::api::core::v1::Service;
use log::{error, info, warn};
use sqlx::SqlitePool;
use std::collections::HashSet;
use std::error::Error;
use std::fs;
use std::net::Ipv4Addr;
use std::str::FromStr;

/// Service VIP range advertised by keepalived and used by IPVS.
pub const SERVICE_VIP_CIDR: &str = "10.30.0.0/16";
const SERVICE_VIP_START: Ipv4Addr = Ipv4Addr::new(10, 30, 0, 1);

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

        let stored = get_resource(
            &self.db,
            &ResourceType::Service,
            &name.name,
            &name.namespace,
        )
        .await?;
        let stored_ip = stored.as_ref().and_then(stored_vip);
        let local = list_resources_by_type(&self.db, &ResourceType::Service).await?;
        let held_by = |ip: Ipv4Addr| {
            local
                .iter()
                .filter(|r| r.name != name.name || r.namespace != name.namespace)
                .find(|r| stored_vip(r) == Some(ip))
                .map(|r| NamespacedName::new(&r.name, &r.namespace))
        };

        let applied = service
            .spec
            .as_ref()
            .and_then(|s| s.cluster_ip.as_deref())
            .filter(|ip| !ip.is_empty());
        let ip = match applied.and_then(|ip| Ipv4Addr::from_str(ip).ok()) {
            // the scheduler gives the IP; a Service that already clashes here keeps it
            Some(ip) if usable(ip) => {
                if stored_ip != Some(ip)
                    && let Some(other) = held_by(ip)
                {
                    return Err(anyhow!(
                        "service {}: clusterIP {} is already used by service {} on this node",
                        name,
                        ip,
                        other
                    )
                    .into());
                }
                ip
            }
            // an older CLI sends no IP, or the user's, which it didn't check
            _ => {
                if let Some(ip) = applied {
                    warn!("service {}: ignoring clusterIP {}", name, ip);
                }
                match stored_ip {
                    Some(ip) => ip,
                    None => {
                        let used: HashSet<Ipv4Addr> = local.iter().filter_map(stored_vip).collect();
                        self.allocate_vip(used)?
                    }
                }
            }
        };
        let ip = ip.to_string();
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

    /// The next VIP from the node's counter that no local Service holds. Only for a
    /// manifest without an IP, which an older CLI sends.
    fn allocate_vip(&self, used: HashSet<Ipv4Addr>) -> Result<Ipv4Addr, Box<dyn Error>> {
        let lock_path = format!("{}/keepalived/service-ips.lock", self.skate_var_path);
        let ips_path = format!("{}/keepalived/service-ips", self.skate_var_path);

        lock_file(
            &lock_path,
            Box::new(move || {
                let last = fs::read_to_string(&ips_path)
                    .ok()
                    .and_then(|s| Ipv4Addr::from_str(s.trim()).ok())
                    .map(u32::from)
                    .unwrap_or_else(|| u32::from(SERVICE_VIP_START));
                let ip = (last + 1..)
                    .take_while(|n| in_range(Ipv4Addr::from(*n)))
                    .map(Ipv4Addr::from)
                    .find(|ip| usable(*ip) && !used.contains(ip))
                    .ok_or_else(|| {
                        anyhow!("no more ips available on subnet {}", SERVICE_VIP_CIDR)
                    })?;
                info!("allocated service ip {}", ip);
                fs::write(&ips_path, ip.to_string())?;
                Ok(ip)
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

        // the sync removes the keepalived config and reloads keepalived
        self.start_sync();
        Ok(())
    }
}

/// The shared unit that syncs every service with keepalived.
pub const IPVSMON_UNIT: &str = "skate-ipvsmon.service";

/// The VIP a stored service record holds, if it is one of ours.
fn stored_vip(record: &Resource) -> Option<Ipv4Addr> {
    let ip = record.manifest["spec"]["clusterIP"].as_str()?;
    Some(Ipv4Addr::from_str(ip).ok()?).filter(|ip| usable(*ip))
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
        named("web", cluster_ip)
    }

    fn named(name: &str, cluster_ip: Option<&str>) -> Service {
        Service {
            metadata: ObjectMeta {
                name: Some(name.into()),
                namespace: Some("default".into()),
                labels: Some(BTreeMap::from([
                    ("skate.io/name".to_string(), name.to_string()),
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
    async fn an_applied_ip_outside_the_range_is_ignored() {
        let deps = TestDeps::new(None).await;
        let dir = TempDir::new();
        controller(&deps, &dir)
            .apply(&service(Some("10.96.0.10")))
            .await
            .unwrap();
        assert_eq!(stored_ip(&deps).await.as_deref(), Some("10.30.0.2"));
    }

    #[tokio::test]
    async fn the_applied_ip_is_stored_and_resolved() {
        let deps = TestDeps::new(None).await;
        let dir = TempDir::new();
        let ctrl = controller(&deps, &dir);
        ctrl.apply(&service(Some("10.30.4.4"))).await.unwrap();
        assert_eq!(stored_ip(&deps).await.as_deref(), Some("10.30.4.4"));
        assert_eq!(
            dns_lines(&dir),
            ["10.30.4.4 web.default.svc.cluster.skate # web.default.svc.cluster.skate"]
        );

        // a new IP replaces the old one and its DNS entry
        ctrl.apply(&service(Some("10.30.0.9"))).await.unwrap();
        assert_eq!(stored_ip(&deps).await.as_deref(), Some("10.30.0.9"));
        assert_eq!(
            dns_lines(&dir),
            ["10.30.0.9 web.default.svc.cluster.skate # web.default.svc.cluster.skate"]
        );
        // a manifest without an IP keeps it
        ctrl.apply(&service(None)).await.unwrap();
        assert_eq!(stored_ip(&deps).await.as_deref(), Some("10.30.0.9"));
    }

    #[tokio::test]
    async fn an_ip_another_local_service_holds_is_refused() {
        let deps = TestDeps::new(None).await;
        let dir = TempDir::new();
        let ctrl = controller(&deps, &dir);
        ctrl.apply(&named("db", Some("10.30.0.9"))).await.unwrap();
        let err = ctrl
            .apply(&service(Some("10.30.0.9")))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("10.30.0.9") && err.contains("db.default"),
            "{err}"
        );
        assert!(stored_ip(&deps).await.is_none());
    }

    #[tokio::test]
    async fn a_service_that_already_clashes_can_be_applied_again() {
        let deps = TestDeps::new(None).await;
        let dir = TempDir::new();
        let ctrl = controller(&deps, &dir);
        ctrl.apply(&service(Some("10.30.0.9"))).await.unwrap();
        // stored by an older skatelet, which didn't check
        let db = named("db", Some("10.30.0.9"));
        upsert_resource(
            &deps.db,
            &Resource {
                name: "db".into(),
                namespace: "default".into(),
                resource_type: ResourceType::Service,
                manifest: serde_json::to_value(&db).unwrap(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        ctrl.apply(&service(Some("10.30.0.9"))).await.unwrap();
    }

    #[tokio::test]
    async fn the_counter_skips_ips_local_services_hold() {
        let deps = TestDeps::new(None).await;
        let dir = TempDir::new();
        let ctrl = controller(&deps, &dir);
        ctrl.apply(&named("db", Some("10.30.0.2"))).await.unwrap();
        ctrl.apply(&named("api", Some("10.30.0.3"))).await.unwrap();
        ctrl.apply(&service(None)).await.unwrap();
        assert_eq!(stored_ip(&deps).await.as_deref(), Some("10.30.0.4"));
    }

    #[tokio::test]
    async fn delete_then_sync_reloads_keepalived() {
        use crate::skatelet::ipvs::{IpvsPaths, sync_all};
        use crate::test_helpers::exec::RecordingExec;
        use std::collections::HashSet;

        let deps = TestDeps::new(None).await;
        let dir = TempDir::new();
        let ctrl = controller(&deps, &dir);
        let paths = IpvsPaths {
            keepalived_dir: dir.path().join("keepalived"),
            run_dir: dir.path().join("run"),
        };
        fs::create_dir_all(&paths.run_dir).unwrap();
        let mut svc = service(None);
        svc.spec.as_mut().unwrap().selector = Some(BTreeMap::from([(
            "app.kubernetes.io/name".to_string(),
            "web".to_string(),
        )]));
        let backends = |_: &str| HashSet::from(["20.1.0.5".to_string()]);

        ctrl.apply(&svc).await.unwrap();
        sync_all(&deps.db, &RecordingExec::default(), &paths, &backends)
            .await
            .unwrap();
        let conf = paths.keepalived_dir.join("web.default.conf");
        assert!(conf.exists());

        ctrl.delete(&svc).await.unwrap();
        let exec = RecordingExec::default();
        sync_all(&deps.db, &exec, &paths, &backends).await.unwrap();
        assert!(!conf.exists());
        assert!(
            exec.calls()
                .contains(&"systemctl reload keepalived".to_string()),
            "{:?}",
            exec.calls()
        );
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
        assert!(conf.exists());
        assert!(stored_ip(&deps).await.is_none());
        assert!(dns_lines(&dir).is_empty());
    }
}
