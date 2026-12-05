//! Persistent volumes: the pinned subuid region, PVC records, UID bases and volume
//! names (openspec change `add-local-storage-class`).
//!
//! A PVC record is a `PersistentVolumeClaim` stored on every node. Skate keeps its own
//! fields on it:
//! - `spec.storageClassName`: the resolved class (never empty on a record),
//! - `spec.resources.requests.storage`: the requested size (informational),
//! - annotation [`HOME_NODE_ANNOTATION`]: the node holding its volumes, unset until first use,
//! - annotation [`UID_BASE_ANNOTATION`]: the first host UID/GID of its pinned 1024-ID block,
//! - annotation [`UID_OWNER_ANNOTATION`]: the claim that allocated that block,
//! - label [`IMPLICIT_LABEL`]: `"true"` when skate created it for a bare `claimName`.

use anyhow::anyhow;
use k8s_openapi::api::core::v1::{PersistentVolumeClaim, PodSpec};
use k8s_openapi::api::storage::v1::StorageClass;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// IDs per volume. The same size podman's `--userns=auto` gives a pod by default.
pub const UID_BLOCK: u64 = 1024;
/// The `/etc/subuid` and `/etc/subgid` name that reserves the pinned region.
pub const PINNED_REGION_USER: &str = "skate-pinned";
/// The lowest base skate picks for a cluster's pinned region. Well above the ranges
/// distros and podman's own setup hand out from 100000, and above skate's `containers`
/// range on a fresh node.
pub const DEFAULT_PINNED_BASE: u64 = 100_000 * UID_BLOCK;
/// Room for 1024 volumes.
pub const PINNED_REGION_SIZE: u64 = 1024 * UID_BLOCK;

/// The built-in class.
pub const SKATE_LOCAL_CLASS: &str = "skate-local";
/// The built-in movable class, and the provisioner of StorageClasses based on it
/// (openspec change `add-movable-storage-class`).
pub const SKATE_MOVABLE_CLASS: &str = "skate-movable";
pub const MOVABLE_PROVISIONER: &str = SKATE_MOVABLE_CLASS;
/// How much more a node must score than a PVC's home node before a pod moves there.
/// Node scores add up to 300: `LeastPods` and `NodeResourcesFit` (up to 100 each, ranked
/// min-max across the feasible nodes, so a single extra pod can swing both by their full
/// 100) plus `VolumeLocality` (100 at home, less elsewhere). At 200, pod-count noise never
/// moves a volume, and a pod moves by default only when its home node can't take it; a
/// class can lower the margin to rebalance.
pub const DEFAULT_MOVE_MARGIN: u64 = 200;
/// Annotation on a PVC record: the rate in bytes per second of the last move between
/// two nodes, as a JSON object keyed by `<source>><target>`.
pub const MOVE_RATES_ANNOTATION: &str = "skate.io/move-rates";
/// Annotation on a PVC record: the node a move in progress is copying the volume to.
/// The target's gateway imports a volume only for a PVC naming it here.
pub const MOVE_TARGET_ANNOTATION: &str = "skate.io/move-target";
/// Annotation on a PVC record: the stale copies a move left behind, as a JSON object
/// mapping node name to the RFC 3339 time it became stale.
pub const STALE_COPIES_ANNOTATION: &str = "skate.io/stale-copies";
pub const DEFAULT_CLASS_ANNOTATION: &str = "storageclass.kubernetes.io/is-default-class";
pub const HOME_NODE_ANNOTATION: &str = "skate.io/home-node";
/// Annotation on a PVC record, and label on pods mounting the PVC and on its podman volumes.
pub const UID_BASE_ANNOTATION: &str = "skate.io/uid-base";
pub const UID_BASE_LABEL: &str = UID_BASE_ANNOTATION;
/// Annotation on a PVC record: `<namespace>/<name>` of the claim that allocated its UID
/// block. PVCs a pod mounts together share the block and its owner, so nodes can tell
/// that apart from two applies racing for the same free block.
pub const UID_OWNER_ANNOTATION: &str = "skate.io/uid-owner";
pub const IMPLICIT_LABEL: &str = "skate.io/implicit";
/// Label on a podman volume: the name of the PVC it backs.
pub const CLAIM_LABEL: &str = "skate.io/claim";

/// The cluster-wide subuid/subgid region that UID bases are allocated from (design D2).
#[derive(Serialize, Deserialize, Hash, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PinnedRegion {
    pub base: u64,
    pub size: u64,
}

