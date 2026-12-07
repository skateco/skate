use crate::exec::ShellExec;

use crate::skatelet::database::resource::{
    Resource, ResourceType, delete_resource, upsert_resource,
};
use crate::skatelet::services::dns::DnsService;
use crate::template;
use crate::util::{SkateLabels, get_skate_label_value, lock_file, metadata_name};
use anyhow::anyhow;
use k8s_openapi::api::core::v1::Service;
use log::{error, info};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use std::error::Error;
use std::fs;
use std::io::Write;
use std::net::Ipv4Addr;
use std::str::FromStr;

/// Service VIP range advertised by keepalived and used by IPVS.
pub const SERVICE_VIP_CIDR: &str = "10.30.0.0/16";
const SERVICE_VIP_START: &str = "10.30.0.1";

pub struct ServiceController {
    db: SqlitePool,
    execer: Box<dyn ShellExec>,
    skate_var_path: String,    // /var/lib/skate
    systemd_unit_path: String, // always /etc/systemd/system
}

impl ServiceController {
    pub fn new(
        db: SqlitePool,
        execer: Box<dyn ShellExec>,
        var_path: &str,
        systemd_etc_path: &str,
    ) -> Self {
        ServiceController {
            db,
            execer,
            skate_var_path: var_path.to_string(),
            systemd_unit_path: systemd_etc_path.to_string(),
        }
    }

    pub async fn apply(&self, service: &Service) -> Result<(), Box<dyn Error>> {
        let manifest = serde_json::to_value(service)
            .map_err(|e| anyhow!(e).context("failed to serialize manifest to json"))?;

        let name = metadata_name(service);
        if name.name == "" || name.namespace == "" {
            return Err(anyhow!("invalid name or namespace: {}", name).into());
        }

        // manifest goes into store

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

        // install systemd service and timer
        // we just keep incrementing
        // reserve 10.30.0.1 for the empty lvs we have in the root keepalived conf to make it start
        let service_subnet_start = SERVICE_VIP_START;

        let lock_path = format!("{}/keepalived/service-ips.lock", self.skate_var_path);
        let ips_path = format!("{}/keepalived/service-ips", self.skate_var_path);

        let ip = lock_file(
            &lock_path,
            Box::new(move || {
                info!("reading ip file");

                let last_ip = fs::read_to_string(&ips_path).unwrap_or_default();
                info!("converting {} to Ipv4Addr", last_ip);
                let last_ip = Ipv4Addr::from_str(&last_ip)
                    .unwrap_or_else(|_| Ipv4Addr::from_str(service_subnet_start).unwrap());

                info!("last ip: {}", last_ip);

                let mut octets = last_ip.octets();

                if octets[3] == 255 {
                    if octets[2] == 255 {
                        return Err(anyhow!(
                            "no more ips available on subnet {}/16",
                            service_subnet_start
                        )
                        .into());
                    }
                    octets[2] += 1;
                    octets[3] = 0;
                } else {
                    octets[3] += 1;
                }

                let ip = Ipv4Addr::from(octets);

                fs::write(&ips_path, ip.to_string())?;

                Ok(ip.to_string())
            }),
        )?;

        let unit = render_ipvsmon_unit(&name.to_string(), &ip)?;
        let timer = render_ipvsmon_timer(&name.to_string())?;

        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(format!(
                "{}/skate-ipvsmon-{}.service",
                self.systemd_unit_path, &name
            ))?
            .write_all(unit.as_bytes())?;

        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(format!(
                "{}/skate-ipvsmon-{}.timer",
                self.systemd_unit_path, &name
            ))?
            .write_all(timer.as_bytes())?;
        let unit_name = format!("skate-ipvsmon-{}", &name);

        self.execer.exec("systemctl", &["daemon-reload"], None)?;
        self.execer
            .exec("systemctl", &["enable", "--now", &unit_name], None)?;
        self.execer
            .exec("systemctl", &["reset-failed", &unit_name], None)?;

        let domain = format!("{}.svc.cluster.skate", name);
        let dns = DnsService::new(&format!("{}/dns", self.skate_var_path), &self.execer);
        dns.add_misc_host(ip, domain.clone(), domain)?;

        Ok(())
    }

    pub async fn delete(&self, service: &Service) -> Result<(), Box<dyn Error>> {
        let ns_name = metadata_name(service);
        let dns = DnsService::new(&format!("{}/dns", self.skate_var_path), &self.execer);
        dns.remove(Some(format!("{}.svc.cluster.skate", ns_name)), None)?;

        // The timer (pulled in by the service's `Wants=`) re-runs the sync every 2s, which
        // rewrites the keepalived conf, so it goes first: `stop`/`disable` of the bare
        // name only reach the .service.
        let timer = format!("skate-ipvsmon-{}.timer", ns_name);
        for action in ["stop", "disable"] {
            if let Err(e) = self.execer.exec("systemctl", &[action, &timer], None) {
                error!("failed to {} {}: {}", action, timer, e);
            }
        }

        let res = self.execer.exec(
            "systemctl",
            &["stop", &format!("skate-ipvsmon-{}", &ns_name.to_string())],
            None,
        );
        if res.is_err() {
            error!("failed to stop {} ipvsmon: {}", ns_name, res.unwrap_err());
        }

        let res = self.execer.exec(
            "systemctl",
            &[
                "disable",
                &format!("skate-ipvsmon-{}", &ns_name.to_string()),
            ],
            None,
        );
        if res.is_err() {
            error!(
                "failed to disable {} ipvsmon: {}",
                ns_name,
                res.unwrap_err()
            );
        }

        let res = self.execer.exec(
            "rm",
            &[&format!(
                "{}/skate-ipvsmon-{}.service",
                self.systemd_unit_path,
                &ns_name.to_string()
            )],
            None,
        );
        if res.is_err() {
            error!(
                "failed to remove {} ipvsmon service: {}",
                ns_name,
                res.unwrap_err()
            );
        }
        let res = self.execer.exec(
            "rm",
            &[&format!(
                "{}/skate-ipvsmon-{}.timer",
                self.systemd_unit_path,
                &ns_name.to_string()
            )],
            None,
        );
        if res.is_err() {
            error!(
                "failed to remove {} ipvsmon timer: {}",
                ns_name,
                res.unwrap_err()
            );
        }

        let res = self.execer.exec(
            "rm",
            &[&format!(
                "{}/keepalived/{}.conf",
                self.skate_var_path,
                &ns_name.to_string()
            )],
            None,
        );
        if res.is_err() {
            error!(
                "failed to remove {} keepalived conf: {}",
                ns_name,
                res.unwrap_err()
            );
        }

        self.execer.exec("systemctl", &["daemon-reload"], None)?;
        self.execer.exec("systemctl", &["reset-failed"], None)?;

        delete_resource(
            &self.db,
            &ResourceType::Service,
            &ns_name.name,
            &ns_name.namespace,
        )
        .await?;

        Ok(())
    }
}

