// Classifies the host privileges a pod needs (design.md D2). Runs after the field
// allowlist in fields.rs, so every field reaching here is one of the known ones.

use super::policy::normalize_capability;
use k8s_openapi::api::core::v1::{
    AppArmorProfile, Container, Pod, SELinuxOptions, SeccompProfile, Volume,
};
use std::collections::BTreeMap;
use std::fmt::{Display, Formatter};
use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Privilege {
    Privileged,
    HostNetwork,
    HostPID,
    HostIPC,
    HostUsers,
    Capability(String),
    HostPath {
        /// As written in the manifest (plus any subPath).
        requested: String,
        /// With `..` and, where the path exists, symlinks resolved.
        canonical: PathBuf,
        writable: bool,
    },
    Sysctl(String),
    /// seccompProfile type, `Unconfined` or `Localhost`.
    Seccomp(String),
    /// appArmorProfile type, `Unconfined` or `Localhost`.
    AppArmor(String),
    SELinuxOptions,
    UnmaskedProcMount,
}

impl Display for Privilege {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Privilege::Privileged => write!(f, "privileged"),
            Privilege::HostNetwork => write!(f, "hostNetwork"),
            Privilege::HostPID => write!(f, "hostPID"),
            Privilege::HostIPC => write!(f, "hostIPC"),
            Privilege::HostUsers => write!(f, "hostUsers"),
            Privilege::Capability(c) => write!(f, "capability:{}", c),
            Privilege::HostPath {
                requested,
                canonical,
                writable,
            } => {
                write!(f, "hostPath:{}", requested)?;
                if Path::new(requested) != canonical {
                    write!(f, " (resolves to {})", canonical.display())?;
                }
                write!(f, " {}", if *writable { "read-write" } else { "read-only" })
            }
            Privilege::Sysctl(s) => write!(f, "sysctl:{}", s),
            Privilege::Seccomp(t) => write!(f, "seccompProfile:{}", t),
            Privilege::AppArmor(t) => write!(f, "appArmorProfile:{}", t),
            Privilege::SELinuxOptions => write!(f, "seLinuxOptions"),
            Privilege::UnmaskedProcMount => write!(f, "procMount:Unmasked"),
        }
    }
}

#[derive(Debug, Default)]
pub struct Classification {
    pub needed: Vec<Privilege>,
    /// Things no grant can allow.
    pub violations: Vec<String>,
}

/// Annotation key prefixes podman, crun or OCI hooks interpret. Each can change the
/// container's userns, seccomp, AppArmor, SELinux, mounts, runtime or write host files,
/// which would bypass the field checks. `io.podman.annotations.` is required by the
/// workload-admission spec; the others are the legacy Kubernetes security annotations
/// podman still honours, and runtime/hook namespaces.
const DENIED_ANNOTATION_PREFIXES: &[&str] = &[
    "io.podman.annotations.",
    "seccomp.security.alpha.kubernetes.io/",
    "container.seccomp.security.alpha.kubernetes.io/",
    "container.apparmor.security.beta.kubernetes.io/",
    "bind-mount-options",
    "io.kubernetes.cri-o.",
    "io.containers.",
    "run.oci.",
    "org.systemd.property.",
];

pub fn classify(pod: &Pod) -> Classification {
    let mut c = Classification::default();

    for key in pod
        .metadata
        .annotations
        .iter()
        .flat_map(|a| a.keys())
        .filter(|k| DENIED_ANNOTATION_PREFIXES.iter().any(|p| k.starts_with(p)))
    {
        c.violations
            .push(format!("annotation {:?} is not allowed", key));
    }

    let Some(spec) = pod.spec.as_ref() else {
        return c;
    };

    if spec.host_network == Some(true) {
        c.needed.push(Privilege::HostNetwork);
    }
    if spec.host_pid == Some(true) {
        c.needed.push(Privilege::HostPID);
    }
    if spec.host_ipc == Some(true) {
        c.needed.push(Privilege::HostIPC);
    }
    if spec.host_users == Some(true) {
        c.needed.push(Privilege::HostUsers);
    }

    if let Some(sc) = spec.security_context.as_ref() {
        for s in sc.sysctls.iter().flatten() {
            c.needed.push(Privilege::Sysctl(s.name.clone()));
        }
        profiles(
            &mut c,
            "spec.securityContext",
            sc.seccomp_profile.as_ref(),
            sc.app_armor_profile.as_ref(),
            sc.se_linux_options.as_ref(),
        );
    }

    let containers = spec
        .containers
        .iter()
        .enumerate()
        .map(|(i, ctr)| (format!("spec.containers[{}]", i), ctr))
        .chain(
            spec.init_containers
                .iter()
                .flatten()
                .enumerate()
                .map(|(i, ctr)| (format!("spec.initContainers[{}]", i), ctr)),
        )
        .collect::<Vec<_>>();

    for (at, ctr) in &containers {
        container(&mut c, at, ctr);
    }

    volumes(
        &mut c,
        spec.volumes.as_deref().unwrap_or_default(),
        &containers,
    );

    c.needed.sort();
    c.needed.dedup();
    c
}

