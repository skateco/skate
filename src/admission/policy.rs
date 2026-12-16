// The node admission policy: a root-owned YAML file granting host privileges per
// namespace. See design.md D2.
//
// ```yaml
// version: 1
// defaults: {}            # grants for namespaces not listed below
// namespaces:
//   monitoring:
//     hostPID: true
//     capabilities: [SYS_PTRACE]
//     hostPath:
//       - prefix: /proc
//         readOnly: true
// ```

use crate::validation::dns1123_label;
use anyhow::{Context, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;

pub const POLICY_PATH: &str = "/etc/skate/policy.yaml";
pub const POLICY_VERSION: u32 = 1;

const DEFAULT_POLICY: &str = include_str!("../resources/default-policy.yaml");

/// A hostPath grant. Covers any path whose canonical form lies under the canonical
/// form of `prefix`. A `read_only` grant covers read-only mounts only.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Hash)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct HostPathGrant {
    pub prefix: String,
    #[serde(default)]
    pub read_only: bool,
}

/// The host privileges granted to a namespace. Everything defaults to not granted.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Hash)]
#[serde(deny_unknown_fields, rename_all = "camelCase", default)]
pub struct Grants {
    /// `securityContext.privileged: true` on any container.
    pub privileged: bool,
    pub host_network: bool,
    #[serde(rename = "hostPID")]
    pub host_pid: bool,
    #[serde(rename = "hostIPC")]
    pub host_ipc: bool,
    /// `spec.hostUsers: true`.
    pub host_users: bool,
    /// Capabilities containers may add, eg `NET_ADMIN` (the `CAP_` prefix is optional).
    pub capabilities: Vec<String>,
    pub host_path: Vec<HostPathGrant>,
    /// Sysctl names a pod may set, eg `net.core.somaxconn`.
    pub sysctls: Vec<String>,
    /// `seccompProfile` of type `Unconfined` or `Localhost`.
    pub seccomp_unconfined: bool,
    /// `appArmorProfile` of type `Unconfined` or `Localhost`.
    pub app_armor_unconfined: bool,
    /// Any non-empty `seLinuxOptions`.
    #[serde(rename = "seLinuxOptions")]
    pub se_linux_options: bool,
    /// `procMount: Unmasked`.
    pub unmasked_proc_mount: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub version: u32,
    #[serde(default)]
    pub defaults: Grants,
    #[serde(default)]
    pub namespaces: BTreeMap<String, Grants>,
    /// Where the policy came from, for error messages.
    #[serde(skip)]
    pub source: String,
}

impl Policy {
    /// A policy with no namespaces and empty defaults: nothing is granted to anyone.
    pub fn defaults_only(source: &str) -> Self {
        Policy {
            version: POLICY_VERSION,
            defaults: Grants::default(),
            namespaces: BTreeMap::new(),
            source: source.to_string(),
        }
    }

    /// The grants for `namespace`: its own entry if listed, else `defaults`. Entries
    /// replace the defaults rather than merging with them.
    pub fn grants_for(&self, namespace: &str) -> &Grants {
        self.namespaces.get(namespace).unwrap_or(&self.defaults)
    }

    pub fn parse(contents: &str, source: &str) -> Result<Self, anyhow::Error> {
        let mut policy: Policy = serde_yaml::from_str(contents)
            .map_err(|e| anyhow!("invalid policy {}: {}", source, e))?;
        policy.source = source.to_string();
        policy
            .validate()
            .with_context(|| format!("invalid policy {}", source))?;
        Ok(policy)
    }

    pub fn validate(&self) -> Result<(), anyhow::Error> {
        if self.version != POLICY_VERSION {
            return Err(anyhow!(
                "unsupported version {}, expected {}",
                self.version,
                POLICY_VERSION
            ));
        }
        validate_grants("defaults", &self.defaults)?;
        for (ns, grants) in &self.namespaces {
            dns1123_label("namespaces key", ns)?;
            validate_grants(&format!("namespaces.{}", ns), grants)?;
        }
        Ok(())
    }

    /// The policy shipped with skate. See src/resources/default-policy.yaml.
    pub fn embedded_default(source: &str) -> Self {
        Policy::parse(DEFAULT_POLICY, source).expect("embedded default policy must be valid")
    }
}