impl PinnedRegion {
    pub fn end(&self) -> u64 {
        self.base.saturating_add(self.size)
    }

    /// Whether `[start, start + count)` overlaps the region.
    pub fn overlaps(&self, start: u64, count: u64) -> bool {
        start < self.end() && self.base < start.saturating_add(count)
    }

    /// Whether `base` starts a whole block inside the region.
    pub fn holds_block(&self, base: u64) -> bool {
        base >= self.base
            && (base - self.base).is_multiple_of(UID_BLOCK)
            && base.saturating_add(UID_BLOCK) <= self.end()
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.size < UID_BLOCK || !self.size.is_multiple_of(UID_BLOCK) {
            return Err(anyhow!(
                "pinned ID region size {} must be a positive multiple of {}",
                self.size,
                UID_BLOCK
            ));
        }
        if self.base == 0 || self.end() > u32::MAX as u64 {
            return Err(anyhow!(
                "pinned ID region {}:{} must lie within 1..{}",
                self.base,
                self.size,
                u32::MAX
            ));
        }
        Ok(())
    }

    /// The `/etc/subuid` line that reserves the region.
    pub fn entry(&self) -> String {
        format!("{}:{}:{}", PINNED_REGION_USER, self.base, self.size)
    }
}

/// One `name:start:count` line of `/etc/subuid` or `/etc/subgid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubIdEntry {
    pub name: String,
    pub start: u64,
    pub count: u64,
}

impl std::fmt::Display for SubIdEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}:{}", self.name, self.start, self.count)
    }
}

/// The entries of an `/etc/subuid` or `/etc/subgid` file. Blank lines, comments and
/// malformed lines are skipped.
pub fn parse_subid(contents: &str) -> Vec<SubIdEntry> {
    contents
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let mut f = l.split(':');
            let (name, start, count) = (f.next()?, f.next()?, f.next()?);
            Some(SubIdEntry {
                name: name.to_string(),
                start: start.parse().ok()?,
                count: count.parse().ok()?,
            })
        })
        .collect()
}

/// Chooses the cluster's pinned region from the `/etc/subuid` and `/etc/subgid`
/// contents of its nodes: the first [`UID_BLOCK`]-aligned base at or above
/// [`DEFAULT_PINNED_BASE`] that starts above every existing entry.
pub fn choose_pinned_region(files: &[&str]) -> PinnedRegion {
    let highest_end = files
        .iter()
        .flat_map(|f| parse_subid(f))
        // a region chosen earlier (eg config lost) doesn't push the next one up
        .filter(|e| e.name != PINNED_REGION_USER)
        .map(|e| e.start.saturating_add(e.count))
        .max()
        .unwrap_or(0);
    let base = highest_end.max(DEFAULT_PINNED_BASE).div_ceil(UID_BLOCK) * UID_BLOCK;
    PinnedRegion {
        base,
        size: PINNED_REGION_SIZE,
    }
}

/// The line to append to an `/etc/subuid` or `/etc/subgid` file (`existing`) to reserve
/// `region`, `Ok(None)` if it's already there, or an error naming the first entry that
/// overlaps it.
pub fn pinned_region_entry(
    existing: &str,
    region: &PinnedRegion,
) -> Result<Option<String>, String> {
    let entries = parse_subid(existing);
    if entries
        .iter()
        .any(|e| e.name == PINNED_REGION_USER && e.start == region.base && e.count == region.size)
    {
        return Ok(None);
    }
    if let Some(e) = entries
        .iter()
        .find(|e| e.name == PINNED_REGION_USER || region.overlaps(e.start, e.count))
    {
        return Err(format!(
            "existing entry {} overlaps skate's pinned ID region {}",
            e,
            region.entry()
        ));
    }
    Ok(Some(region.entry()))
}

/// The pinned region a node reserved, read from its `/etc/subuid`.
pub fn pinned_region_from_subid(contents: &str) -> Option<PinnedRegion> {
    parse_subid(contents)
        .into_iter()
        .find(|e| e.name == PINNED_REGION_USER)
        .map(|e| PinnedRegion {
            base: e.start,
            size: e.count,
        })
}