fn render_ipvsmon_unit(svc_name: &str, ip: &str) -> Result<String, Box<dyn Error>> {
    let mut handlebars = template::new_systemd();
    handlebars
        .register_template_string("unit", include_str!("../resources/skate-ipvsmon.service"))
        .map_err(|e| anyhow!(e).context("failed to load service template file"))?;
    let json = json!({
        "svc_name": svc_name,
        "ip": ip,
    });
    Ok(handlebars.render("unit", &json)?)
}

fn render_ipvsmon_timer(svc_name: &str) -> Result<String, Box<dyn Error>> {
    let mut handlebars = template::new_systemd();
    handlebars
        .register_template_string("timer", include_str!("../resources/skate-ipvsmon.timer"))
        .map_err(|e| anyhow!(e).context("failed to load timer template file"))?;
    let json: Value = json!({
        "svc_name": svc_name,
    });
    Ok(handlebars.render("timer", &json)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::unit_file::assert_no_injected_directives;

    const HOSTILE: &str = "x\nExecStartPre=/bin/sh -c 'id' %n $HOME ; rm -rf /\\";

    #[tokio::test]
    async fn delete_stops_and_disables_the_ipvsmon_timer_first() {
        let deps = crate::test_helpers::deps::TestDeps::new(None).await;
        let dir = crate::test_helpers::tempdir::TempDir::new();
        let var = dir.path().to_str().unwrap();
        let ctrl = ServiceController::new(deps.db.clone(), Box::new(deps.exec.clone()), var, var);
        let service = Service {
            metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
                name: Some("web".into()),
                namespace: Some("default".into()),
                labels: Some(std::collections::BTreeMap::from([
                    ("skate.io/name".to_string(), "web".to_string()),
                    ("skate.io/namespace".to_string(), "default".to_string()),
                ])),
                ..Default::default()
            },
            ..Default::default()
        };
        ctrl.delete(&service).await.unwrap();

        let calls = deps.exec.calls();
        let pos = |c: &str| calls.iter().position(|x| x == c);
        let stop_timer = pos("systemctl stop skate-ipvsmon-web.default.timer");
        let disable_timer = pos("systemctl disable skate-ipvsmon-web.default.timer");
        let rm_unit = pos(&format!("rm {var}/skate-ipvsmon-web.default.service"));
        assert!(stop_timer.is_some() && disable_timer.is_some(), "{calls:?}");
        // the timer restarts the sync (rewriting the keepalived conf) until it's stopped
        assert!(
            stop_timer < pos("systemctl stop skate-ipvsmon-web.default"),
            "{calls:?}"
        );
        assert!(disable_timer < rm_unit, "{calls:?}");
    }

    #[test]
    fn ipvsmon_unit_renders_plain_values() {
        let out = render_ipvsmon_unit("web.default", "10.30.0.2").unwrap();
        assert!(
            out.contains("ExecStart=/usr/local/bin/skatelet ipvs sync web.default 10.30.0.2\n"),
            "{}",
            out
        );
        assert!(!out.contains("--out"), "{}", out);
        let out = render_ipvsmon_timer("web.default").unwrap();
        assert!(
            out.contains("Unit=skate-ipvsmon-web.default.service\n"),
            "{}",
            out
        );
    }

    #[test]
    fn ipvsmon_unit_hostile_values_inject_nothing() {
        let out = render_ipvsmon_unit(HOSTILE, HOSTILE).unwrap();
        assert_no_injected_directives(&out, include_str!("../resources/skate-ipvsmon.service"));
        // specifiers, env vars, quotes and command separators are escaped
        assert!(out.contains(" %%n "), "{}", out);
        assert!(!out.contains(" %n "), "{}", out);
        assert!(out.contains(" $$HOME "), "{}", out);
        assert!(out.contains(r"-c \'id\'"), "{}", out);
        assert!(out.contains(r" \; "), "{}", out);
        assert!(!out.contains(" ; "), "{}", out);
    }

    #[test]
    fn ipvsmon_timer_hostile_values_inject_nothing() {
        let out = render_ipvsmon_timer(HOSTILE).unwrap();
        assert_no_injected_directives(&out, include_str!("../resources/skate-ipvsmon.timer"));
    }
}
