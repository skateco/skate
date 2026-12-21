//! Exercise two independent skatelet databases and live OpenResty workers.
//! The Docker adapter supplies the files normally shared with the Podman container.
use super::*;
use crate::exec::RealExec;
use crate::supported_resources::SupportedResources;
use crate::test_helpers::{deps::test_db, tempdir::TempDir};

struct Proxy {
    id: String,
    dir: TempDir,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = RealExec {}.exec("docker", &["rm", "-f", &self.id], None);
    }
}

impl ShellExec for Proxy {
    fn exec(
        &self,
        command: &str,
        args: &[&str],
        stdin: Option<String>,
    ) -> Result<String, Box<dyn Error>> {
        assert_eq!(command, "podman");
        if args[0] == "ps" {
            return Ok(self.id.clone());
        }
        let config =
            super::tests::local_backend(fs::read_to_string(self.dir.path().join("nginx.next"))?);
        let domains = fs::read_to_string(self.dir.path().join("domains.next"))?;
        let script = format!(
            "set -e\ncd /var/lib/skate/ingress\ncat > nginx.next <<'END'\n{config}\nEND\ncat > domains.next <<'END'\n{domains}\nEND\n{}",
            stdin.unwrap()
        );
        RealExec {}.exec("docker", args, Some(script))
    }
    fn exec_stdout(&self, _: &str, _: &[&str], _: Option<String>) -> Result<(), Box<dyn Error>> {
        unreachable!()
    }
}

async fn node() -> (IngressController, String) {
    let manifest: serde_yaml::Value =
        serde_yaml::from_str(include_str!("../../../manifests/ingress.yaml")).unwrap();
    let image = manifest["spec"]["template"]["spec"]["containers"][0]["image"]
        .as_str()
        .unwrap();
    let docker = RealExec {};
    let id = docker
        .exec(
            "docker",
            &[
                "run",
                "--rm",
                "-d",
                "--network",
                "none",
                "--entrypoint",
                "sleep",
                image,
                "300",
            ],
            None,
        )
        .unwrap();
    let proxy = Proxy {
        id: id.clone(),
        dir: TempDir::new(),
    };
    let init = format!(
        r#"set -eu
mkdir -p /var/lib/skate/ingress/services /etc/resty-auto-ssl/storage
chown nobody /etc/resty-auto-ssl/storage
cd /var/lib/skate/ingress
cat > backend.conf <<'END'
{}
END
echo 'events {{}} http {{ server {{ listen 80; return 200; }} }}' > nginx.conf
/usr/local/openresty/bin/openresty -c "$PWD/nginx.conf"
"#,
        include_str!("../../../images/nginx-ingress/test/backend.conf")
    );
    docker
        .exec("docker", &["exec", "-i", &id, "bash", "-s"], Some(init))
        .unwrap();
    let root = proxy.dir.path().to_owned();
    fs::write(root.join("settings"), "{}").unwrap();
    let mut controller = IngressController::new(test_db().await, Box::new(proxy));
    controller.ingress_path = root.clone();
    controller.access_path = root.join("settings");
    (controller, id)
}

fn check(id: &str, status: &str) {
    for (scheme, port) in [("http", 80), ("https", 443)] {
        let code = RealExec {}
            .exec(
                "docker",
                &[
                    "exec",
                    id,
                    "curl",
                    "--noproxy",
                    "*",
                    "-ksS",
                    "--max-time",
                    "5",
                    "-o",
                    "/dev/null",
                    "-w",
                    "%{http_code}",
                    "--resolve",
                    &format!("vpn.test:{port}:127.0.0.1"),
                    &format!("{scheme}://vpn.test/"),
                ],
                None,
            )
            .unwrap();
        assert_eq!(code, status, "{id} {scheme}");
    }
}

#[tokio::test]
async fn ingress_class_openresty_two_nodes() {
    if std::env::var_os("SKATE_TEST_OPENRESTY").is_none() {
        return;
    }
    let first = node().await;
    for class in ingress_access::defaults() {
        let SupportedResources::IngressClass(class) =
            SupportedResources::IngressClass(class).fixup().unwrap()
        else {
            unreachable!()
        };
        first.0.apply_class(&class).await.unwrap();
    }
    let mut site = super::tests::route("vpn.test", Some("vpn"), false);
    site.metadata = crate::util::NamespacedName::new("app", "web").into();
    site.metadata.annotations = Some(
        [
            (
                "nginx.ingress.kubernetes.io/whitelist-source-range".into(),
                "0.0.0.0/0".into(),
            ),
            (
                "nginx.ingress.kubernetes.io/ssl-redirect".into(),
                "false".into(),
            ),
        ]
        .into(),
    );
    let initial = super::tests::class("vpn", "127.0.0.1/32");
    first.0.apply_class(&initial).await.unwrap();
    first.0.apply(&site).await.unwrap();
    check(&first.1, "204");

    let second = node().await;
    for row in list_resources_by_type(&first.0.db, &ResourceType::IngressClass)
        .await
        .unwrap()
    {
        let raw = serde_yaml::to_value(row.manifest).unwrap();
        let exported = crate::api::manifest::try_export_manifest(&raw).unwrap();
        let SupportedResources::IngressClass(c) = SupportedResources::try_from(&exported)
            .unwrap()
            .fixup()
            .unwrap()
        else {
            unreachable!()
        };
        second.0.apply_class(&c).await.unwrap();
    }
    second.0.apply(&site).await.unwrap();
    check(&second.1, "204");
    for (node, id) in [&first, &second] {
        node.apply_class(&super::tests::class("vpn", "10.0.0.0/8"))
            .await
            .unwrap();
        check(id, "403");
        assert!(node.delete_class("vpn").await.is_err());
    }
    site.spec.as_mut().unwrap().ingress_class_name = None;
    for (node, id) in [&first, &second] {
        node.apply(&site).await.unwrap();
        node.delete_class("vpn").await.unwrap();
        check(id, "204");
        assert_eq!(
            list_resources_by_type(&node.db, &ResourceType::IngressClass)
                .await
                .unwrap()
                .len(),
            2
        );
    }
}