/// The lowest block in `region` that no base in `used` occupies (design D1).
pub fn allocate_uid_base(
    region: &PinnedRegion,
    used: impl IntoIterator<Item = u64>,
) -> Result<u64, String> {
    let used: BTreeSet<u64> = used.into_iter().collect();
    let mut base = region.base;
    while base.saturating_add(UID_BLOCK) <= region.end() {
        if !used.contains(&base) {
            return Ok(base);
        }
        base += UID_BLOCK;
    }
    Err(format!(
        "no free UID block left in the pinned ID region {}: {} PVCs use all of it",
        region.entry(),
        used.len()
    ))
}

/// The podman volume backing claim `claim` of namespace `ns`, or one replica's volume
/// of it (design D5). `_` separates the parts because neither namespace nor PVC names
/// may contain it, so no two (namespace, claim, ordinal) share a volume name.
pub fn volume_name(ns: &str, claim: &str, ordinal: Option<u32>) -> String {
    match ordinal {
        Some(i) => format!("skate-{}_{}_{}", ns, claim, i),
        None => format!("skate-{}_{}", ns, claim),
    }
}

/// `(namespace, claim, ordinal)` of a name made by [`volume_name`].
pub fn parse_volume_name(name: &str) -> Option<(String, String, Option<u32>)> {
    let rest = name.strip_prefix("skate-")?;
    let mut parts = rest.split('_');
    let ns = parts.next()?;
    let claim = parts.next()?;
    let ordinal = match parts.next() {
        Some(o) => Some(o.parse().ok()?),
        None => None,
    };
    if parts.next().is_some() || ns.is_empty() || claim.is_empty() {
        return None;
    }
    Some((ns.to_string(), claim.to_string(), ordinal))
}

/// The `--userns` argument for a pod whose volumes are owned by the block at `base`.
pub fn pinned_userns_arg(base: u64) -> String {
    format!(
        "--userns=auto:uidmapping=0:{b}:{n},gidmapping=0:{b}:{n}",
        b = base,
        n = UID_BLOCK
    )
}

/// The claim names a pod spec mounts.
pub fn claim_names(spec: &PodSpec) -> Vec<String> {
    spec.volumes
        .iter()
        .flatten()
        .filter_map(|v| v.persistent_volume_claim.as_ref())
        .map(|c| c.claim_name.clone())
        .collect()
}

fn annotation<'a>(pvc: &'a PersistentVolumeClaim, key: &str) -> Option<&'a str> {
    pvc.metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(key))
        .map(String::as_str)
        .filter(|v| !v.is_empty())
}

pub fn pvc_home_node(pvc: &PersistentVolumeClaim) -> Option<&str> {
    annotation(pvc, HOME_NODE_ANNOTATION)
}

pub fn pvc_uid_base(pvc: &PersistentVolumeClaim) -> Option<u64> {
    annotation(pvc, UID_BASE_ANNOTATION).and_then(|v| v.parse().ok())
}

pub fn pvc_uid_owner(pvc: &PersistentVolumeClaim) -> Option<&str> {
    annotation(pvc, UID_OWNER_ANNOTATION)
}

/// `<namespace>/<name>` of a PVC.
pub fn claim_key(pvc: &PersistentVolumeClaim) -> String {
    format!(
        "{}/{}",
        pvc.metadata.namespace.as_deref().unwrap_or("default"),
        pvc.metadata.name.as_deref().unwrap_or_default()
    )
}

/// Another PVC among `others` that holds `pvc`'s UID base for a different owner, i.e.
/// one whose volumes would share host UIDs with `pvc`'s by accident. Records without an
/// owner are older than the annotation and are never counted as a clash. Nor is an
/// unused PVC (no home node) when `pvc` has volumes: that is the losing apply's record,
/// which takes a fresh block when applied again.
pub fn uid_base_clash<'a>(
    pvc: &PersistentVolumeClaim,
    others: impl IntoIterator<Item = &'a PersistentVolumeClaim>,
) -> Option<&'a PersistentVolumeClaim> {
    let (base, owner) = (pvc_uid_base(pvc)?, pvc_uid_owner(pvc)?);
    let me = claim_key(pvc);
    let in_use = pvc_home_node(pvc).is_some();
    others.into_iter().find(|o| {
        claim_key(o) != me
            && pvc_uid_base(o) == Some(base)
            && pvc_uid_owner(o).is_some_and(|other| other != owner)
            && !(in_use && pvc_home_node(o).is_none())
    })
}

pub fn pvc_class(pvc: &PersistentVolumeClaim) -> Option<&str> {
    pvc.spec
        .as_ref()
        .and_then(|s| s.storage_class_name.as_deref())
        .filter(|c| !c.is_empty())
}