fn profiles(
    c: &mut Classification,
    at: &str,
    seccomp: Option<&SeccompProfile>,
    apparmor: Option<&AppArmorProfile>,
    selinux: Option<&SELinuxOptions>,
) {
    // Localhost loads an arbitrary profile from the node, which can be as permissive as
    // Unconfined, so it needs the same grant.
    if let Some(p) = seccomp {
        match p.type_.as_str() {
            "RuntimeDefault" => {}
            "Unconfined" | "Localhost" => c.needed.push(Privilege::Seccomp(p.type_.clone())),
            other => c.violations.push(format!(
                "{}.seccompProfile.type {:?} is not allowed",
                at, other
            )),
        }
    }
    if let Some(p) = apparmor {
        match p.type_.as_str() {
            "RuntimeDefault" => {}
            "Unconfined" | "Localhost" => c.needed.push(Privilege::AppArmor(p.type_.clone())),
            other => c.violations.push(format!(
                "{}.appArmorProfile.type {:?} is not allowed",
                at, other
            )),
        }
    }
    // Any SELinux override can select an unconfined type (eg spc_t) or another pod's
    // MCS level.
    if let Some(o) = selinux
        && (o.user.is_some() || o.role.is_some() || o.type_.is_some() || o.level.is_some())
    {
        c.needed.push(Privilege::SELinuxOptions);
    }
}

fn container(c: &mut Classification, at: &str, ctr: &Container) {
    let at = format!("{}.securityContext", at);
    let Some(sc) = ctr.security_context.as_ref() else {
        return;
    };
    if sc.privileged == Some(true) {
        c.needed.push(Privilege::Privileged);
    }
    for cap in sc
        .capabilities
        .iter()
        .flat_map(|caps| caps.add.iter().flatten())
    {
        c.needed
            .push(Privilege::Capability(normalize_capability(cap)));
    }
    match sc.proc_mount.as_deref() {
        None | Some("Default") => {}
        Some("Unmasked") => c.needed.push(Privilege::UnmaskedProcMount),
        Some(other) => c
            .violations
            .push(format!("{}.procMount {:?} is not allowed", at, other)),
    }
    // allowPrivilegeEscalation is allowed either way: `true` is podman's default, and it
    // only escalates within the container's user namespace. runAsUser/runAsGroup only
    // map to host IDs under userns=host, which needs a host-identity grant.
    profiles(
        c,
        &at,
        sc.seccomp_profile.as_ref(),
        sc.app_armor_profile.as_ref(),
        sc.se_linux_options.as_ref(),
    );
}

/// A relative path inside a volume. Rejects absolute paths and `..`, so it can't escape.
fn valid_sub_path(p: &str) -> bool {
    !p.starts_with('/')
        && Path::new(p)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

fn volumes(c: &mut Classification, volumes: &[Volume], containers: &[(String, &Container)]) {
    // hostPath volumes by name: (path, creates on the host)
    let mut host_paths = BTreeMap::new();
    for (i, v) in volumes.iter().enumerate() {
        let Some(hp) = v.host_path.as_ref() else {
            continue;
        };
        if !hp.path.starts_with('/') {
            c.violations.push(format!(
                "spec.volumes[{}].hostPath.path {:?} must be absolute",
                i, hp.path
            ));
            continue;
        }
        let creates = matches!(
            hp.type_.as_deref(),
            Some("DirectoryOrCreate") | Some("FileOrCreate")
        );
        host_paths.insert(v.name.clone(), (hp.path.clone(), creates));
    }

    let mut mounted = BTreeMap::new();
    for (at, ctr) in containers {
        for (i, m) in ctr.volume_mounts.iter().flatten().enumerate() {
            let sub = m.sub_path.as_deref().unwrap_or_default();
            if !sub.is_empty() && !valid_sub_path(sub) {
                c.violations.push(format!(
                    "{}.volumeMounts[{}].subPath {:?} must be a relative path without '..'",
                    at, i, sub
                ));
                continue;
            }
            let Some((path, creates)) = host_paths.get(&m.name) else {
                continue;
            };
            mounted.insert(m.name.clone(), ());
            let requested = if sub.is_empty() {
                path.clone()
            } else {
                format!("{}/{}", path.trim_end_matches('/'), sub)
            };
            let writable = *creates || m.read_only != Some(true);
            host_path(c, requested, writable);
        }
    }

    // declared but unmounted hostPaths are still requests (and *OrCreate writes the host)
    for (name, (path, creates)) in &host_paths {
        if !mounted.contains_key(name) {
            host_path(c, path.clone(), *creates);
        }
    }
}

fn host_path(c: &mut Classification, requested: String, writable: bool) {
    match canonicalize(Path::new(&requested)) {
        Ok(canonical) => c.needed.push(Privilege::HostPath {
            requested,
            canonical,
            writable,
        }),
        Err(e) => c.violations.push(format!(
            "hostPath {:?} could not be resolved: {}",
            requested, e
        )),
    }
}

/// Canonicalises an absolute path. The existing part is resolved by the filesystem
/// (symlinks and `..`); any missing tail is resolved lexically, which is safe because a
/// component that doesn't exist can't be a symlink. Used for both requested paths and
/// grant prefixes, so both sides resolve the same way.
pub fn canonicalize(p: &Path) -> io::Result<PathBuf> {
    if !p.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must be absolute",
        ));
    }
    match std::fs::canonicalize(p) {
        Ok(c) => return Ok(c),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut components = p.components();
    let last = components.next_back();
    let parent = components.as_path();
    match last {
        None | Some(Component::RootDir) => Ok(PathBuf::from("/")),
        Some(Component::CurDir) => canonicalize(parent),
        Some(Component::ParentDir) => {
            let parent = canonicalize(parent)?;
            Ok(parent.parent().map(Path::to_path_buf).unwrap_or(parent))
        }
        Some(Component::Normal(name)) => Ok(canonicalize(parent)?.join(name)),
        Some(Component::Prefix(_)) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsupported path prefix",
        )),
    }
}