fn validate_grants(at: &str, grants: &Grants) -> Result<(), anyhow::Error> {
    for g in &grants.host_path {
        if !g.prefix.starts_with('/') {
            return Err(anyhow!(
                "{}.hostPath prefix {:?} must be an absolute path",
                at,
                g.prefix
            ));
        }
    }
    for c in &grants.capabilities {
        let n = normalize_capability(c);
        if n.is_empty() || !n.bytes().all(|b| b.is_ascii_uppercase() || b == b'_') {
            return Err(anyhow!("{}.capabilities: invalid capability {:?}", at, c));
        }
    }
    for s in &grants.sysctls {
        if s.is_empty() || s.contains(char::is_whitespace) {
            return Err(anyhow!("{}.sysctls: invalid sysctl {:?}", at, s));
        }
    }
    Ok(())
}

/// `cap_net_admin`, `CAP_NET_ADMIN` and `NET_ADMIN` all become `NET_ADMIN`.
pub fn normalize_capability(cap: &str) -> String {
    let upper = cap.trim().to_ascii_uppercase();
    upper.strip_prefix("CAP_").unwrap_or(&upper).to_string()
}

/// Reads a policy file. Returns `Ok(None)` if the file does not exist, and an error if it
/// exists but can't be read or parsed (admission then fails closed).
///
/// A missing file means "defaults only": no namespace is granted anything. Callers that
/// want that should use `Policy::defaults_only`. Until node provisioning installs the
/// file (group 8), the node uses the embedded default instead; see `load_node_policy`.
pub fn load_policy_file(path: &Path) -> Result<Option<Policy>, anyhow::Error> {
    let source = path.display().to_string();
    match std::fs::read_to_string(path) {
        Ok(contents) => Policy::parse(&contents, &source).map(Some),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow!(e).context(format!("failed to read policy {}", source))),
    }
}