pub fn pvc_size(pvc: &PersistentVolumeClaim) -> Option<String> {
    pvc.spec
        .as_ref()
        .and_then(|s| s.resources.as_ref())
        .and_then(|r| r.requests.as_ref())
        .and_then(|r| r.get("storage"))
        .map(|q| q.0.clone())
}

/// The PVC's requested size in bytes, if it has one that parses.
pub fn pvc_size_bytes(pvc: &PersistentVolumeClaim) -> Option<u64> {
    let q = k8s_openapi::apimachinery::pkg::api::resource::Quantity(pvc_size(pvc)?);
    crate::spec::pod_helpers::parse_memory_quantity(&q).ok()
}

pub fn pvc_move_target(pvc: &PersistentVolumeClaim) -> Option<&str> {
    annotation(pvc, MOVE_TARGET_ANNOTATION)
}

fn rate_key(source: &str, target: &str) -> String {
    format!("{}>{}", source, target)
}

/// Measured move rates in bytes per second, keyed by `<source>><target>`.
pub fn pvc_move_rates(pvc: &PersistentVolumeClaim) -> BTreeMap<String, u64> {
    annotation(pvc, MOVE_RATES_ANNOTATION)
        .and_then(|v| serde_json::from_str(v).ok())
        .unwrap_or_default()
}

/// The rate of the last move from `source` to `target`, if one was measured.
pub fn pvc_move_rate(pvc: &PersistentVolumeClaim, source: &str, target: &str) -> Option<u64> {
    pvc_move_rates(pvc)
        .get(&rate_key(source, target))
        .copied()
        .filter(|r| *r > 0)
}

/// Records a measured move rate on the PVC record (design D1).
pub fn set_move_rate(pvc: &mut PersistentVolumeClaim, source: &str, target: &str, rate: u64) {
    let mut rates = pvc_move_rates(pvc);
    rates.insert(rate_key(source, target), rate);
    set_annotation(
        pvc,
        MOVE_RATES_ANNOTATION,
        serde_json::to_string(&rates).unwrap_or_default(),
    );
}

/// Stale copies of the PVC's volumes: node name to the RFC 3339 time it became stale.
pub fn pvc_stale_copies(pvc: &PersistentVolumeClaim) -> BTreeMap<String, String> {
    annotation(pvc, STALE_COPIES_ANNOTATION)
        .and_then(|v| serde_json::from_str(v).ok())
        .unwrap_or_default()
}

/// Stale copies as `node (age)` for display, eg `slop (3d)`.
pub fn describe_stale_copies(pvc: &PersistentVolumeClaim) -> Vec<String> {
    describe_stale_copy_map(&pvc_stale_copies(pvc))
}

/// `copies` (node name to the RFC 3339 time it went stale) as `node (age)` for display.
pub fn describe_stale_copy_map(copies: &BTreeMap<String, String>) -> Vec<String> {
    copies
        .clone()
        .into_iter()
        .map(
            |(node, since)| match chrono::DateTime::parse_from_rfc3339(&since) {
                Ok(t) => format!(
                    "{} ({})",
                    node,
                    crate::util::age(t.with_timezone(&chrono::Local))
                ),
                Err(_) => node,
            },
        )
        .collect()
}

pub fn set_stale_copies(pvc: &mut PersistentVolumeClaim, copies: &BTreeMap<String, String>) {
    if copies.is_empty() {
        remove_annotation(pvc, STALE_COPIES_ANNOTATION);
    } else {
        set_annotation(
            pvc,
            STALE_COPIES_ANNOTATION,
            serde_json::to_string(copies).unwrap_or_default(),
        );
    }
}

pub fn remove_annotation(pvc: &mut PersistentVolumeClaim, key: &str) {
    if let Some(a) = pvc.metadata.annotations.as_mut() {
        a.remove(key);
    }
}

pub fn pvc_implicit(pvc: &PersistentVolumeClaim) -> bool {
    pvc.metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(IMPLICIT_LABEL))
        .is_some_and(|v| v == "true")
}

pub fn set_annotation(pvc: &mut PersistentVolumeClaim, key: &str, value: String) {
    pvc.metadata
        .annotations
        .get_or_insert_with(Default::default)
        .insert(key.to_string(), value);
}

