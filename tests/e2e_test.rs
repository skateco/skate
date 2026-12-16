use anyhow::anyhow;
use colored::Colorize;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use serde_json::Value;
use std::env;
use std::error::Error;
use std::fmt::{Debug, Display, Formatter};
use std::future::Future;
use std::io::{stderr, stdout};
use std::time::Duration;
use tokio::process::Command;
use tokio::time::sleep;

#[derive(Debug, Clone)]
struct SkateError {
    exit_code: i32,
    message: String,
}

impl Error for SkateError {}

impl Display for SkateError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "exit code: {}, message: {}",
            self.exit_code, self.message
        )
    }
}

/// The skate context to test, from `SKATE_E2E_CONTEXT` (default `sind`).
fn e2e_context() -> String {
    env::var("SKATE_E2E_CONTEXT").unwrap_or_else(|_| "sind".to_string())
}

/// The cluster's node names, from comma-separated `SKATE_E2E_NODES` (default the sind
/// nodes).
fn e2e_nodes() -> Vec<String> {
    env::var("SKATE_E2E_NODES")
        .unwrap_or_else(|_| "sind-node-1,sind-node-2".to_string())
        .split(',')
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect()
}

/// The arguments for one skate invocation. `SKATE_E2E_CONFIG`, if set, is passed as
/// `--skateconfig`, before any `--` so it isn't part of a node-shell command.
fn skate_args(command: &str, args: &[&str]) -> Vec<String> {
    let mut all: Vec<String> = [&[command], args]
        .concat()
        .iter()
        .map(|a| a.to_string())
        .collect();
    if let Ok(config) = env::var("SKATE_E2E_CONFIG") {
        let at = all.iter().position(|a| a == "--").unwrap_or(all.len());
        all.splice(at..at, ["--skateconfig".to_string(), config]);
    }
    all
}

pub async fn retry<F, Fu, R>(attempts: u8, delay: u64, f: F) -> Result<R, anyhow::Error>
where
    F: Fn() -> Fu,
    Fu: Future<Output = Result<R, anyhow::Error>>,
{
    for n in 0..attempts {
        if n >= 1 {
            println!("retried {} times", n);
        }

        if let Ok(res) = f().await {
            return Ok(res);
        }

        sleep(Duration::from_secs(delay)).await;
    }

    Err(anyhow!("error after {} attempts", attempts))
}

pub async fn retry_all_nodes<F, Fu, R>(
    attempts: u8,
    delay: u64,
    f: F,
) -> Vec<Result<R, anyhow::Error>>
where
    F: Fn(String) -> Fu,
    Fu: Future<Output = Result<R, anyhow::Error>>,
{
    let nodes = e2e_nodes();
    let fut: FuturesUnordered<_> = nodes
        .iter()
        .map(|node| async {
            for n in 0..attempts {
                if n >= 1 {
                    println!("retried {} times", n);
                }

                let result = f(node.to_string()).await;
                if let Ok(res) = result {
                    return Ok(res);
                } else if n == attempts - 1 {
                    return Err(anyhow!(
                        "{} => error after {} attempts: {:?}",
                        // don't let clippy fool you, tests will not build if you pass the item directly
                        node.to_owned(),
                        attempts,
                        result.err()
                    ));
                }

                sleep(Duration::from_secs(delay)).await;
            }
            Err(anyhow!(
                "{} => error after {} attempts: ? shouldn't get here ?",
                // don't let clippy fool you, tests will not build if you pass the item directly
                node.to_owned(),
                attempts
            ))
        })
        .collect();

    let result: Vec<_> = fut.collect().await;
    result
}

