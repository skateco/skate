use crate::exec::ShellExec;
use crate::ingress_access::{self, IngressAccess};
use k8s_openapi::api::networking::v1::IngressClass;
type Policies = std::collections::BTreeMap<String, Vec<String>>;
use crate::skatelet::VAR_PATH;
use crate::skatelet::database::resource;
use crate::skatelet::database::resource::{
    ResourceType, delete_resource, list_resources_by_type, upsert_resource,
};
use crate::spec::cert::ClusterIssuer;
use crate::util::linux::get_resolv_conf_dns;
use crate::util::{SkateLabels, get_skate_label_value, metadata_name};
use anyhow::anyhow;
use fs2::FileExt;
use itertools::Itertools;
use k8s_openapi::api::networking::v1::Ingress;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::error::Error;
use std::fs;

const MAIN: &str = include_str!("../../images/nginx-ingress/nginx.conf.tmpl");
const SERVICE: &str = include_str!("../../images/nginx-ingress/service.conf.tmpl");
const ACTIVATE: &str = include_str!("../../images/nginx-ingress/activate.sh");

pub struct IngressController {
    db: SqlitePool,
    execer: Box<dyn ShellExec>,
    ingress_path: std::path::PathBuf,
    access_path: std::path::PathBuf,
}

fn running_container(exec: &dyn ShellExec) -> Result<Option<String>, Box<dyn Error>> {
    let id = exec.exec(
        "podman",
        &[
            "ps",
            "--filter",
            "label=skate.io/namespace=skate",
            "--filter",
            "label=skate.io/daemonset=nginx-ingress",
            "-q",
        ],
        None,
    )?;
    let id = id.trim();
    if id.is_empty() {
        return Ok(None);
    }
    if id.lines().count() != 1 {
        return Err(anyhow!("expected one running ingress container").into());
    }
    Ok(Some(id.to_owned()))
}

pub(crate) fn check_metrics_support(exec: &dyn ShellExec) -> Result<(), Box<dyn Error>> {
    let id = running_container(exec)?.ok_or_else(|| anyhow!("no running ingress container"))?;
    exec.exec(
        "podman",
        &[
            "exec",
            &id,
            "/usr/local/openresty/bin/resty",
            "-I",
            "/usr/local/openresty/nginx/lua",
            "-e",
            "require('skate_metrics')",
        ],
        None,
    )?;
    Ok(())
}

impl IngressController {
    pub fn new(db: SqlitePool, execer: Box<dyn ShellExec>) -> Self {
        Self::under_root(db, execer, std::path::Path::new("/"))
    }

    pub(crate) fn under_root(
        db: SqlitePool,
        execer: Box<dyn ShellExec>,
        root: &std::path::Path,
    ) -> Self {
        IngressController {
            db,
            execer,
            access_path: root.join(crate::ingress_access::PATH.trim_start_matches('/')),
            ingress_path: root.join(VAR_PATH.trim_start_matches('/')).join("ingress"),
        }
    }

    pub async fn apply(&self, ingress: &Ingress) -> Result<(), Box<dyn Error>> {
        let fq_name = metadata_name(ingress);
        let hash =
            get_skate_label_value(&ingress.metadata.labels, &SkateLabels::Hash).unwrap_or_default();
        let generation = ingress.metadata.generation.unwrap_or_default();

        let object = resource::Resource {
            name: fq_name.name,
            namespace: fq_name.namespace,
            resource_type: resource::ResourceType::Ingress,
            manifest: serde_json::to_value(ingress)?,
            hash,
            generation,
            ..Default::default()
        };

        let _lock = self.lock().await?;
        // Render the proposed update in memory. Keep the old row on validation or
        // reload failure, without holding a SQLite write lock across Podman calls.
        self.activate(Some(&object), false).await?;
        upsert_resource(&self.db, &object).await?;
        self.clear_pending()?;
        Ok(())
    }

    pub async fn apply_class(&self, class: &IngressClass) -> Result<(), Box<dyn Error>> {
        ingress_access::ranges(class)?;
        let name = metadata_name(class);
        let object = resource::Resource {
            name: name.name,
            namespace: name.namespace,
            resource_type: ResourceType::IngressClass,
            manifest: serde_json::to_value(class)?,
            hash: get_skate_label_value(&class.metadata.labels, &SkateLabels::Hash)
                .unwrap_or_default(),
            generation: class.metadata.generation.unwrap_or_default(),
            ..Default::default()
        };
        let _lock = self.lock().await?;
        self.activate(Some(&object), false).await
    }

    /// The admin CLI preflights every node. Recheck this node under the ingress
    /// lock so a concurrent local reference cannot be deleted out from under a site.
    pub async fn delete_class(&self, name: &str) -> Result<(), Box<dyn Error>> {
        ingress_access::deletable(name)?;
        let _lock = self.lock().await?;
        for site in list_resources_by_type(&self.db, &ResourceType::Ingress).await? {
            let ingress: Ingress = serde_json::from_value(site.manifest)?;
            if ingress_access::selected(&ingress) == name {
                return Err(anyhow!(
                    "IngressClass {name} is used by {}/{}",
                    site.namespace,
                    site.name
                )
                .into());
            }
        }
        delete_resource(&self.db, &ResourceType::IngressClass, name, "skate").await?;
        Ok(())
    }

    fn root(&self) -> &std::path::Path {
        &self.ingress_path
    }