/// The class a PVC uses (design D4): its `storageClassName`, else the StorageClass
/// annotated as default, else [`SKATE_LOCAL_CLASS`]. A named class must exist.
pub fn resolve_class(requested: Option<&str>, classes: &[StorageClass]) -> Result<String, String> {
    let name = |c: &StorageClass| c.metadata.name.clone().unwrap_or_default();
    match requested.filter(|r| !r.is_empty()) {
        Some(SKATE_LOCAL_CLASS) => Ok(SKATE_LOCAL_CLASS.to_string()),
        Some(SKATE_MOVABLE_CLASS) => Ok(SKATE_MOVABLE_CLASS.to_string()),
        Some(r) => classes
            .iter()
            .find(|c| name(c) == r)
            .map(name)
            .ok_or_else(|| format!("StorageClass {:?} not found", r)),
        None => {
            let defaults: Vec<String> = classes
                .iter()
                .filter(|c| {
                    c.metadata
                        .annotations
                        .as_ref()
                        .and_then(|a| a.get(DEFAULT_CLASS_ANNOTATION))
                        .is_some_and(|v| v == "true")
                })
                .map(name)
                .collect();
            match defaults.as_slice() {
                [] => Ok(SKATE_LOCAL_CLASS.to_string()),
                [one] => Ok(one.clone()),
                many => Err(format!(
                    "more than one StorageClass is marked default: {}",
                    many.join(", ")
                )),
            }
        }
    }
}

/// How a class's volumes are compressed in transit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    Zstd,
    None,
}

impl std::fmt::Display for Compression {
    /// The protocol name: `zstd` or `none`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Compression::Zstd => "zstd",
            Compression::None => "none",
        })
    }
}

/// The parameters of a `skate-movable` class (openspec change `add-movable-storage-class`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MoveParams {
    pub move_margin: u64,
    pub compression: Compression,
    pub allow_move: bool,
}

impl Default for MoveParams {
    fn default() -> Self {
        MoveParams {
            move_margin: DEFAULT_MOVE_MARGIN,
            compression: Compression::Zstd,
            allow_move: true,
        }
    }
}

impl MoveParams {
    /// Parameters from a StorageClass with `provisioner: skate-movable`; unset ones keep
    /// their defaults.
    pub fn from_class(class: &StorageClass) -> Result<MoveParams, String> {
        let name = class.metadata.name.as_deref().unwrap_or_default();
        let mut params = MoveParams::default();
        let bad = |key: &str, value: &str, want: &str| {
            format!(
                "StorageClass {}: parameter {} is {:?}, expected {}",
                name, key, value, want
            )
        };
        for (key, value) in class.parameters.iter().flatten() {
            match key.as_str() {
                "moveMargin" => {
                    params.move_margin = value
                        .trim()
                        .parse()
                        .map_err(|_| bad(key, value, "a whole number of points"))?
                }
                "compression" => {
                    params.compression = match value.trim() {
                        "zstd" => Compression::Zstd,
                        "none" => Compression::None,
                        _ => return Err(bad(key, value, "\"zstd\" or \"none\"")),
                    }
                }
                "allowMove" => {
                    params.allow_move = match value.trim() {
                        "true" => true,
                        "false" => false,
                        _ => return Err(bad(key, value, "\"true\" or \"false\"")),
                    }
                }
                _ => {
                    return Err(format!(
                        "StorageClass {}: unknown parameter {:?} for provisioner {}",
                        name, key, MOVABLE_PROVISIONER
                    ));
                }
            }
        }
        Ok(params)
    }
}