async fn skate(command: &str, args: &[&str]) -> Result<(String, String), SkateError> {
    println!(
        "running command: {}",
        [&["skate", command], args].concat().join(" ").green()
    );
    let output = Command::new("./target/debug/skate")
        .args(skate_args(command, args))
        .output()
        .await
        .map_err(|e| SkateError {
            exit_code: -1,
            message: e.to_string(),
        })?;

    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    if !output.status.success() {
        return Err(SkateError {
            exit_code: output.status.code().unwrap_or_default(),
            message: stderr,
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    Ok((stdout, stderr))
}

/// The admin sudo password, from `SKATE_E2E_SUDO_PASSWORD` (default `skate-test`, the
/// test-only password the sind images set).
fn e2e_sudo_password() -> String {
    env::var("SKATE_E2E_SUDO_PASSWORD").unwrap_or_else(|_| "skate-test".to_string())
}

/// Runs an admin command, feeding the sudo password through `--sudo-password-stdin`.
async fn skate_admin(command: &str, args: &[&str]) -> Result<(String, String), SkateError> {
    use tokio::io::AsyncWriteExt;
    let args = [args, &["--sudo-password-stdin"]].concat();
    println!(
        "running command: {}",
        [&["skate", command], args.as_slice()]
            .concat()
            .join(" ")
            .green()
    );
    let to_err = |e: std::io::Error| SkateError {
        exit_code: -1,
        message: e.to_string(),
    };
    let mut child = Command::new("./target/debug/skate")
        .args(skate_args(command, &args))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(to_err)?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    stdin
        .write_all(format!("{}\n", e2e_sudo_password()).as_bytes())
        .await
        .map_err(to_err)?;
    drop(stdin);
    let output = child.wait_with_output().await.map_err(to_err)?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    if !output.status.success() {
        return Err(SkateError {
            exit_code: output.status.code().unwrap_or_default(),
            message: format!("{stderr}{stdout}"),
        });
    }
    Ok((stdout, stderr))
}

async fn skate_stdout(command: &str, args: &[&str]) -> Result<(), SkateError> {
    let mut child = Command::new("./target/debug/skate")
        .args(skate_args(command, args))
        .stdout(stdout())
        .stderr(stderr())
        .spawn()
        .map_err(|e| SkateError {
            exit_code: -1,
            message: e.to_string(),
        })?;

    let status = child.wait().await.map_err(|e| SkateError {
        exit_code: -1,
        message: e.to_string(),
    })?;
    if !status.success() {
        return Err(SkateError {
            exit_code: status.code().unwrap_or_default(),
            message: "".to_string(),
        });
    }

    Ok(())
}

#[tokio::test]
async fn e2e_test() {
    if env::var("SKATE_E2E").is_err() {
        return;
    }

    skate_stdout("config", &["use-context", &e2e_context()])
        .await
        .expect("failed to set context");

    test_cluster_creation()
        .await
        .expect("failed to create cluster");
    test_deployment().await.expect("failed to test deployment");
    test_service().await.expect("failed to test service");
    test_cronjob().await.expect("failed to test cronjob");
    test_secret().await.expect("failed to test secret");
    test_configmap().await.expect("failed to test configmap");
    test_create_node_propagates_secrets()
        .await
        .expect("failed to test create node propagation");
    test_ingress().await.expect("failed to test ingresses");
    test_userns().await.expect("failed to test user namespaces");
    test_pvc_survives_recreation()
        .await
        .expect("failed to test PVC data across pod recreation");
    test_pvc_cordoned_home_node()
        .await
        .expect("failed to test a PVC whose home node is cordoned");
    test_probe_transfer()
        .await
        .expect("failed to probe the nodes' transfer rates");
    test_movable_pvc_moves_off_a_cordoned_node()
        .await
        .expect("failed to move a skate-movable PVC off a cordoned node");
    test_statefulset()
        .await
        .expect("failed to test a statefulset");
    test_delete_deployment_without_service()
        .await
        .expect("failed to delete a deployment without a service");
    test_delete_namespace()
        .await
        .expect("failed to delete namspace");
}

async fn test_cluster_creation() -> Result<(), anyhow::Error> {
    // let user = env::var("USER")?;
    //
    // skate_stdout("delete", &["cluster", "integration-test", "--yes"]);
    // skate_stdout("create", &["cluster", "integration-test"])?;
    // skate_stdout("config", &["use-context", "integration-test"])?;
    // skate_stdout("create", &["node", "--name", "node-1", "--host", &addrs.0, "--subnet-cidr", "20.1.0.0/16", "--key", "/tmp/skate-e2e-key", "--user", &user])?;
    // skate_stdout("create", &["node", "--name", "node-2", "--host", &addrs.1, "--subnet-cidr", "20.2.0.0/16", "--key", "/tmp/skate-e2e-key", "--user", &user])?;
    let (stdout, _stderr) = skate("refresh", &["--json"]).await?;

    let state: Value = serde_json::from_str(&stdout)?;

    let nodes = state["nodes"].as_array().unwrap();
    let mut names: Vec<_> = nodes
        .iter()
        .map(|n| n["node_name"].as_str().unwrap_or_default().to_string())
        .collect();
    names.sort();
    let mut expected = e2e_nodes();
    expected.sort();
    assert_eq!(names, expected);
    for node in nodes {
        assert_eq!(node["status"], "Healthy", "{}", node["node_name"]);
    }

    Ok(())
}

async fn curl_for_content(node: String, url: String, content: String) -> Result<(), anyhow::Error> {
    let (stdout, _stderr) = skate(
        "node-shell",
        // bounded, so an unreachable backend fails this attempt instead of hanging the suite
        &[
            &node,
            "--",
            "curl",
            "--fail",
            "--silent",
            "--max-time",
            "5",
            &url,
        ],
    )
    .await?;
    if !stdout.contains(&content) {
        return Err(anyhow!("{}: expected {}, got {}", node, content, stdout));
    }
    Ok(())
}
async fn test_deployment() -> Result<(), anyhow::Error> {
    let root = env::var("CARGO_MANIFEST_DIR")?;

    skate_stdout(
        "apply",
        &[
            "-f",
            &format!("{root}/tests/manifests/test-deployment.yaml"),
        ],
    )
    .await?;

    let output = skate("get", &["pods", "-n", "test-deployment"]).await?;

    println!("{}", output.0);

    let stdout = output.0;

    let lines = stdout.lines().skip(1);

    assert_eq!(lines.clone().count(), 3);

    for line in lines {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 6 {
            assert_eq!(parts[0], "test-deployment");
            assert!(parts[1].starts_with("dpl-nginx-"));
            assert_eq!(parts[2], "2/2");
            assert_eq!(parts[3], "Running");
            assert_eq!(parts[4], "0");
        }
    }

    let results = retry_all_nodes(10, 1, |node: String| async move {
        let (stdout, _) = skate(
            "node-shell",
            &[
                &node,
                "--",
                "dig",
                "+short",
                "nginx.test-deployment.pod.cluster.skate",
            ],
        )
        .await?;

        let ips = stdout.trim().lines().collect::<Vec<_>>();

        if ips.len() != 3 {
            return Err(anyhow!(
                "expected 3 dns entries, got {}: {:?}",
                ips.len(),
                ips,
            ));
        }

        let futures: FuturesUnordered<_> = ips
            .iter()
            .map(|ip| {
                curl_for_content(
                    node.to_string(),
                    ip.to_string(),
                    "Welcome to nginx!".to_string(),
                )
            })
            .collect();

        let results: Vec<_> = futures.collect().await;

        assert!(results.iter().all(|r| r.is_ok()), "{:?}", results);

        // TODO - check healthchecks work

        Ok(())
    })
    .await;

    assert!(results.iter().all(|r| r.is_ok()), "{:?}", results);

    Ok(())
}

async fn test_service() -> Result<(), anyhow::Error> {
    let root = env::var("CARGO_MANIFEST_DIR")?;

    skate_stdout(
        "apply",
        &["-f", &format!("{root}/tests/manifests/test-service.yaml")],
    )
    .await?;

    let output = skate("get", &["service", "-n", "test-deployment"]).await?;

    println!("{}", output.0);

    let stdout = output.0;

    let lines = stdout.lines().skip(1);

    assert_eq!(lines.clone().count(), 1);

    for line in lines {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 6 {
            assert_eq!(parts[0], "test-deployment");
            assert!(parts[1].starts_with("nginx"));
            assert_eq!(parts[4], "80");
        }
    }

    let results = retry_all_nodes(10, 1, |node: String| async move {
        let (stdout, _) = skate("node-shell", &[&node, "--", "pgrep", "-x", "keepalived"]).await?;

        // keepalived 2 has 2 processes
        let procs = stdout.trim().lines().count();
        if procs != 2 {
            return Err(anyhow!("expected 2 keepalived processes, got {}", procs));
        }
        Ok(())
    })
    .await;

    assert!(results.iter().all(|r| r.is_ok()));
    let host = "nginx.test-deployment.svc.cluster.skate";

    let results = retry_all_nodes(10, 1, |node: String| async move {
        let (stdout, _) = skate("node-shell", &[&node, "--", "dig", "+short", host]).await?;

        let service_ips = stdout.trim().lines().collect::<Vec<_>>();

        if service_ips.len() != 1 {
            return Err(anyhow!(
                "expected 1 dns entry, got {}: {:?}",
                service_ips.len(),
                service_ips,
            ));
        }

        for _ in 0..5 {
            curl_for_content(
                node.to_string(),
                host.to_string(),
                "Welcome to nginx!".to_string(),
            )
            .await?;
        }
        let service_ip = service_ips[0];

        ensure_lvs_realservers(service_ip.to_string(), 80, 3).await?;

        Ok(())
    })
    .await;

    assert!(results.iter().all(|r| r.is_ok()), "{:?}", results);

    Ok(())
}

/// Counts the real servers of virtual service `vs_host:vs_port` in `/proc/net/ip_vs`,
/// which lists addresses and ports in hex.
fn count_lvs_realservers(ip_vs: &str, vs_host: &str, vs_port: u16) -> Result<usize, anyhow::Error> {
    let ip: std::net::Ipv4Addr = vs_host.parse()?;
    let service = format!("{:08X}:{:04X}", u32::from(ip), vs_port);
    let mut lines = ip_vs.lines().skip_while(|l| {
        !(l.starts_with("TCP") && l.split_whitespace().nth(1) == Some(service.as_str()))
    });
    lines
        .next()
        .ok_or_else(|| anyhow!("no virtual service {} in {}", service, ip_vs))?;
    Ok(lines
        .take_while(|l| l.trim_start().starts_with("->"))
        .count())
}

async fn ensure_lvs_realservers(
    vs_host: String,
    vs_port: u16,
    assert_realservers: usize,
) -> Result<(), anyhow::Error> {
    // /proc/net/ip_vs is world-readable, so this needs no sudo (`ipvsadm -L` does)
    let (stdout, _stderr) = skate(
        "node-shell",
        &[&e2e_nodes()[0], "--", "cat", "/proc/net/ip_vs"],
    )
    .await
    .map_err(|e| anyhow!(e).context("reading /proc/net/ip_vs failed"))?;

    let realservers = count_lvs_realservers(&stdout, &vs_host, vs_port)?;

    if realservers != assert_realservers {
        return Err(anyhow!(
            "expected {} realservers, got {}: {}",
            assert_realservers,
            realservers,
            stdout,
        ));
    }

    Ok(())
}

#[test]
fn counts_lvs_realservers() {
    let ip_vs = "IP Virtual Server version 1.2.1 (size=4096)
Prot LocalAddress:Port Scheduler Flags
  -> RemoteAddress:Port Forward Weight ActiveConn InActConn
TCP  0A2A0001:0050 rr
  -> 14010002:0050      Masq    1      0          0
  -> 14020003:0050      Masq    1      0          0
TCP  0A2A0002:0050 rr
  -> 14010004:0050      Masq    1      0          0
";
    assert_eq!(count_lvs_realservers(ip_vs, "10.42.0.1", 80).unwrap(), 2);
    assert_eq!(count_lvs_realservers(ip_vs, "10.42.0.2", 80).unwrap(), 1);
    assert!(count_lvs_realservers(ip_vs, "10.42.0.3", 80).is_err());
}

async fn test_cronjob() -> Result<(), anyhow::Error> {
    let root = env::var("CARGO_MANIFEST_DIR")?;

    skate_stdout(
        "apply",
        &["-f", &format!("{root}/tests/manifests/test-cronjob.yaml")],
    )
    .await?;

    let output = skate("get", &["cronjobs", "-n", "test-cronjob"]).await?;

    println!("{}", output.0);

    let stdout = output.0;

    let lines = stdout.lines().skip(1);

    assert_eq!(lines.clone().count(), 1);

    for line in lines {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 6 {
            assert_eq!(parts[0], "test-cronjob");
            assert!(parts[1].starts_with("echo"));
        }
    }

    // trigger manually by creating a job
    skate_stdout(
        "create",
        &[
            "job",
            "--from",
            "cronjob/echo",
            "-n",
            "test-cronjob",
            "test-cronjob-manual",
        ],
    )
    .await?;

    Ok(())
}

// Values of tests/manifests/test-secret.yaml, base64 as in its `data`.
const TEST_SECRET_VALUES: [(&str, &str); 2] =
    [("username", "dXNlcg=="), ("password", "NTRmNDFkMTJlOGZh")];

async fn test_secret() -> Result<(), anyhow::Error> {
    let root = env::var("CARGO_MANIFEST_DIR")?;

    skate_stdout(
        "apply",
        &["-f", &format!("{root}/tests/manifests/test-secret.yaml")],
    )
    .await?;

    let output = skate("get", &["secrets", "-n", "test-secret"]).await?;

    println!("{}", output.0);

    let stdout = output.0;

    let lines = stdout.lines().skip(1);

    assert_eq!(lines.clone().count(), 1);

    for line in lines {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 4 {
            assert_eq!(parts[0], "test-secret");
            assert!(parts[1].starts_with("sssh"));
            assert!(parts[2].starts_with("2"));
        }
    }

    // the deploy path never returns values
    let (stdout, _) = skate(
        "get",
        &["secret", "sssh", "-n", "test-secret", "-o", "json"],
    )
    .await?;
    let secret: Value = serde_json::from_str(&stdout)?;
    for (key, _) in TEST_SECRET_VALUES {
        assert_eq!(secret["stringData"][key], "<redacted>", "{stdout}");
    }
    assert!(secret["data"].is_null(), "{stdout}");

    assert_secret_values_stored().await?;

    // reschedule re-applies every resource; it must not replace Secret values with the
    // redacted copies the deploy path returns
    skate_admin("cluster", &["reschedule"]).await?;
    assert_secret_values_stored().await?;

    Ok(())
}

/// Logs of the test-configmap reader once it has logged `env=hello-<version>`.
async fn configmap_reader_logs(version: &str) -> Result<String, anyhow::Error> {
    retry(20, 3, || async {
        let (stdout, _) = skate("logs", &["-n", "test-configmap", "deployment/reader"]).await?;
        if stdout.contains(&format!("env=hello-{version}")) {
            Ok(stdout)
        } else {
            Err(anyhow!("version {} not logged yet: {}", version, stdout))
        }
    })
    .await
}

/// A Deployment reads a ConfigMap through envFrom and a volume, keeps its values when the
/// ConfigMap changes, and gets the new ones after a rollout restart (openspec
/// add-configmap). A pod referencing a missing ConfigMap fails to start.
async fn test_configmap() -> Result<(), anyhow::Error> {
    let v1 = templated_manifest("test-configmap.yaml", &[("%VERSION%", "v1")])?;
    skate_stdout("apply", &["-f", &v1]).await?;

    let (stdout, _) = skate("get", &["cm", "-n", "test-configmap"]).await?;
    assert!(stdout.contains("app-config"), "{stdout}");

    let logs = configmap_reader_logs("v1").await?;
    assert!(logs.contains("file=v1"), "{logs}");

    // the ConfigMap is now on both nodes; an unchanged re-apply changes nothing
    let (ok, out) = skate_status("apply", &["-f", &v1]).await?;
    assert!(ok, "{out}");

    // changing the ConfigMap leaves the running pod alone
    let v2 = templated_manifest("test-configmap.yaml", &[("%VERSION%", "v2")])?;
    skate_stdout("apply", &["-f", &v2]).await?;
    let (logs, _) = skate("logs", &["-n", "test-configmap", "deployment/reader"]).await?;
    assert!(
        logs.contains("env=hello-v1") && !logs.contains("v2"),
        "{logs}"
    );

    // a restarted pod reads the new values, as env and as a file
    skate_stdout(
        "rollout",
        &[
            "restart",
            "deployment/reader",
            "-n",
            "test-configmap",
            "--yes",
        ],
    )
    .await?;
    let logs = configmap_reader_logs("v2").await?;
    assert!(logs.contains("file=v2"), "{logs}");

    // the export re-applies unchanged
    let (export, _) = skate(
        "get",
        &["cm", "-n", "test-configmap", "-o", "yaml", "--neat"],
    )
    .await?;
    assert!(
        export.contains("hello-v2") && !export.contains("skate.io/"),
        "{export}"
    );

    // a pod whose ConfigMap doesn't exist in its namespace fails, naming it
    let missing = templated_manifest(
        "test-configmap.yaml",
        &[
            ("%VERSION%", "v3"),
            ("name: app-config", "name: no-such-config"),
        ],
    )?;
    let missing_pod = std::fs::read_to_string(&missing)?
        .split("---")
        .nth(1)
        .unwrap()
        .replace("name: reader", "name: broken")
        .replace("app: reader", "app: broken");
    let missing_path = env::temp_dir().join("skate-e2e-configmap-missing.yaml");
    std::fs::write(&missing_path, missing_pod)?;
    let (ok, out) = skate_status("apply", &["-f", &missing_path.to_string_lossy()]).await?;
    assert!(!ok, "{out}");
    assert!(
        out.contains("\"no-such-config\" not found in namespace \"test-configmap\""),
        "{out}"
    );

    skate_stdout("delete", &["namespace", "test-configmap"]).await?;
    let (stdout, _) = skate("get", &["cm", "-n", "test-configmap"]).await?;
    assert!(!stdout.contains("app-config"), "{stdout}");
    Ok(())
}

/// The admin path returns the manifest's real values, and in sind every node's podman
/// store holds them.
async fn assert_secret_values_stored() -> Result<(), anyhow::Error> {
    let (stdout, _) = skate_admin(
        "get",
        &[
            "secret",
            "sssh",
            "-n",
            "test-secret",
            "--show-values",
            "-o",
            "json",
        ],
    )
    .await?;
    let secret: Value = serde_json::from_str(&stdout)?;
    for (key, value) in TEST_SECRET_VALUES {
        assert_eq!(secret["data"][key], value, "{key}");
    }

    if e2e_context() != "sind" {
        return Ok(());
    }
    for node in e2e_nodes() {
        let output = Command::new("docker")
            .args([
                "exec",
                &node,
                "podman",
                "secret",
                "inspect",
                "--showsecret",
                "--format",
                "{{.SecretData}}",
                "sssh.test-secret",
            ])
            .output()
            .await?;
        assert!(
            output.status.success(),
            "{node}: podman secret inspect failed"
        );
        let stored = String::from_utf8_lossy(&output.stdout);
        for (key, value) in TEST_SECRET_VALUES {
            assert!(
                stored.contains(value),
                "{node}: stored Secret lost its {key} value"
            );
        }
    }
    Ok(())
}

/// Re-running `create node` copies the cluster's Secrets to a node that lacks them, with
/// their values. sind only: it removes the Secret from a node's podman store and needs
/// the sind port and subnet layout.
async fn test_create_node_propagates_secrets() -> Result<(), anyhow::Error> {
    if e2e_context() != "sind" {
        return Ok(());
    }
    let node = "sind-node-2";
    let removed = Command::new("docker")
        .args(["exec", node, "podman", "secret", "rm", "sssh.test-secret"])
        .output()
        .await?;
    assert!(
        removed.status.success(),
        "failed to remove the Secret from {node}"
    );

    let peer_host = Command::new("docker")
        .args([
            "inspect",
            "-f",
            "{{range.NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
            node,
        ])
        .output()
        .await?;
    let peer_host = String::from_utf8_lossy(&peer_host.stdout)
        .trim()
        .to_string();

    // the arguments sind used for its second node
    let mut args = vec![
        "node",
        "--name",
        node,
        "--host",
        "127.0.0.1",
        "--peer-host",
        &peer_host,
        "--port",
        "2222",
        "--peer-port",
        "22",
        "--subnet-cidr",
        "20.2.0.0/16",
    ];
    let skatelet = env::var("SKATELET_PATH").ok();
    if let Some(path) = &skatelet {
        args.extend(["--skatelet-binary", path]);
    }
    skate_admin("create", &args).await?;

    assert_secret_values_stored().await
}

async fn test_ingress() -> Result<(), anyhow::Error> {
    let root = env::var("CARGO_MANIFEST_DIR")?;

    skate_stdout(
        "apply",
        &["-f", &format!("{root}/tests/manifests/test-ingress.yaml")],
    )
    .await?;

    let output = skate("get", &["ingress", "-n", "test-ingress"]).await?;

    println!("{}", output.0);

    let stdout = output.0;

    let lines = stdout.lines().skip(1);

    assert_eq!(lines.clone().count(), 1);

    for line in lines {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 7 {
            assert_eq!(parts[0], "test-ingress");
            assert!(parts[1].starts_with("external"));
            assert!(parts[2].starts_with("external"));
            assert!(parts[3].starts_with("nginx.example.com"));
            assert!(parts[5].starts_with("80,443"));
        }
    }

    Ok(())
}

/// Parses the `uid=` and `uid_map=` lines the test-userns pod writes. Returns the
/// container UID and the host UID container UID 0 maps to.
fn parse_userns_output(logs: &str) -> Result<(u32, u64), anyhow::Error> {
    let field = |key: &str| {
        logs.lines()
            .find_map(|l| l.split_once(key).map(|(_, v)| v.trim().to_string()))
            .ok_or_else(|| anyhow!("no {} line in logs: {}", key, logs))
    };
    let uid = field("uid=")?.parse::<u32>()?;
    let map = field("uid_map=")?;
    let map: Vec<u64> = map
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<_, _>>()?;
    match map.as_slice() {
        [0, outside, _] => Ok((uid, *outside)),
        _ => Err(anyhow!("unexpected uid_map {:?}", map)),
    }
}

async fn test_userns() -> Result<(), anyhow::Error> {
    let root = env::var("CARGO_MANIFEST_DIR")?;

    skate_stdout(
        "apply",
        &["-f", &format!("{root}/tests/manifests/test-userns.yaml")],
    )
    .await?;

    let (uid, host_uid) = retry(20, 3, || async {
        let (stdout, _) = skate("logs", &["-n", "test-userns", "daemonset/userns"]).await?;
        println!("{}", stdout);
        parse_userns_output(&stdout)
    })
    .await?;

    // root inside the container...
    assert_eq!(uid, 0);
    // ...is an unprivileged host UID, above the regular user range (not the identity
    // map `0 0 4294967295` of the host user namespace)
    assert_ne!(host_uid, 0);
    assert!(
        host_uid >= 65536,
        "container root maps to host UID {}",
        host_uid
    );

    skate_stdout("delete", &["namespace", "test-userns"]).await?;
    Ok(())
}

#[test]
fn parses_userns_output() {
    let logs = "2026-11-30T10:00:00Z userns-id uid=0\n2026-11-30T10:00:00Z userns-id uid_map=0 231072 1024\n";
    assert_eq!(parse_userns_output(logs).unwrap(), (0, 231072));
    let host = "uid=0\nuid_map=0 0 4294967295\n";
    assert_eq!(parse_userns_output(host).unwrap(), (0, 0));
    assert!(parse_userns_output("uid=0\n").is_err());
}

/// Runs skate and returns its exit status with stdout and stderr, whether it succeeded
/// or not. The scheduler prints per-operation failures on stdout.
async fn skate_status(command: &str, args: &[&str]) -> Result<(bool, String), anyhow::Error> {
    println!(
        "running command: {}",
        [&["skate", command], args].concat().join(" ").green()
    );
    let output = Command::new("./target/debug/skate")
        .args(skate_args(command, args))
        .output()
        .await?;
    let out = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    println!("{}", out);
    Ok((output.status.success(), out))
}

/// Writes manifest `name` from tests/manifests with each `(placeholder, value)` replaced,
/// returning the file's path.
fn templated_manifest(name: &str, values: &[(&str, &str)]) -> Result<String, anyhow::Error> {
    let root = env::var("CARGO_MANIFEST_DIR")?;
    let mut text = std::fs::read_to_string(format!("{root}/tests/manifests/{name}"))?;
    for (k, v) in values {
        text = text.replace(k, v);
    }
    let path = env::temp_dir().join(format!(
        "skate-e2e-{}-{}",
        values.iter().map(|(_, v)| *v).collect::<Vec<_>>().join("-"),
        name
    ));
    std::fs::write(&path, text)?;
    Ok(path.to_string_lossy().to_string())
}

/// The node `skate apply` output says pod `pod` was created on.
fn created_on(apply_output: &str, pod: &str) -> Option<String> {
    let needle = format!("Pod {} created on node ", pod);
    apply_output
        .lines()
        .find_map(|l| l.split_once(&needle).map(|(_, n)| n.trim().to_string()))
}

/// PVC `test-pvc/data` as `skate get pvc -o json` shows it: (home node, UID base).
async fn pvc_home_and_base() -> Result<(String, u64), anyhow::Error> {
    let (stdout, _) = skate("get", &["pvc", "data", "-n", "test-pvc", "-o", "json"]).await?;
    let pvc: Value = serde_json::from_str(&stdout)?;
    let annotations = &pvc["metadata"]["annotations"];
    let home = annotations["skate.io/home-node"]
        .as_str()
        .ok_or_else(|| anyhow!("no home node: {}", stdout))?
        .to_string();
    let base = annotations["skate.io/uid-base"]
        .as_str()
        .ok_or_else(|| anyhow!("no uid base: {}", stdout))?
        .parse()?;
    Ok((home, base))
}

/// Logs of the test-pvc replica, once it has reported `appended=<version>` or
/// `append-failed=<version>`.
async fn pvc_pod_logs(version: &str) -> Result<String, anyhow::Error> {
    retry(20, 3, || async {
        let (stdout, _) = skate("logs", &["-n", "test-pvc", "deployment/db"]).await?;
        if stdout.contains(&format!("appended={version}"))
            || stdout.contains(&format!("append-failed={version}"))
        {
            Ok(stdout)
        } else {
            Err(anyhow!("version {} not logged yet: {}", version, stdout))
        }
    })
    .await
}

/// A PVC's pod keeps writing its own files after other pods take and release
/// `--userns=auto` blocks on its node and it is recreated by an edit
/// (openspec add-local-storage-class, "Volume data stays writable across pod recreation").
async fn test_pvc_survives_recreation() -> Result<(), anyhow::Error> {
    let v1 = templated_manifest("test-pvc.yaml", &[("%VERSION%", "v1")])?;
    let (ok, out) = skate_status("apply", &["-f", &v1]).await?;
    assert!(ok, "{out}");
    let first = created_on(&out, "dpl-db-0.test-pvc").ok_or_else(|| anyhow!("{out}"))?;

    let (home, base) = pvc_home_and_base().await?;
    assert_eq!(home, first);
    let logs = pvc_pod_logs("v1").await?;
    assert!(logs.contains("appended=v1"), "{logs}");
    // container root maps to the PVC's pinned block
    assert!(logs.contains(&format!("uid_map=0 {base} 1024")), "{logs}");

    // other pods take --userns=auto blocks on the home node, then some are released
    let churn = templated_manifest("test-pvc-churn.yaml", &[("%NODE%", &home)])?;
    skate_stdout("apply", &["-f", &churn]).await?;
    retry(20, 3, || async {
        let (stdout, _) = skate("get", &["pods", "-n", "test-pvc-churn"]).await?;
        let running = stdout.lines().filter(|l| l.contains("Running")).count();
        if running == 3 {
            Ok(())
        } else {
            Err(anyhow!("{} churn pods running: {}", running, stdout))
        }
    })
    .await?;
    skate_stdout("delete", &["deployment", "churn", "-n", "test-pvc-churn"]).await?;
    skate_stdout("apply", &["-f", &churn]).await?;

    // an edit recreates the pod, on the home node, still able to append
    let v2 = templated_manifest("test-pvc.yaml", &[("%VERSION%", "v2")])?;
    let (ok, out) = skate_status("apply", &["-f", &v2]).await?;
    assert!(ok, "{out}");
    assert_eq!(
        created_on(&out, "dpl-db-0.test-pvc"),
        Some(home.clone()),
        "{out}"
    );
    let logs = pvc_pod_logs("v2").await?;
    assert!(logs.contains("appended=v2"), "{logs}");
    assert!(
        logs.contains("line=v1") && logs.contains("line=v2"),
        "{logs}"
    );
    assert!(logs.contains(&format!("uid_map=0 {base} 1024")), "{logs}");

    skate_stdout("delete", &["namespace", "test-pvc-churn"]).await?;
    Ok(())
}

/// Cordoning a PVC's home node makes an apply that has to recreate its pod fail with
/// an error naming the PVC and the node, leaving the running pod alone; and a PVC in use
/// can't be deleted. Runs after `test_pvc_survives_recreation`.
async fn test_pvc_cordoned_home_node() -> Result<(), anyhow::Error> {
    let (home, _) = pvc_home_and_base().await?;
    skate_stdout("cordon", &[&home]).await?;

    let v3 = templated_manifest("test-pvc.yaml", &[("%VERSION%", "v3")])?;
    let result = skate_status("apply", &["-f", &v3]).await;
    // uncordon before asserting, so a failure doesn't leave the node cordoned
    skate_stdout("uncordon", &[&home]).await?;
    let (ok, out) = result?;
    assert!(!ok, "apply should fail: {out}");
    assert!(
        out.contains("PersistentVolumeClaim test-pvc/data")
            && out.contains(&format!("lives on node {home}, which is cordoned")),
        "{out}"
    );
    assert_eq!(created_on(&out, "dpl-db-0.test-pvc"), None, "{out}");
    // the v2 pod is still the one running
    let (stdout, _) = skate("get", &["pods", "-n", "test-pvc"]).await?;
    assert_eq!(stdout.lines().skip(1).count(), 1, "{stdout}");
    let logs = pvc_pod_logs("v2").await?;
    assert!(!logs.contains("v3"), "{logs}");

    // in use: refused, naming the pod
    let (ok, out) = skate_status("delete", &["pvc", "data", "-n", "test-pvc"]).await?;
    assert!(!ok, "{out}");
    assert!(out.contains("mounted by pod dpl-db-0.test-pvc"), "{out}");

    skate_stdout("delete", &["deployment", "db", "-n", "test-pvc"]).await?;
    skate_stdout("delete", &["pvc", "data", "-n", "test-pvc"]).await?;
    let (stdout, _) = skate("get", &["pvc", "-n", "test-pvc"]).await?;
    assert!(stdout.contains("No resources found"), "{stdout}");
    skate_stdout("delete", &["namespace", "test-pvc"]).await?;
    Ok(())
}

/// `test-move/data` as `skate get pvc -o json` shows it: its annotations.
async fn movable_pvc_annotations() -> Result<Value, anyhow::Error> {
    let (stdout, _) = skate("get", &["pvc", "data", "-n", "test-move", "-o", "json"]).await?;
    let pvc: Value = serde_json::from_str(&stdout)?;
    Ok(pvc["metadata"]["annotations"].clone())
}

/// Logs of the test-move replica once they hold `lines` lines of its log file.
async fn movable_pod_logs(lines: usize) -> Result<String, anyhow::Error> {
    retry(20, 3, || async {
        let (stdout, _) = skate("logs", &["-n", "test-move", "deployment/db"]).await?;
        // lines come back as "<pod>-<container> <timestamp> line=..."
        if stdout.lines().filter(|l| l.contains(" line=")).count() >= lines {
            Ok(stdout)
        } else {
            Err(anyhow!("fewer than {} log lines yet: {}", lines, stdout))
        }
    })
    .await
}

/// Every node's transfer rate is probed against another node (openspec
/// add-movable-storage-class, task 2.4).
async fn test_probe_transfer() -> Result<(), anyhow::Error> {
    let (ok, out) = skate_status("cluster", &["probe-transfer"]).await?;
    assert!(ok, "{out}");
    for node in e2e_nodes() {
        assert!(
            out.contains(&format!("node {node} sends ")),
            "no rate for {node}: {out}"
        );
    }
    Ok(())
}

/// A pod with a `skate-movable` PVC moves, with its data, off its cordoned home node on
/// reschedule; the old node keeps a stale copy until it's removed (openspec
/// add-movable-storage-class, task 5.1).
async fn test_movable_pvc_moves_off_a_cordoned_node() -> Result<(), anyhow::Error> {
    let v1 = templated_manifest("test-pvc-movable.yaml", &[("%VERSION%", "v1")])?;
    let (ok, out) = skate_status("apply", &["-f", &v1]).await?;
    assert!(ok, "{out}");
    let home = created_on(&out, "dpl-db-0.test-move").ok_or_else(|| anyhow!("{out}"))?;
    let logs = movable_pod_logs(1).await?;
    assert!(logs.contains("appended=v1"), "{logs}");
    let target = e2e_nodes()
        .into_iter()
        .find(|n| *n != home)
        .ok_or_else(|| anyhow!("no node other than {home}"))?;

    skate_stdout("cordon", &[&home]).await?;
    let dry_run = skate_admin("cluster", &["reschedule", "--dry-run"]).await;
    let moved = match &dry_run {
        Ok(_) => skate_admin("cluster", &["reschedule"]).await,
        Err(_) => Ok(Default::default()),
    };
    // uncordon before asserting, so a failure doesn't leave the node cordoned
    skate_stdout("uncordon", &[&home]).await?;

    // the dry run lists the move and changes nothing
    let (stdout, stderr) = dry_run?;
    let plan = format!("{stdout}{stderr}");
    assert!(
        plan.contains("PersistentVolumeClaim test-move/data")
            && plan.contains(&format!("from {home} to {target}")),
        "{plan}"
    );

    let (stdout, stderr) = moved?;
    let out = format!("{stdout}{stderr}");
    println!("{out}");
    assert!(out.contains(&format!("moved to {target}")), "{out}");
    let annotations = movable_pvc_annotations().await?;
    assert_eq!(
        annotations["skate.io/home-node"],
        target.as_str(),
        "{annotations}"
    );
    let stale = annotations["skate.io/stale-copies"]
        .as_str()
        .ok_or_else(|| anyhow!("no stale copies: {annotations}"))?;
    assert!(stale.contains(&home), "{stale}");
    let (stdout, _) = skate("get", &["pvc", "-n", "test-move"]).await?;
    assert!(stdout.contains(&home), "stale copy not listed: {stdout}");

    // the moved pod reads the old data and appends to it
    let logs = movable_pod_logs(2).await?;
    assert!(
        logs.contains("appended=v1") && !logs.contains("append-failed"),
        "{logs}"
    );
    assert_eq!(
        logs.lines().filter(|l| l.ends_with(" line=v1")).count(),
        2,
        "{logs}"
    );

    skate_stdout(
        "delete",
        &["stale-copy", "-n", "test-move", "data", "--node", &home],
    )
    .await?;
    let annotations = movable_pvc_annotations().await?;
    assert!(
        !annotations["skate.io/stale-copies"]
            .as_str()
            .unwrap_or_default()
            .contains(&home),
        "{annotations}"
    );
    skate_stdout("delete", &["deployment", "db", "-n", "test-move"]).await?;
    skate_stdout("delete", &["pvc", "data", "-n", "test-move"]).await?;
    skate_stdout("delete", &["namespace", "test-move"]).await?;
    Ok(())
}

#[test]
fn finds_the_node_a_pod_was_created_on() {
    let out = "+ PersistentVolumeClaim data.test-pvc created on node n1\n+ Pod dpl-db-0.test-pvc created on node node-2\n";
    assert_eq!(created_on(out, "dpl-db-0.test-pvc"), Some("node-2".into()));
    assert_eq!(created_on(out, "other.test-pvc"), None);
}

/// Removing a deployment's pods must not depend on a Service of the same name: without
/// one there's no ipvsmon unit, and pod removal used to fail on it.
async fn test_delete_deployment_without_service() -> Result<(), anyhow::Error> {
    let root = env::var("CARGO_MANIFEST_DIR")?;
    skate_stdout(
        "apply",
        &[
            "-f",
            &format!("{root}/tests/manifests/test-no-service.yaml"),
        ],
    )
    .await?;
    let (stdout, _) = skate("get", &["pods", "-n", "test-no-service"]).await?;
    assert_eq!(stdout.lines().skip(1).count(), 2, "{stdout}");

    skate_stdout("delete", &["deployment", "lonely", "-n", "test-no-service"]).await?;

    let (stdout, _) = skate("get", &["pods", "-n", "test-no-service"]).await?;
    assert_eq!(stdout.lines().skip(1).count(), 0, "{stdout}");
    Ok(())
}

/// The line numbers in `apply_output` where pods `sts-db-0` .. `sts-db-{n-1}` of namespace
/// `test-statefulset` were created, in ordinal order.
fn statefulset_creates(apply_output: &str, n: usize) -> Vec<Option<usize>> {
    (0..n)
        .map(|i| {
            let needle = format!("Pod sts-db-{i}.test-statefulset created on node ");
            apply_output.lines().position(|l| l.contains(&needle))
        })
        .collect()
}

/// A StatefulSet's pods start in order with their stable names and hostnames, each has
/// its own DNS record, and a replaced pod sees the data its predecessor wrote to its PVC
/// (openspec change `statefulsets`).
async fn test_statefulset() -> Result<(), anyhow::Error> {
    let v1 = templated_manifest("test-statefulset.yaml", &[("%VERSION%", "v1")])?;
    let (ok, out) = skate_status("apply", &["-f", &v1]).await?;
    assert!(ok, "{out}");
    let creates = statefulset_creates(&out, 3);
    assert!(
        creates.iter().all(Option::is_some) && creates.windows(2).all(|w| w[0] < w[1]),
        "pods not created in order: {creates:?}\n{out}"
    );

    // the apply waits for each pod but the last to be ready
    retry(20, 2, || async {
        let (stdout, _) = skate("get", &["sts", "db", "-n", "test-statefulset"]).await?;
        if stdout.contains("3/3") {
            Ok(())
        } else {
            Err(anyhow!("not every pod is ready yet: {}", stdout))
        }
    })
    .await?;
    let (stdout, _) = skate("get", &["pvc", "-n", "test-statefulset"]).await?;
    for i in 0..3 {
        assert!(stdout.contains(&format!("data-db-{i}")), "{stdout}");
    }

    let logs = retry(20, 3, || async {
        let (stdout, _) = skate("logs", &["-n", "test-statefulset", "statefulset/db"]).await?;
        if (0..3).all(|i| stdout.contains(&format!("host=db-{i} version=v1"))) {
            Ok(stdout)
        } else {
            Err(anyhow!("not every pod logged yet: {}", stdout))
        }
    })
    .await?;
    assert!(logs.contains("line=db-1=v1"), "{logs}");

    let results = retry_all_nodes(10, 1, |node: String| async move {
        for i in 0..3 {
            let name = format!("db-{i}.db.test-statefulset.pod.cluster.skate");
            let (stdout, _) = skate("node-shell", &[&node, "--", "dig", "+short", &name]).await?;
            let ips = stdout.trim().lines().count();
            if ips != 1 {
                return Err(anyhow!("{name}: expected 1 address, got {ips}: {stdout}"));
            }
        }
        let (stdout, _) = skate(
            "node-shell",
            &[
                &node,
                "--",
                "dig",
                "+short",
                "db.test-statefulset.pod.cluster.skate",
            ],
        )
        .await?;
        match stdout.trim().lines().count() {
            3 => Ok(()),
            n => Err(anyhow!(
                "expected 3 addresses for the set, got {n}: {stdout}"
            )),
        }
    })
    .await;
    assert!(results.iter().all(|r| r.is_ok()), "{:?}", results);

    // a new version replaces the pods from the highest ordinal down, keeping their data
    let v2 = templated_manifest("test-statefulset.yaml", &[("%VERSION%", "v2")])?;
    let (ok, out) = skate_status("apply", &["-f", &v2]).await?;
    assert!(ok, "{out}");
    let creates = statefulset_creates(&out, 3);
    assert!(
        creates.iter().all(Option::is_some) && creates.windows(2).all(|w| w[0] > w[1]),
        "pods not replaced from the highest ordinal down: {creates:?}\n{out}"
    );
    let logs = retry(20, 3, || async {
        let (stdout, _) = skate("logs", &["-n", "test-statefulset", "statefulset/db"]).await?;
        if (0..3).all(|i| stdout.contains(&format!("line=db-{i}=v2"))) {
            Ok(stdout)
        } else {
            Err(anyhow!("not every pod logged v2 yet: {}", stdout))
        }
    })
    .await?;
    for i in 0..3 {
        assert!(logs.contains(&format!("line=db-{i}=v1")), "{logs}");
    }

    skate_stdout("delete", &["statefulset", "db", "-n", "test-statefulset"]).await?;
    let (stdout, _) = skate("get", &["pods", "-n", "test-statefulset"]).await?;
    assert_eq!(stdout.lines().skip(1).count(), 0, "{stdout}");
    let (stdout, _) = skate("get", &["pvc", "-n", "test-statefulset"]).await?;
    assert!(stdout.contains("data-db-0"), "{stdout}");

    skate_stdout("delete", &["namespace", "test-statefulset"]).await?;
    Ok(())
}

async fn test_delete_namespace() -> Result<(), anyhow::Error> {
    skate_stdout("delete", &["namespace", "test-deployment"]).await?;

    let (stdout, _stderr) = skate("get", &["pods", "-n", "test-deployment"]).await?;
    let lines = stdout.lines().skip(1);
    assert_eq!(lines.clone().count(), 0);
    Ok(())
}