    fn try_lock(&self) -> std::io::Result<Option<fs::File>> {
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root().join(".lock"))?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(file)),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn lock(&self) -> std::io::Result<fs::File> {
        loop {
            if let Some(lock) = self.try_lock()? {
                return Ok(lock);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    fn mark_pending(&self) -> std::io::Result<()> {
        fs::write(self.root().join("activation.pending"), b"")
    }

    fn clear_pending(&self) -> std::io::Result<()> {
        match fs::remove_file(self.root().join("activation.pending")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    pub async fn delete(&self, ingress: &Ingress) -> Result<(), Box<dyn Error>> {
        let ns_name = metadata_name(ingress);
        let _lock = self.lock().await?;
        self.mark_pending()?;
        delete_resource(
            &self.db,
            &ResourceType::Ingress,
            &ns_name.name,
            &ns_name.namespace,
        )
        .await?;
        self.activate(None, false).await.map_err(|e| anyhow!(
            "Ingress {ns_name} deleted from storage, activation pending: {e}. The old route may still be served until the routes timer retries."
        ))?;
        self.clear_pending()?;
        Ok(())
    }

    pub async fn retry_pending(&self) -> Result<(), Box<dyn Error>> {
        // Never delay the routes timer behind another activation. Recheck the
        // marker under the lock in case that activation just completed.
        let pending = self.root().join("activation.pending");
        if pending.try_exists()?
            && let Some(_lock) = self.try_lock()?
            && pending.try_exists()?
        {
            self.activate(None, false).await?;
            self.clear_pending()?;
        }
        Ok(())
    }

    pub async fn reconcile(&self, setup: bool) -> Result<(), Box<dyn Error>> {
        let _lock = self.lock().await?;
        self.mark_pending()?;
        if setup
            && !self.root().join("nginx.conf").try_exists()?
            && list_resources_by_type(&self.db, &ResourceType::Ingress)
                .await?
                .is_empty()
        {
            // The routes timer installs metrics once the new node starts ingress.
            if self.access_path.try_exists()?
                && IngressAccess::load(&self.access_path)?
                    .metrics
                    .is_some_and(|m| m.enabled)
            {
                return Ok(());
            }
        } else {
            self.activate(None, setup).await?;
        }
        self.clear_pending()?;
        Ok(())
    }

    async fn activate(
        &self,
        proposed: Option<&resource::Resource>,
        setup: bool,
    ) -> Result<(), Box<dyn Error>> {
        let mut ingresses = list_resources_by_type(&self.db, &ResourceType::Ingress).await?;
        let root = self.root();
        let proposed_class = proposed.filter(|r| r.resource_type == ResourceType::IngressClass);
        let mut classes = list_resources_by_type(&self.db, &ResourceType::IngressClass).await?;
        if let Some(class) = proposed_class {
            // With no sites, class edits cannot affect routes. Still retry a
            // pending removal if a previous config could be serving stale sites.
            if ingresses.is_empty()
                && (!root.join("nginx.conf").try_exists()?
                    || !root.join("activation.pending").try_exists()?)
            {
                upsert_resource(&self.db, class).await?;
                return Ok(());
            }
            classes.retain(|c| c.name != class.name);
            classes.push(class.clone());
        }
        let mut policies = Policies::new();
        for row in classes {
            let parsed = serde_json::from_value::<IngressClass>(row.manifest)
                .ok()
                .filter(|class| {
                    class.metadata.name.as_deref() == Some(&row.name) && row.namespace == "skate"
                })
                .and_then(|class| ingress_access::ranges(&class).ok());
            if let Some(ranges) = parsed {
                policies.insert(row.name, ranges);
            }
        }
        if let Some(new) = proposed.filter(|r| r.resource_type == ResourceType::Ingress) {
            let site: Ingress = serde_json::from_value(new.manifest.clone())?;
            let class = ingress_access::selected(&site);
            if !policies.contains_key(class) {
                return Err(anyhow!("missing or invalid IngressClass {class:?}").into());
            }
            ingresses.retain(|r| r.name != new.name || r.namespace != new.namespace);
            ingresses.push(new.clone());
        }
        ingresses.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
        let ingresses = ingresses
            .into_iter()
            .map(|r| serde_json::from_value::<Ingress>(r.manifest))
            .collect::<Result<Vec<_>, _>>()?;
        let access = IngressAccess::load(&self.access_path)?;
        let issuers = list_resources_by_type(&self.db, &ResourceType::ClusterIssuer).await?;
        let issuer = issuers
            .into_iter()
            .next()
            .map(|r| serde_json::from_value::<ClusterIssuer>(r.manifest))
            .transpose()?;
        let resolver = get_resolv_conf_dns()?;
        let candidate = render(&ingresses, &access, &policies, issuer, &resolver)?;
        if setup {
            for ingress in &ingresses {
                let source = ingress_access::selected(ingress);
                let ranges = policies
                    .get(source)
                    .map(|p| p.join(", "))
                    .unwrap_or_else(|| "DENY ALL (missing or invalid class)".into());
                for rule in ingress.spec.iter().flat_map(|s| s.rules.iter().flatten()) {
                    println!(
                        "ingress {} allows {ranges} ({source})",
                        rule.host.as_deref().unwrap_or_default()
                    );
                }
            }
        }
        let Some(id) = running_container(self.execer.as_ref())? else {
            if let Some(class) = proposed_class {
                // CIDRs and rendering have passed. The routes timer will run
                // nginx -t before activating this policy once the proxy returns.
                self.mark_pending()?;
                upsert_resource(&self.db, class).await?;
                return Err(anyhow!(
                    "IngressClass {} saved, activation pending: no running ingress container. Previous access may persist until retry",
                    class.name
                ).into());
            }
            return Err(anyhow!("no running ingress container").into());
        };
        // Retry the stored state if the process exits between activation and commit.
        if proposed.is_some() {
            self.mark_pending()?;
        }
        fs::write(root.join("nginx.next"), candidate.config)?;
        fs::write(root.join("domains.next"), candidate.domains)?;
        if let Some(class) = proposed_class {
            self.execer.exec(
                "podman",
                &[
                    "exec",
                    "-i",
                    &id,
                    "bash",
                    "-s",
                    "--",
                    &candidate.generation,
                    "validate",
                ],
                Some(ACTIVATE.into()),
            )?;
            upsert_resource(&self.db, class).await?;
        }
        self.execer
            .exec(
                "podman",
                &["exec", "-i", &id, "bash", "-s", "--", &candidate.generation],
                Some(ACTIVATE.into()),
            )
            .map_err(|e| anyhow!("activation pending, previous access may persist: {e}"))?;
        if proposed_class.is_some() {
            self.clear_pending()?;
        }
        Ok(())
    }
}

struct Candidate {
    config: String,
    domains: String,
    generation: String,
}

fn render(
    ingresses: &[Ingress],
    access: &IngressAccess,
    policies_by_class: &Policies,
    issuer: Option<ClusterIssuer>,
    resolver: &str,
) -> anyhow::Result<Candidate> {
    let mut templates = crate::template::new();
    templates.register_template_string("main", MAIN)?;
    templates.register_template_string("service", SERVICE)?;
    let metrics = access.metrics.as_ref().filter(|m| m.enabled);
    let listens_on = |ipv6: bool| {
        metrics.is_some_and(|m| {
            m.allow_source_ranges
                .iter()
                .any(|cidr| cidr.contains(':') == ipv6)
        })
    };
    let mut routes = String::new();
    let mut policies: Vec<Vec<String>> = Vec::new();
    let mut domains = Vec::new();
    for ingress in ingresses {
        // An empty geo has only the default deny rule, including for stored
        // routes whose class has not been installed on this node yet.
        let ranges = policies_by_class
            .get(ingress_access::selected(ingress))
            .cloned()
            .unwrap_or_default();
        let policy = policies
            .iter()
            .position(|p| p == &ranges)
            .unwrap_or_else(|| {
                policies.push(ranges);
                policies.len() - 1
            });
        for rule in ingress.spec.iter().flat_map(|s| s.rules.iter().flatten()) {
            let domain = rule.host.as_deref().unwrap_or_default();
            anyhow::ensure!(
                !domain.is_empty()
                    && domain != "."
                    && domain != ".."
                    && domain
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-*".contains(&b)),
                "invalid ingress host {domain:?}"
            );
            domains.push(domain);
        }
        let mut data = serde_json::to_value(ingress)?;
        // Never let an unmatched path fall through to the image's static root.
        if let Some(rules) = data
            .pointer_mut("/spec/rules")
            .and_then(|v| v.as_array_mut())
        {
            for rule in rules {
                let root = rule
                    .pointer("/http/paths")
                    .and_then(|v| v.as_array())
                    .is_some_and(|paths| {
                        paths
                            .iter()
                            .any(|path| path["pathType"] == "Prefix" && path["path"] == "/")
                    });
                rule["needsFallback"] = json!(!root);
            }
        }
        if metrics.is_some() {
            use base64::{Engine, engine::general_purpose::STANDARD};
            let labels = &ingress.metadata.labels;
            let name = get_skate_label_value(labels, &SkateLabels::Name)
                .or_else(|| ingress.metadata.name.clone())
                .unwrap_or_default();
            let namespace = get_skate_label_value(labels, &SkateLabels::Namespace)
                .or_else(|| ingress.metadata.namespace.clone())
                .unwrap_or_else(|| "default".into());
            // Only a constant encoded identifier enters the Lua block.
            data["site"] = json!(STANDARD.encode(serde_json::to_vec(&[namespace, name])?));
        }
        data["policy"] = json!(policy);
        for port in [80, 443] {
            data["port"] = json!(port);
            routes.push_str(&templates.render("service", &data)?);
        }
    }
    let le_allow_domains = domains.into_iter().unique().collect_vec();
    let domains = le_allow_domains
        .iter()
        .map(|host| format!("# anchor::domain {host}\n"))
        .collect();
    let (endpoint, email) = issuer
        .and_then(|i| i.spec)
        .map(|s| (s.acme.server, s.acme.email))
        .unwrap_or_default();
    let endpoint = if endpoint.is_empty() {
        "https://acme-staging-v02.api.letsencrypt.org/directory".to_string()
    } else {
        endpoint
    };
    let mut main = json!({
        "metricsIPv4": listens_on(false), "metricsIPv6": listens_on(true),
        "metrics": metrics, "resolver":resolver, "policies":policies, "routes":routes,
        "letsEncrypt": {"endpoint":endpoint, "email":email, "allowDomains":le_allow_domains},
    });
    let generation = format!("{:x}", Sha256::digest(templates.render("main", &main)?));
    main["generation"] = json!(generation);
    Ok(Candidate {
        config: templates.render("main", &main)?,
        domains,
        generation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingress_access::ANNOTATION;

    fn policies() -> Policies {
        let mut policies: Policies = ingress_access::defaults()
            .iter()
            .map(|class| {
                (
                    class.metadata.name.clone().unwrap(),
                    ingress_access::ranges(class).unwrap(),
                )
            })
            .collect();
        policies.insert("vpn".into(), vec!["10.13.13.0/24".into()]);
        policies
    }

    pub(super) fn class(name: &str, value: &str) -> IngressClass {
        let mut class = ingress_access::defaults()[0].clone();
        class.metadata.name = Some(name.into());
        class.metadata.annotations = Some([(ANNOTATION.into(), value.into())].into());
        let crate::supported_resources::SupportedResources::IngressClass(c) =
            crate::supported_resources::SupportedResources::IngressClass(class)
                .fixup()
                .unwrap()
        else {
            unreachable!()
        };
        c
    }

    pub(super) fn route(host: &str, class: Option<&str>, redirect: bool) -> Ingress {
        let mut data: serde_json::Value =
            serde_json::from_str(include_str!("../../images/nginx-ingress/test/80.json")).unwrap();
        data["spec"]["rules"][0]["host"] = json!(host);
        let annotations = &mut data["metadata"]["annotations"];
        annotations["nginx.ingress.kubernetes.io/ssl-redirect"] = json!(redirect.to_string());
        if let Some(value) = class {
            data["spec"]["ingressClassName"] = json!(value);
        }
        serde_json::from_value(data).unwrap()
    }

    fn routes() -> Vec<Ingress> {
        vec![
            route("private.test", None, false),
            route("public.test", Some("external"), false),
            route("restricted.test", Some("vpn"), true),
            route("redirect.test", None, true),
        ]
    }

    #[test]
    fn ingress_transport_defaults_apply_before_site_selection() {
        for sites in [vec![], routes()] {
            let config = render(
                &sites,
                &IngressAccess::default(),
                &policies(),
                None,
                "127.0.0.1",
            )
            .unwrap()
            .config;
            let (defaults, _) = config.split_once("listen 443 ssl default_server;").unwrap();
            for directive in [
                "ssl_protocols TLSv1.2 TLSv1.3;",
                "server_tokens off;",
                "client_header_timeout 10s;",
                "client_body_timeout 30s;",
                "keepalive_timeout 30s;",
                "send_timeout 30s;",
            ] {
                assert!(defaults.contains(directive), "{directive}");
            }
            assert!(config.contains(r#""remote_addr": "$remote_addr""#));
            assert!(!config.contains("$http_x_forwarded_for"));
            assert_eq!(config.matches("ssl_protocols ").count(), 1);
            let tls_sites = config.matches("listen 443 ssl;").count();
            assert_eq!(
                config.matches("ssl_prefer_server_ciphers on;").count(),
                tls_sites + 1
            );
            assert_eq!(
                config.matches("if ($skate_tls_host_ok = 0)").count(),
                tls_sites
            );
            assert_eq!(
                config.matches("more_clear_input_headers").count(),
                config.matches("proxy_pass $upstream").count()
            );
            for directive in [
                "ssl_reject_handshake on;",
                "proxy_connect_timeout 5s;",
                "proxy_send_timeout 30s;",
                "proxy_read_timeout 120s;",
            ] {
                assert!(config.contains(directive), "{directive}");
            }
            assert!(!config.contains("$proxy_add_x_forwarded_for"));
            assert!(!config.contains("$http_x_forwarded_proto"));
        }
    }

    #[test]
    fn metrics_change_generation() {
        let candidate = |port: u16, cidr: &str| {
            let access = serde_json::from_value(
                json!({"metrics":{"enabled":true,"port":port,"allowSourceRanges":[cidr]}}),
            )
            .unwrap();
            render(&routes(), &access, &policies(), None, "127.0.0.1").unwrap()
        };
        let off = render(
            &routes(),
            &IngressAccess::default(),
            &policies(),
            None,
            "127.0.0.1",
        )
        .unwrap();
        assert!(!off.config.contains("skate_metrics"));
        let enabled = candidate(9145, "127.0.0.1/32");
        assert!(enabled.config.contains("listen 9145;"));
        assert!(enabled.config.contains("allow 127.0.0.1/32;"));
        assert_ne!(enabled.generation, off.generation);
        assert_ne!(
            enabled.generation,
            candidate(9146, "127.0.0.1/32").generation
        );
        assert!(!enabled.config.contains("listen [::]:9145;"));
        let ipv6 = candidate(9145, "::1/128");
        assert!(ipv6.config.contains("listen [::]:9145;"));
        assert!(!ipv6.config.contains("listen 9145;"));
        assert_ne!(enabled.generation, ipv6.generation);
    }

    #[test]
    fn ingress_rebuilds_every_route_with_effective_policy() {
        let render_with =
            |access| render(&routes(), &access, &policies(), None, "127.0.0.1").unwrap();
        let private = render_with(IngressAccess::default());
        assert_eq!(private.config.matches("if ($skate_allowed_").count(), 8);
        assert_eq!(private.config.matches("geo $remote_addr").count(), 3);
        assert_eq!(
            private.config.matches("if ($skate_allowed_0 = 0)").count(),
            4
        );
        assert_eq!(
            private.generation,
            render_with(IngressAccess::default()).generation
        );
        let mut edited = policies();
        edited.insert("internal".into(), edited["external"].clone());
        let public = render(
            &routes(),
            &IngressAccess::default(),
            &edited,
            None,
            "127.0.0.1",
        )
        .unwrap();
        assert_ne!(private.generation, public.generation);
        assert_eq!(public.config.matches("geo $remote_addr").count(), 2);
        assert!(public.config.contains("10.13.13.0/24 1;"));
    }

    #[tokio::test]
    async fn ingress_migration_reconciles_stored_routes_and_reports_failed_reload() {
        use crate::test_helpers::{deps::test_db, exec::RecordingExec, tempdir::TempDir};
        let db = test_db().await;
        let dir = TempDir::new();
        let exec = RecordingExec::with_responses(&["ingress", "", "ingress", "", "", "ingress"]);
        let mut controller = IngressController::new(db.clone(), Box::new(exec.clone()));
        controller.ingress_path = dir.path().to_owned();
        controller.access_path = dir.path().join("policy.json");
        controller.reconcile(true).await.unwrap();
        assert!(exec.calls().is_empty());
        let mut old = route("private.test", None, false);
        old.metadata.labels = Some(
            [
                ("skate.io/name".into(), "app".into()),
                ("skate.io/namespace".into(), "ns".into()),
            ]
            .into(),
        );
        upsert_resource(
            &db,
            &resource::Resource {
                name: "app".into(),
                namespace: "ns".into(),
                resource_type: ResourceType::Ingress,
                manifest: json!(old),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let staged = dir.path().join("nginx.next");
        fs::write(
            &controller.access_path,
            r#"{"defaultAllowSourceRanges":["0.0.0.0/0"]}"#,
        )
        .unwrap();
        controller.reconcile(true).await.unwrap();
        let config = fs::read_to_string(&staged).unwrap();
        assert!(!config.contains("0.0.0.0/0 1;"));
        assert_eq!(config.matches("server_name private.test;").count(), 2);
        controller
            .apply_class(&class("internal", "10.1.1.0/24"))
            .await
            .unwrap();
        assert!(
            fs::read_to_string(&staged)
                .unwrap()
                .contains("10.1.1.0/24 1;")
        );
        let mut changed = old.clone();
        changed.spec.as_mut().unwrap().ingress_class_name = Some("missing".into());
        assert!(
            controller
                .apply(&changed)
                .await
                .unwrap_err()
                .to_string()
                .contains("IngressClass")
        );
        changed = old.clone();
        let activations = exec
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("podman exec -i ingress bash -s -- "))
            .collect_vec();
        assert_eq!(activations.len(), 3);
        assert_ne!(activations[0], activations[1]);
        assert!(activations[1].ends_with("validate"));
        exec.clone().fail_on("podman exec");
        changed.metadata.annotations.as_mut().unwrap().insert(
            "nginx.ingress.kubernetes.io/whitelist-source-range".into(),
            "0.0.0.0/0".into(),
        );
        assert!(controller.apply(&changed).await.is_err());
        let stored = list_resources_by_type(&db, &ResourceType::Ingress)
            .await
            .unwrap();
        assert_eq!(stored[0].manifest, json!(old));
    }

    #[tokio::test]
    async fn class_edit_validates_before_storage_and_failed_activation_can_be_replayed() {
        use crate::test_helpers::{deps::test_db, exec::RecordingExec, tempdir::TempDir};
        let db = test_db().await;
        let dir = TempDir::new();
        let exec =
            RecordingExec::with_responses(&["proxy", "", "proxy", "proxy", "", "proxy", "", ""]);
        let mut controller = IngressController::new(db.clone(), Box::new(exec.clone()));
        controller.ingress_path = dir.path().to_owned();
        controller.access_path = dir.path().join("settings");
        fs::write(&controller.access_path, "{}").unwrap();
        let old = class("vpn", "0.0.0.0/0");
        let edited = class("vpn", "10.0.0.0/8");
        controller.apply_class(&old).await.unwrap();
        let mut site = route("vpn.test", Some("vpn"), false);
        site.metadata = crate::util::NamespacedName::new("app", "web").into();
        controller.apply(&site).await.unwrap();
        assert!(controller.delete_class("vpn").await.is_err());
        for protected in ["internal", "external"] {
            assert!(controller.delete_class(protected).await.is_err());
        }
        exec.clone().fail_first(" validate", 1);
        assert!(controller.apply_class(&edited).await.is_err());
        let stored = || async {
            list_resources_by_type(&db, &ResourceType::IngressClass)
                .await
                .unwrap()
                .remove(0)
                .manifest
        };
        assert_eq!(stored().await, json!(old));
        // Fail the reload after validation succeeds.
        let candidate = render(
            &[site.clone()],
            &IngressAccess::default(),
            &[("vpn".into(), vec!["10.0.0.0/8".into()])].into(),
            None,
            &get_resolv_conf_dns().unwrap(),
        )
        .unwrap();
        struct FailReload(RecordingExec);
        impl ShellExec for FailReload {
            fn exec(
                &self,
                cmd: &str,
                args: &[&str],
                input: Option<String>,
            ) -> Result<String, Box<dyn Error>> {
                if args[0] == "exec" && args.last() != Some(&"validate") {
                    return Err("reload failed".into());
                }
                self.0.exec(cmd, args, input)
            }
            fn exec_stdout(
                &self,
                _: &str,
                _: &[&str],
                _: Option<String>,
            ) -> Result<(), Box<dyn Error>> {
                unreachable!()
            }
        }
        controller.execer = Box::new(FailReload(exec.clone()));
        assert!(
            controller
                .apply_class(&edited)
                .await
                .unwrap_err()
                .to_string()
                .contains("pending")
        );
        assert_eq!(stored().await, json!(edited));
        assert!(dir.path().join("activation.pending").exists());
        controller.execer = Box::new(exec);
        controller.apply_class(&edited).await.unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("nginx.next")).unwrap(),
            candidate.config
        );
        assert!(!dir.path().join("activation.pending").exists());
        let held = controller.lock().await.unwrap();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                controller.delete_class("vpn")
            )
            .await
            .is_err()
        );
        drop(held);
        assert!(controller.delete_class("vpn").await.is_err());
    }

    #[tokio::test]
    async fn offline_class_edit_retries_the_new_policy_when_the_proxy_returns() {
        use crate::test_helpers::{deps::test_db, exec::RecordingExec, tempdir::TempDir};
        let db = test_db().await;
        let dir = TempDir::new();
        let exec = RecordingExec::with_responses(&["proxy", "", "", "replacement", ""]);
        let mut controller = IngressController::new(db.clone(), Box::new(exec));
        controller.ingress_path = dir.path().to_owned();
        controller.access_path = dir.path().join("settings");
        fs::write(&controller.access_path, "{}").unwrap();
        controller
            .apply_class(&class("vpn", "0.0.0.0/0"))
            .await
            .unwrap();
        let mut site = route("vpn.test", Some("vpn"), false);
        site.metadata = crate::util::NamespacedName::new("app", "web").into();
        controller.apply(&site).await.unwrap();

        let edited = class("vpn", "10.0.0.0/8");
        let err = controller.apply_class(&edited).await.unwrap_err();
        assert!(err.to_string().contains("activation pending"));
        assert!(dir.path().join("activation.pending").exists());
        let rows = list_resources_by_type(&db, &ResourceType::IngressClass)
            .await
            .unwrap();
        assert_eq!(rows[0].manifest, json!(edited));
        controller.retry_pending().await.unwrap();
        let config = fs::read_to_string(dir.path().join("nginx.next")).unwrap();
        assert!(config.contains("10.0.0.0/8"));
        assert!(!config.contains("0.0.0.0/0"));
        assert!(!dir.path().join("activation.pending").exists());
    }

    #[tokio::test]
    async fn ingress_delete_persists_and_retries_after_container_replacement() {
        use crate::test_helpers::{deps::test_db, exec::RecordingExec, tempdir::TempDir};
        for unavailable in ["", "first\nsecond"] {
            let db = test_db().await;
            let dir = TempDir::new();
            let exec =
                RecordingExec::with_responses(&["first", "", unavailable, "replacement", ""]);
            let mut controller = IngressController::new(db.clone(), Box::new(exec.clone()));
            controller.ingress_path = dir.path().to_owned();
            controller.access_path = dir.path().join("policy.json");
            fs::write(&controller.access_path, "{}").unwrap();
            let mut site = route("removed.test", None, false);
            site.metadata.labels = Some(
                [
                    ("skate.io/name".into(), "app".into()),
                    ("skate.io/namespace".into(), "ns".into()),
                ]
                .into(),
            );
            controller
                .apply_class(&class("internal", "10.0.0.0/8"))
                .await
                .unwrap();
            controller.apply(&site).await.unwrap();
            let err = controller.delete(&site).await.unwrap_err();
            assert!(err.to_string().contains("activation pending"));
            assert!(
                list_resources_by_type(&db, &ResourceType::Ingress)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(dir.path().join("activation.pending").exists());
            let lock = controller.lock().await.unwrap();
            controller.retry_pending().await.unwrap();
            assert!(dir.path().join("activation.pending").exists());
            drop(lock);
            controller.retry_pending().await.unwrap();
            assert!(!dir.path().join("activation.pending").exists());
            assert!(
                !fs::read_to_string(dir.path().join("nginx.next"))
                    .unwrap()
                    .contains("removed.test")
            );
            assert!(
                exec.calls()
                    .last()
                    .unwrap()
                    .starts_with("podman exec -i replacement ")
            );
            let calls = exec.calls();
            controller.retry_pending().await.unwrap();
            assert_eq!(calls, exec.calls());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ingress_activation_serializes_files_without_blocking_sqlite_writers() {
        use crate::test_helpers::{deps::test_db, tempdir::TempDir};
        struct Probe(SqlitePool, std::path::PathBuf);
        impl ShellExec for Probe {
            fn exec(
                &self,
                _: &str,
                args: &[&str],
                _: Option<String>,
            ) -> Result<String, Box<dyn Error>> {
                if args[0] == "ps" {
                    return Ok("ingress".into());
                }
                let lock = fs::File::open(self.1.join(".lock"))?;
                assert_eq!(
                    lock.try_lock_exclusive().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                // The test pool has one connection. It must be free during activation.
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            sqlx::query("CREATE TABLE unrelated (id INTEGER)").execute(&self.0),
                        )
                        .await
                        .unwrap()
                        .unwrap();
                    })
                });
                Ok(String::new())
            }
            fn exec_stdout(
                &self,
                _: &str,
                _: &[&str],
                _: Option<String>,
            ) -> Result<(), Box<dyn Error>> {
                unreachable!()
            }
        }
        let db = test_db().await;
        let dir = TempDir::new();
        let mut controller =
            IngressController::new(db.clone(), Box::new(Probe(db, dir.path().into())));
        controller.ingress_path = dir.path().into();
        controller.access_path = dir.path().join("policy.json");
        fs::write(&controller.access_path, "{}").unwrap();
        controller.reconcile(false).await.unwrap();
    }

    // The old renderer consumes templates on the shared volume. Check that the
    // startup hook repairs 1.1.0's copies and that the legacy data still routes.
    fn legacy_ingress_startup(docker: &dyn ShellExec, image: &str) {
        use base64::Engine;
        let mut script = String::from(
            "set -eu\nmkdir -p /var/lib/skate/ingress/services/site\ncd /var/lib/skate/ingress\n",
        );
        let mut templates = crate::template::new();
        // Preserve the exact bytes installed by 1.1.0, including final newlines.
        for (name, fixture) in [
            (
                "nginx.conf.tmpl",
                include_bytes!("../../images/nginx-ingress/test/1.1.0/nginx.conf.tmpl").as_slice(),
            ),
            (
                "service.conf.tmpl",
                include_bytes!("../../images/nginx-ingress/test/1.1.0/service.conf.tmpl")
                    .as_slice(),
            ),
        ] {
            let previous = base64::engine::general_purpose::STANDARD.encode(fixture);
            script.push_str(&format!("base64 -d > {name} <<'END'\n{previous}\nEND\n"));
            let source = docker
                .exec(
                    "docker",
                    &[
                        "run",
                        "--rm",
                        "--network",
                        "none",
                        "--entrypoint",
                        "cat",
                        image,
                        &format!("/etc/nginx-ingress/legacy/{name}"),
                    ],
                    None,
                )
                .unwrap();
            templates.register_template_string(name, source).unwrap();
        }
        let main = templates.render("nginx.conf.tmpl", &json!({
            "resolver":"127.0.0.1", "letsEncrypt":{"endpoint":"", "email":"", "allowDomains":[]}
        })).unwrap().replace("http {", "http {\n server { listen 127.0.0.1:18080; return 204; }");
        script.push_str(&format!("cat > nginx.conf <<'END'\n{main}\nEND\n"));
        let mut data: serde_json::Value =
            serde_json::from_str(include_str!("../../images/nginx-ingress/test/80.json")).unwrap();
        for port in [80, 443] {
            data["port"] = json!(port);
            let service = templates
                .render("service.conf.tmpl", &data)
                .unwrap()
                .replace("foo.svc.cluster.skate:80", "127.0.0.1:18080");
            script.push_str(&format!(
                "cat > services/site/{port}.conf <<'END'\n{service}\nEND\n"
            ));
        }
        script.push_str(include_str!("../../images/nginx-ingress/test/legacy.sh"));
        docker
            .exec(
                "docker",
                &[
                    "run",
                    "--rm",
                    "-i",
                    "--network",
                    "none",
                    "--entrypoint",
                    "bash",
                    image,
                    "-s",
                ],
                Some(script),
            )
            .unwrap();
    }

    // Use a loopback backend and fallback certificates in the isolated container.
    pub(super) fn local_backend(mut config: String) -> String {
        for (original, replacement) in [
            ("return allowed[domain]", "return false"),
            ("foo.svc.cluster.skate:80", "127.0.0.1:18080"),
            ("http {", "http {\n include backend.conf;"),
        ] {
            assert!(
                config.contains(original),
                "missing test fixture: {original}"
            );
            config = config.replace(original, replacement);
        }
        config
    }

    #[test]
    fn ingress_metrics_openresty() {
        let local = std::env::var("SKATE_TEST_INGRESS_IMAGE").ok();
        if local.is_none()
            && std::env::var_os("SKATE_TEST_OPENRESTY").is_none()
            && !(std::env::var_os("GITHUB_ACTIONS").is_some()
                && std::env::var("TARGET").as_deref() == Ok("x86_64-unknown-linux-gnu"))
        {
            return;
        }
        let manifest: serde_yaml::Value =
            serde_yaml::from_str(include_str!("../../manifests/ingress.yaml")).unwrap();
        let image = local.as_deref().unwrap_or(
            manifest["spec"]["template"]["spec"]["containers"][0]["image"]
                .as_str()
                .unwrap(),
        );
        let mut sites = routes();
        let mut partial = route("partial.test", None, false);
        partial.spec.as_mut().unwrap().rules.as_mut().unwrap()[0]
            .http
            .as_mut()
            .unwrap()
            .paths[0]
            .path = Some("/app".into());
        sites.push(partial);
        let access = serde_json::from_value(
            json!({"metrics":{"enabled":true,"allowSourceRanges":["127.0.0.1/32"]}}),
        )
        .unwrap();
        let enabled = render(&sites, &access, &policies(), None, "127.0.0.1").unwrap();
        let disabled = render(
            &sites,
            &IngressAccess::default(),
            &policies(),
            None,
            "127.0.0.1",
        )
        .unwrap();
        let mut script =
            String::from("set -eu\nmkdir -p /var/lib/skate/ingress\ncd /var/lib/skate/ingress\n");
        for (file, data) in [
            ("enabled", local_backend(enabled.config).as_str()),
            ("disabled", local_backend(disabled.config).as_str()),
            ("anchors", &enabled.domains),
            ("activate.sh", ACTIVATE),
            (
                "backend.conf",
                include_str!("../../images/nginx-ingress/test/backend.conf"),
            ),
            (
                "metrics.sh",
                include_str!("../../images/nginx-ingress/test/metrics.sh"),
            ),
        ] {
            script.push_str(&format!("cat > {file} <<'SKATE_EOF'\n{data}\nSKATE_EOF\n"));
        }
        script.push_str("bash metrics.sh \"$@\"\n");
        let docker = crate::exec::RealExec {};
        for (tag, mode) in [
            (image, "metrics"),
            (crate::scheduler::LEGACY_INGRESS_IMAGE, "legacy"),
        ] {
            let output = docker
                .exec(
                    "docker",
                    &[
                        "run",
                        "--rm",
                        "-i",
                        "--network",
                        "none",
                        "--entrypoint",
                        "bash",
                        tag,
                        "-s",
                        "--",
                        &enabled.generation,
                        &disabled.generation,
                        mode,
                    ],
                    Some(script.clone()),
                )
                .unwrap_or_else(|e| panic!("{tag}: {e}"));
            if mode == "metrics" {
                let scrape = output
                    .lines()
                    .filter(|l| {
                        l.starts_with('#')
                            || l.starts_with("skate_ingress_")
                            || l.starts_with("nginx_metric_errors_total")
                    })
                    .join("\n");
                assert!(scrape.contains("skate_ingress_requests_total"));
                docker
                    .exec(
                        "docker",
                        &[
                            "run",
                            "--rm",
                            "-i",
                            "--entrypoint",
                            "/bin/promtool",
                            "quay.io/prometheus/prometheus:v3.17.0",
                            "check",
                            "metrics",
                        ],
                        Some(format!("{scrape}\n")),
                    )
                    .unwrap();
            }
        }
    }

    #[test]
    fn ingress_openresty() {
        // The Linux CI job runs cargo test with Docker available. Local runs
        // opt in with SKATE_TEST_OPENRESTY=1 cargo test --lib ingress_openresty.
        let linux_ci = std::env::var_os("GITHUB_ACTIONS").is_some()
            && std::env::var("TARGET").as_deref() == Ok("x86_64-unknown-linux-gnu");
        if !linux_ci && std::env::var_os("SKATE_TEST_OPENRESTY").is_none() {
            return;
        }
        let mut script =
            String::from("set -eu\nmkdir -p /var/lib/skate/ingress\ncd /var/lib/skate/ingress\n");
        let mut sites = routes();
        let mut partial = route("partial.test", Some("vpn"), false);
        partial.spec.as_mut().unwrap().rules.as_mut().unwrap()[0]
            .http
            .as_mut()
            .unwrap()
            .paths[0]
            .path = Some("/app".into());
        sites.push(partial);
        let candidate = render(
            &sites,
            &IngressAccess::default(),
            &policies(),
            None,
            "127.0.0.1",
        )
        .unwrap();
        let mut narrowed = policies();
        narrowed.insert("internal".into(), vec!["10.99.0.0/16".into()]);
        let updated = render(
            &sites,
            &IngressAccess::default(),
            &narrowed,
            None,
            "127.0.0.1",
        )
        .unwrap();
        let for_test = |config| {
            local_backend(config)
            // Loopback-only test network. Model a public peer for 127.0.0.2,
            // keeping actual IPv4 and IPv6 peer addresses for all other requests.
            .replace("geo $remote_addr ", "geo $test_peer ")
            .replace("listen 80;", "listen 80; listen [::1]:80;")
            .replace("listen 443 ssl default_server;", "listen 443 ssl default_server; listen [::1]:443 ssl default_server;")
            .replace("listen 443 ssl;", "listen 443 ssl; listen [::1]:443 ssl;")
            .replace("http {", "http {\n map $remote_addr $test_peer { 127.0.0.2 203.0.113.20; default $remote_addr; }")
        };
        let config = for_test(candidate.config);
        let restricted = for_test(updated.config);
        for (name, data) in [
            ("narrowed.conf", restricted.as_str()),
            ("narrowed.id", updated.generation.as_str()),
            (
                "backend.conf",
                include_str!("../../images/nginx-ingress/test/backend.conf"),
            ),
            ("nginx.next", config.as_str()),
            ("domains.next", &candidate.domains),
            ("activate.sh", ACTIVATE),
            (
                "test.sh",
                include_str!("../../images/nginx-ingress/test/access.sh"),
            ),
        ] {
            script.push_str(&format!("cat > {name} <<'SKATE_EOF'\n{data}\nSKATE_EOF\n"));
        }
        script.push_str("bash test.sh \"$1\" \"$2\"\n");
        // Exercise the same published image that Skate installs on nodes.
        let manifest: serde_yaml::Value =
            serde_yaml::from_str(include_str!("../../manifests/ingress.yaml")).unwrap();
        let image = manifest["spec"]["template"]["spec"]["containers"][0]["image"]
            .as_str()
            .expect("ingress DaemonSet must specify an image");
        let docker = crate::exec::RealExec {};
        let local = std::env::var("SKATE_TEST_INGRESS_IMAGE").ok();
        let mut images = vec![
            (image, "hybrid"),
            (crate::scheduler::LEGACY_INGRESS_IMAGE, "legacy"),
        ];
        if let Some(tag) = local.as_deref() {
            images.push((tag, "hybrid"));
        }
        for (tag, mode) in images {
            if mode == "hybrid" {
                legacy_ingress_startup(&docker, tag);
            }
            docker
                .exec(
                    "docker",
                    &[
                        "run",
                        "--rm",
                        "-i",
                        "--network",
                        "none",
                        "--entrypoint",
                        "bash",
                        tag,
                        "-s",
                        "--",
                        &candidate.generation,
                        mode,
                    ],
                    Some(script.clone()),
                )
                .unwrap_or_else(|e| panic!("{mode} ingress image {tag}: {e}"));
        }
    }
}

#[cfg(test)]
mod lifecycle;