/// The move parameters of class `class_name`: `Some` for `skate-movable` and classes
/// with its provisioner, `None` for classes whose volumes stay put (`skate-local`).
/// A class that doesn't allow moves is `Some` with `allow_move: false`.
pub fn class_move_params(
    class_name: &str,
    classes: &[StorageClass],
) -> Result<Option<MoveParams>, String> {
    if class_name == SKATE_MOVABLE_CLASS {
        return Ok(Some(MoveParams::default()));
    }
    match classes
        .iter()
        .find(|c| c.metadata.name.as_deref() == Some(class_name))
    {
        Some(c) if c.provisioner == MOVABLE_PROVISIONER => MoveParams::from_class(c).map(Some),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
    use std::collections::BTreeMap;

    // what the spike found on the home cluster's nodes (design.md Context)
    const SLOP: &str = "doby:100000:65536\ncontainers:165536:1000000\n";
    const SLIM: &str = "containers:165536:1000000\n";
    const FLIM: &str = "# fedora\ndoby:524288:65536\ncontainers:655360:1000000\n";

    #[test]
    fn region_is_chosen_above_the_default_floor() {
        let r = choose_pinned_region(&[SLOP, SLIM, FLIM]);
        assert_eq!(
            r,
            PinnedRegion {
                base: DEFAULT_PINNED_BASE,
                size: PINNED_REGION_SIZE
            }
        );
        r.validate().unwrap();
        for f in [SLOP, SLIM, FLIM] {
            for e in parse_subid(f) {
                assert!(!r.overlaps(e.start, e.count), "{}", e);
            }
        }
    }

    #[test]
    fn region_is_chosen_above_every_entry_on_every_node() {
        let high = "other:150000000:70000\n";
        let r = choose_pinned_region(&[SLOP, high, FLIM, ""]);
        assert_eq!(r.base, (150_070_000u64).div_ceil(UID_BLOCK) * UID_BLOCK);
        assert!(r.base >= 150_070_000);
        assert!(!r.overlaps(150_000_000, 70_000));
        assert_eq!(r.base % UID_BLOCK, 0);
    }

    #[test]
    fn region_ignores_malformed_lines_and_an_earlier_pinned_entry() {
        let r = choose_pinned_region(&["garbage\nx:y:z\nskate-pinned:900000000:1048576\n"]);
        assert_eq!(r.base, DEFAULT_PINNED_BASE);
        assert_eq!(choose_pinned_region(&[]).base, DEFAULT_PINNED_BASE);
    }

    #[test]
    fn region_entry_appends_when_absent() {
        let r = choose_pinned_region(&[SLOP]);
        assert_eq!(
            pinned_region_entry(SLOP, &r),
            Ok(Some(format!("skate-pinned:{}:{}", r.base, r.size)))
        );
    }

    fn owned(ns: &str, name: &str, base: u64, owner: Option<&str>) -> PersistentVolumeClaim {
        let mut annotations = BTreeMap::from([(UID_BASE_ANNOTATION.to_string(), base.to_string())]);
        if let Some(o) = owner {
            annotations.insert(UID_OWNER_ANNOTATION.to_string(), o.to_string());
        }
        PersistentVolumeClaim {
            metadata: ObjectMeta {
                name: Some(name.into()),
                namespace: Some(ns.into()),
                annotations: Some(annotations),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn uid_base_clash_only_counts_another_owner() {
        let a = owned("web", "a", 102_400_000, Some("web/a"));
        // a sibling sharing the block, the PVC's own older record, another block, and a
        // record from before owners: none clash
        let fine = [
            owned("web", "b", 102_400_000, Some("web/a")),
            owned("web", "a", 102_400_000, Some("web/x")),
            owned("db", "c", 102_401_024, Some("db/c")),
            owned("db", "old", 102_400_000, None),
        ];
        assert!(uid_base_clash(&a, &fine).is_none());
        // two applies that took the same free block
        let raced = owned("db", "c", 102_400_000, Some("db/c"));
        assert_eq!(
            uid_base_clash(&a, [&raced]).map(claim_key).as_deref(),
            Some("db/c")
        );
        // a PVC without an owner is never refused
        assert!(uid_base_clash(&owned("web", "a", 102_400_000, None), [&raced]).is_none());
        // a PVC with volumes keeps its block over an unused one; two in use clash
        let mut used = a.clone();
        set_annotation(&mut used, HOME_NODE_ANNOTATION, "node-1".into());
        assert!(uid_base_clash(&used, [&raced]).is_none());
        let mut raced_used = raced.clone();
        set_annotation(&mut raced_used, HOME_NODE_ANNOTATION, "node-2".into());
        assert!(uid_base_clash(&used, [&raced_used]).is_some());
    }

    #[test]
    fn region_entry_is_unchanged_when_present() {
        let r = choose_pinned_region(&[SLOP]);
        let existing = format!("{SLOP}{}\n", r.entry());
        assert_eq!(pinned_region_entry(&existing, &r), Ok(None));
    }

    #[test]
    fn region_entry_refuses_overlaps() {
        let r = PinnedRegion {
            base: 2_000_000,
            size: PINNED_REGION_SIZE,
        };
        // another user's range inside the region
        let err = pinned_region_entry("backup:2500000:65536\n", &r).unwrap_err();
        assert!(err.contains("backup:2500000:65536"), "{err}");
        // a range ending just inside it
        let err = pinned_region_entry("containers:1500000:500001\n", &r).unwrap_err();
        assert!(err.contains("containers:1500000:500001"), "{err}");
        // a different pinned region
        let err = pinned_region_entry("skate-pinned:5000000:1048576\n", &r).unwrap_err();
        assert!(err.contains("skate-pinned:5000000"), "{err}");
        // adjacent ranges are fine
        assert!(
            pinned_region_entry("a:1000000:1000000\nb:3048576:10\n", &r)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn region_is_read_back_from_subuid() {
        let r = PinnedRegion {
            base: 2_000_000,
            size: 4096,
        };
        assert_eq!(
            pinned_region_from_subid(&format!("{SLOP}{}\n", r.entry())),
            Some(r)
        );
        assert_eq!(pinned_region_from_subid(SLOP), None);
    }

    #[test]
    fn holds_block_needs_an_aligned_whole_block_inside() {
        let r = PinnedRegion {
            base: 2_000_000,
            size: 4096,
        };
        assert!(r.holds_block(2_000_000));
        assert!(r.holds_block(2_003_072));
        assert!(!r.holds_block(2_004_096));
        assert!(!r.holds_block(2_000_001));
        assert!(!r.holds_block(0));
        assert!(!r.holds_block(1_998_976));
    }

    #[test]
    fn uid_base_is_the_lowest_free_block() {
        let r = PinnedRegion {
            base: 2_000_000,
            size: 4 * UID_BLOCK,
        };
        assert_eq!(allocate_uid_base(&r, []), Ok(2_000_000));
        // a gap left by a deleted PVC is reused
        assert_eq!(allocate_uid_base(&r, [2_000_000, 2_002_048]), Ok(2_001_024));
        // the same base reported by several nodes counts once
        assert_eq!(
            allocate_uid_base(&r, [2_000_000, 2_000_000, 2_001_024, 2_001_024]),
            Ok(2_002_048)
        );
        let full = [2_000_000, 2_001_024, 2_002_048, 2_003_072];
        let err = allocate_uid_base(&r, full).unwrap_err();
        assert!(err.contains("no free UID block"), "{err}");
    }

    #[test]
    fn volume_names_are_unambiguous() {
        assert_eq!(volume_name("web", "data", None), "skate-web_data");
        assert_eq!(volume_name("web", "data", Some(2)), "skate-web_data_2");
        // namespace a / claim b-c and namespace a-b / claim c differ
        assert_ne!(volume_name("a", "b-c", None), volume_name("a-b", "c", None));
        // claim data-0 and replica 0 of claim data differ
        assert_ne!(
            volume_name("a", "data-0", None),
            volume_name("a", "data", Some(0))
        );
        assert_eq!(
            parse_volume_name("skate-web_db.data_3"),
            Some(("web".into(), "db.data".into(), Some(3)))
        );
        assert_eq!(
            parse_volume_name("skate-web_data"),
            Some(("web".into(), "data".into(), None))
        );
        assert_eq!(parse_volume_name("data"), None);
        assert_eq!(parse_volume_name("skate-web_data_x"), None);
    }

    #[test]
    fn pinned_userns_arg_maps_one_block() {
        assert_eq!(
            pinned_userns_arg(2_000_000),
            "--userns=auto:uidmapping=0:2000000:1024,gidmapping=0:2000000:1024"
        );
    }

    fn class(name: &str, default: Option<&str>) -> StorageClass {
        StorageClass {
            metadata: ObjectMeta {
                name: Some(name.into()),
                annotations: default
                    .map(|d| BTreeMap::from([(DEFAULT_CLASS_ANNOTATION.into(), d.into())])),
                ..Default::default()
            },
            provisioner: "skate.io/local".into(),
            ..Default::default()
        }
    }

    #[test]
    fn class_is_the_requested_one() {
        let classes = [class("fast", Some("true")), class("slow", None)];
        assert_eq!(resolve_class(Some("slow"), &classes), Ok("slow".into()));
        assert_eq!(
            resolve_class(Some(SKATE_LOCAL_CLASS), &classes),
            Ok(SKATE_LOCAL_CLASS.into())
        );
        assert!(resolve_class(Some("missing"), &classes).is_err());
    }

    #[test]
    fn class_defaults_to_the_annotated_class() {
        let classes = [class("slow", Some("false")), class("fast", Some("true"))];
        assert_eq!(resolve_class(None, &classes), Ok("fast".into()));
        assert_eq!(resolve_class(Some(""), &classes), Ok("fast".into()));
        let two = [class("a", Some("true")), class("b", Some("true"))];
        assert!(resolve_class(None, &two).is_err());
    }

    #[test]
    fn class_defaults_to_skate_local() {
        assert_eq!(resolve_class(None, &[]), Ok(SKATE_LOCAL_CLASS.into()));
        assert_eq!(
            resolve_class(None, &[class("slow", None)]),
            Ok(SKATE_LOCAL_CLASS.into())
        );
    }

    fn movable(name: &str, params: &[(&str, &str)]) -> StorageClass {
        StorageClass {
            metadata: ObjectMeta {
                name: Some(name.into()),
                ..Default::default()
            },
            provisioner: MOVABLE_PROVISIONER.into(),
            parameters: Some(
                params
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ),
            ..Default::default()
        }
    }

    #[test]
    fn skate_movable_is_built_in_with_defaults() {
        assert_eq!(
            resolve_class(Some(SKATE_MOVABLE_CLASS), &[]),
            Ok(SKATE_MOVABLE_CLASS.into())
        );
        assert_eq!(
            class_move_params(SKATE_MOVABLE_CLASS, &[]),
            Ok(Some(MoveParams {
                move_margin: DEFAULT_MOVE_MARGIN,
                compression: Compression::Zstd,
                allow_move: true,
            }))
        );
        // skate-local and classes of other provisioners never move
        assert_eq!(class_move_params(SKATE_LOCAL_CLASS, &[]), Ok(None));
        assert_eq!(class_move_params("slow", &[class("slow", None)]), Ok(None));
    }

    #[test]
    fn movable_class_parameters_override_the_defaults() {
        let classes = [
            movable(
                "eager",
                &[
                    ("moveMargin", "10"),
                    ("compression", "none"),
                    ("allowMove", "false"),
                ],
            ),
            movable("partial", &[("moveMargin", "250")]),
        ];
        assert_eq!(
            class_move_params("eager", &classes),
            Ok(Some(MoveParams {
                move_margin: 10,
                compression: Compression::None,
                allow_move: false,
            }))
        );
        assert_eq!(
            class_move_params("partial", &classes),
            Ok(Some(MoveParams {
                move_margin: 250,
                ..MoveParams::default()
            }))
        );
    }

    #[test]
    fn movable_class_rejects_bad_parameters() {
        for (k, v) in [
            ("moveMargin", "-1"),
            ("moveMargin", "lots"),
            ("compression", "gzip"),
            ("allowMove", "yes"),
            ("speed", "fast"),
        ] {
            let err = MoveParams::from_class(&movable("c", &[(k, v)])).unwrap_err();
            assert!(err.contains(k), "{err}");
        }
    }

    #[test]
    fn move_rates_and_stale_copies_round_trip_on_the_record() {
        let mut pvc = PersistentVolumeClaim::default();
        assert_eq!(pvc_move_rate(&pvc, "slop", "slim"), None);
        set_move_rate(&mut pvc, "slop", "slim", 2_500_000);
        set_move_rate(&mut pvc, "slim", "flim", 100_000_000);
        set_move_rate(&mut pvc, "slop", "slim", 3_000_000);
        assert_eq!(pvc_move_rate(&pvc, "slop", "slim"), Some(3_000_000));
        // direction matters
        assert_eq!(pvc_move_rate(&pvc, "slim", "slop"), None);
        assert_eq!(pvc_move_rate(&pvc, "slim", "flim"), Some(100_000_000));

        let copies = BTreeMap::from([("slop".to_string(), "2026-12-01T10:00:00Z".to_string())]);
        set_stale_copies(&mut pvc, &copies);
        assert_eq!(pvc_stale_copies(&pvc), copies);
        set_stale_copies(&mut pvc, &BTreeMap::new());
        assert!(
            !pvc.metadata
                .annotations
                .unwrap()
                .contains_key(STALE_COPIES_ANNOTATION)
        );
    }

    #[test]
    fn pvc_size_is_read_in_bytes() {
        let mut pvc = PersistentVolumeClaim::default();
        assert_eq!(pvc_size_bytes(&pvc), None);
        pvc.spec = Some(k8s_openapi::api::core::v1::PersistentVolumeClaimSpec {
            resources: Some(k8s_openapi::api::core::v1::VolumeResourceRequirements {
                requests: Some(BTreeMap::from([(
                    "storage".to_string(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("2Gi".into()),
                )])),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert_eq!(pvc_size_bytes(&pvc), Some(2 * 1024 * 1024 * 1024));
    }
}