/// Loads the node's policy from `path` (normally `POLICY_PATH`).
///
/// Interim behaviour: node provisioning does not write the policy file yet, so when it is
/// absent this falls back to the embedded default policy, which grants only the `skate`
/// namespace what ingress and coredns need. Once provisioning installs the file, a missing
/// file should mean `Policy::defaults_only`.
pub fn load_node_policy(path: &Path) -> Result<Policy, anyhow::Error> {
    match load_policy_file(path)? {
        Some(p) => Ok(p),
        None => Ok(Policy::embedded_default(&format!(
            "{} (not present, using the built-in default policy)",
            path.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::tempdir::TempDir;

    #[test]
    fn parses_full_policy() {
        let p = Policy::parse(
            r#"
version: 1
defaults: {}
namespaces:
  monitoring:
    privileged: false
    hostNetwork: true
    hostPID: true
    hostIPC: true
    hostUsers: true
    capabilities: [SYS_PTRACE, cap_net_admin]
    hostPath:
      - prefix: /proc
        readOnly: true
      - prefix: /var/lib/monitoring
    sysctls: [net.core.somaxconn]
    seccompUnconfined: true
    appArmorUnconfined: true
    seLinuxOptions: true
    unmaskedProcMount: true
"#,
            "test",
        )
        .unwrap();
        let g = p.grants_for("monitoring");
        assert!(g.host_network && g.host_pid && g.host_ipc && g.host_users);
        assert!(!g.privileged);
        assert_eq!(g.capabilities, vec!["SYS_PTRACE", "cap_net_admin"]);
        assert_eq!(
            g.host_path,
            vec![
                HostPathGrant {
                    prefix: "/proc".to_string(),
                    read_only: true
                },
                HostPathGrant {
                    prefix: "/var/lib/monitoring".to_string(),
                    read_only: false
                },
            ]
        );
        assert_eq!(g.sysctls, vec!["net.core.somaxconn"]);
        assert!(g.seccomp_unconfined && g.app_armor_unconfined);
        assert!(g.se_linux_options && g.unmasked_proc_mount);
        assert_eq!(p.source, "test");
    }

    #[test]
    fn unlisted_namespace_gets_defaults() {
        let p = Policy::parse(
            "version: 1\nnamespaces:\n  monitoring:\n    hostPID: true\n",
            "test",
        )
        .unwrap();
        assert_eq!(p.grants_for("web"), &Grants::default());
        assert_eq!(p.defaults, Grants::default());
    }

    #[test]
    fn rejects_invalid_policies() {
        let cases = [
            ("unknown top-level key", "version: 1\nextra: true\n"),
            (
                "unknown grant key",
                "version: 1\nnamespaces:\n  web:\n    hostNet: true\n",
            ),
            (
                "unknown defaults key",
                "version: 1\ndefaults:\n  everything: true\n",
            ),
            (
                "unknown hostPath key",
                "version: 1\nnamespaces:\n  web:\n    hostPath:\n      - prefix: /a\n        mode: rw\n",
            ),
            ("missing version", "namespaces: {}\n"),
            ("wrong version", "version: 2\n"),
            (
                "wrong type",
                "version: 1\nnamespaces:\n  web:\n    hostPID: yes please\n",
            ),
            (
                "relative prefix",
                "version: 1\nnamespaces:\n  web:\n    hostPath:\n      - prefix: var/lib\n",
            ),
            (
                "invalid namespace",
                "version: 1\nnamespaces:\n  Web:\n    hostPID: true\n",
            ),
            (
                "invalid capability",
                "version: 1\nnamespaces:\n  web:\n    capabilities: [\"NET ADMIN\"]\n",
            ),
            ("not yaml", "version: [1\n"),
        ];
        for (case, yaml) in cases {
            let err = Policy::parse(yaml, "/etc/skate/policy.yaml");
            assert!(err.is_err(), "{} should be rejected", case);
            let msg = format!("{:#}", err.unwrap_err());
            assert!(msg.contains("/etc/skate/policy.yaml"), "{}: {}", case, msg);
        }
    }

    #[test]
    fn missing_file_is_none_and_node_falls_back_to_embedded_default() {
        let dir = TempDir::new();
        let path = dir.path().join("policy.yaml");
        assert!(load_policy_file(&path).unwrap().is_none());

        let p = load_node_policy(&path).unwrap();
        assert_eq!(p.namespaces, Policy::embedded_default("x").namespaces);
        assert!(
            p.source.contains(&path.display().to_string()),
            "{}",
            p.source
        );
        assert_eq!(p.grants_for("web"), &Grants::default());
    }

    #[test]
    fn loads_file_from_disk() {
        let dir = TempDir::new();
        let path = dir.path().join("policy.yaml");
        std::fs::write(
            &path,
            "version: 1\nnamespaces:\n  web:\n    hostNetwork: true\n",
        )
        .unwrap();
        let p = load_node_policy(&path).unwrap();
        assert!(p.grants_for("web").host_network);
        assert!(!p.namespaces.contains_key("skate"));
        assert_eq!(p.source, path.display().to_string());
    }

    #[test]
    fn invalid_file_on_disk_fails_closed() {
        let dir = TempDir::new();
        let path = dir.path().join("policy.yaml");
        std::fs::write(&path, "version: 1\nbogus: 1\n").unwrap();
        assert!(load_policy_file(&path).is_err());
        assert!(load_node_policy(&path).is_err());
    }

    #[test]
    fn embedded_default_grants_only_skate() {
        let p = Policy::embedded_default("test");
        assert_eq!(p.defaults, Grants::default());
        assert_eq!(p.namespaces.keys().collect::<Vec<_>>(), vec!["skate"]);
        let skate = p.grants_for("skate");
        assert_eq!(
            skate,
            &Grants {
                host_network: true,
                host_path: vec![
                    HostPathGrant {
                        prefix: "/var/lib/skate/dns".to_string(),
                        read_only: false
                    },
                    HostPathGrant {
                        prefix: "/etc/resolv.conf".to_string(),
                        read_only: true
                    },
                    HostPathGrant {
                        prefix: "/var/lib/skate/ingress".to_string(),
                        read_only: false
                    },
                ],
                ..Default::default()
            }
        );
    }

    #[test]
    fn normalizes_capabilities() {
        assert_eq!(normalize_capability("cap_net_admin"), "NET_ADMIN");
        assert_eq!(normalize_capability("NET_ADMIN"), "NET_ADMIN");
        assert_eq!(normalize_capability("CAP_SYS_ADMIN"), "SYS_ADMIN");
    }
}
