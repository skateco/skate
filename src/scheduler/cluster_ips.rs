//! Cluster IPs of Services (openspec change `cluster-wide-service-ip`).
//!
//! The scheduler gives the IP from the Service records of every node, so that a Service
//! has the same IP on every node (design D1).

use crate::skatelet::database::resource::ResourceType;
use crate::state::state::ClusterState;
use crate::util::{NamespacedName, metadata_name};
use anyhow::anyhow;
use chrono::{DateTime, Local};
use itertools::Itertools;
use k8s_openapi::api::core::v1::Service;
use std::net::Ipv4Addr;
use std::str::FromStr;

pub use crate::controllers::service::SERVICE_VIP_CIDR as SERVICE_IP_CIDR;
const NETWORK: Ipv4Addr = Ipv4Addr::new(10, 30, 0, 0);
const PREFIX: u32 = 16;
/// 10.30.0.1 is the virtual server in the root keepalived conf that makes it start.
const FIRST: u32 = u32::from_be_bytes([10, 30, 0, 2]);
const LAST: u32 = u32::from_be_bytes([10, 30, 255, 254]);

/// Whether `ip` is in the service range and is not reserved.
pub fn usable(ip: Ipv4Addr) -> bool {
    (FIRST..=LAST).contains(&u32::from(ip))
}

/// Whether `ip` is in the service range, reserved or not.
pub fn in_range(ip: Ipv4Addr) -> bool {
    u32::from(ip) >> (32 - PREFIX) == u32::from(NETWORK) >> (32 - PREFIX)
}

/// Parses a user-set cluster IP and rejects one skate can't give.
pub fn validate(ip: &str) -> Result<Ipv4Addr, String> {
    let parsed =
        Ipv4Addr::from_str(ip).map_err(|_| format!("clusterIP {ip} is not an IPv4 address"))?;
    if !in_range(parsed) {
        return Err(format!(
            "clusterIP {ip} is outside the service range {SERVICE_IP_CIDR}"
        ));
    }
    if !usable(parsed) {
        return Err(format!("clusterIP {ip} is reserved"));
    }
    Ok(parsed)
}

/// One Service record on one node.
#[derive(Debug, Clone)]
struct Copy {
    name: NamespacedName,
    node: String,
    ip: Ipv4Addr,
    created_at: DateTime<Local>,
    /// A tombstone covers the record: it is a deleted Service's leftover.
    tombstoned: bool,
}

/// Every Service record with an IP on every node. Unlike the catalogue, this keeps each
/// node's copy, so a copy with another IP still counts.
fn copies(state: &ClusterState) -> Vec<Copy> {
    let mut out = vec![];
    for node in &state.nodes {
        let Some(si) = node.system_info() else {
            continue;
        };
        for r in si
            .resources
            .iter()
            .filter(|r| r.resource_type == ResourceType::Service)
        {
            let Some(ip) = r
                .manifest
                .as_ref()
                .and_then(|m| bare(m)["spec"]["clusterIP"].as_str())
                .and_then(|ip| Ipv4Addr::from_str(ip).ok())
            else {
                continue;
            };
            let floor =
                state.tombstone_floor(&ResourceType::Service, &r.name.namespace, &r.name.name);
            out.push(Copy {
                name: r.name.clone(),
                node: node.node_name.clone(),
                ip,
                created_at: r.created_at,
                tombstoned: floor > 0 && r.generation <= floor,
            });
        }
    }
    out
}

/// A record's manifest without the YAML tag a planned record carries.
fn bare(v: &serde_yaml::Value) -> &serde_yaml::Value {
    match v {
        serde_yaml::Value::Tagged(t) => &t.value,
        v => v,
    }
}

/// The preferred IP of a Service: a stable hash of `namespace/name` over the range, so a
/// re-created Service usually gets its old IP back.
pub fn preferred(name: &NamespacedName) -> Ipv4Addr {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in format!("{}/{}", name.namespace, name.name).bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let size = (LAST - FIRST + 1) as u64;
    Ipv4Addr::from(FIRST + (h % size) as u32)
}

/// The age of a Service: the creation time of its oldest live copy, then its name.
fn age(copies: &[Copy], name: &NamespacedName) -> Option<(DateTime<Local>, String)> {
    copies
        .iter()
        .filter(|c| &c.name == name && !c.tombstoned)
        .map(|c| c.created_at)
        .min()
        .map(|t| (t, name.to_string()))
}

/// Gives `service` its cluster IP in `spec.clusterIP` (design D1):
/// 1. a valid user-set IP, which fails when another Service holds it and no copy of this
///    Service does;
/// 2. an IP a copy of this Service holds and no other Service holds;
/// 3. an IP a copy holds that this Service wins by the clash rule (design D4);
/// 4. the preferred IP;
/// 5. the lowest free IP.
pub fn assign(state: &ClusterState, service: &mut Service) -> Result<(), anyhow::Error> {
    let me = metadata_name(service);
    if let Some(spec) = service.spec.as_mut()
        && spec.cluster_ip.as_deref() == Some("None")
    {
        eprintln!(
            "WARNING: service {me}: headless services are not supported, giving it a cluster IP"
        );
        spec.cluster_ip = None;
    }
    let copies = copies(state);
    let (own, others): (Vec<&Copy>, Vec<&Copy>) = copies.iter().partition(|c| c.name == me);
    // an IP a copy of this Service already holds is carried over by a replan or a
    // re-applied record, not set by the user, so it never fails the apply
    let requested = service
        .spec
        .as_ref()
        .and_then(|s| s.cluster_ip.as_deref())
        .filter(|ip| !ip.is_empty())
        .filter(|ip| !own.iter().any(|c| c.ip.to_string() == *ip))
        .map(|ip| validate(ip).map_err(|e| anyhow!("service {me}: {e}")))
        .transpose()?;
    let holders =
        |ip: Ipv4Addr| -> Vec<&Copy> { others.iter().copied().filter(|c| c.ip == ip).collect() };

    let chosen = (|| {
        if let Some(req) = requested {
            let held = holders(req);
            if held.is_empty() {
                return Ok(req);
            }
            let mut by = held.iter().map(|c| c.name.to_string()).sorted().dedup();
            return Err(anyhow!(
                "service {me}: clusterIP {req} is already used by service {}",
                by.join(", ")
            ));
        }
        let carried = service
            .spec
            .as_ref()
            .and_then(|s| s.cluster_ip.as_deref())
            .and_then(|ip| Ipv4Addr::from_str(ip).ok());

        let candidates: Vec<Ipv4Addr> = own
            .iter()
            .map(|c| c.ip)
            .filter(|ip| usable(*ip))
            .counts()
            .into_iter()
            .sorted_by_key(|(ip, n)| (Some(*ip) != carried, std::cmp::Reverse(*n), *ip))
            .map(|(ip, _)| ip)
            .collect();
        if let Some(ip) = candidates.iter().find(|ip| holders(**ip).is_empty()) {
            return Ok(*ip);
        }
        let my_age = age(&copies, &me);
        let wins = |ip: Ipv4Addr| {
            let held = holders(ip);
            let older = held
                .iter()
                .filter(|c| !c.tombstoned)
                .all(|c| my_age.is_some() && my_age < age(&copies, &c.name));
            // a node refuses an IP another Service holds there, so each such node must
            // already have this Service on the IP
            let safe = held
                .iter()
                .filter(|h| !h.tombstoned)
                .all(|h| own.iter().any(|c| c.node == h.node && c.ip == ip));
            older && safe
        };
        if let Some(ip) = candidates.iter().find(|ip| wins(**ip)) {
            return Ok(*ip);
        }

        let used: std::collections::HashSet<Ipv4Addr> = others.iter().map(|c| c.ip).collect();
        let preferred = preferred(&me);
        if !used.contains(&preferred) {
            return Ok(preferred);
        }
        (FIRST..=LAST)
            .map(Ipv4Addr::from)
            .find(|ip| !used.contains(ip))
            .ok_or_else(|| anyhow!("service {me}: no IP is free in {SERVICE_IP_CIDR}"))
    })()?;

    let spec = service.spec.get_or_insert_with(Default::default);
    spec.cluster_ip = Some(chosen.to_string());
    spec.cluster_ips = None;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skatelet::database::tombstone::Tombstone;
    use crate::state::state::NodeState;
    use crate::test_helpers::objects::{node_state, stored_record};
    use chrono::TimeZone;

    fn svc_yaml(name: &str, ip: Option<&str>) -> String {
        let ip = ip
            .map(|ip| format!("  clusterIP: {ip}\n"))
            .unwrap_or_default();
        format!(
            "apiVersion: v1\nkind: Service\nmetadata: {{name: {name}, namespace: data}}\nspec:\n{ip}  selector: {{app: {name}}}\n  ports: [{{port: 80}}]\n"
        )
    }

    fn svc(name: &str, ip: Option<&str>) -> Service {
        let v: serde_yaml::Value = serde_yaml::from_str(&svc_yaml(name, ip)).unwrap();
        match crate::supported_resources::SupportedResources::try_from(&v)
            .unwrap()
            .fixup()
            .unwrap()
        {
            crate::supported_resources::SupportedResources::Service(s) => s,
            other => panic!("not a service: {other:?}"),
        }
    }

    /// A copy of Service `name` with `ip`, created `age` days ago.
    fn copy_of(name: &str, ip: &str, age: i64) -> crate::object_list_item::ObjectListItem {
        let mut item = stored_record(&svc_yaml(name, Some(ip)), |_| {});
        item.created_at = Local
            .timestamp_opt(1_000_000_000 - age * 86_400, 0)
            .unwrap();
        item
    }

    /// One node per entry, each storing its copies.
    fn cluster(nodes: Vec<Vec<crate::object_list_item::ObjectListItem>>) -> ClusterState {
        ClusterState {
            cluster_name: "test".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: nodes
                .into_iter()
                .enumerate()
                .map(|(i, items)| node_with(&format!("n{}", i + 1), items))
                .collect(),
        }
    }

    fn node_with(name: &str, items: Vec<crate::object_list_item::ObjectListItem>) -> NodeState {
        let mut n = node_state(name);
        n.host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources = items;
        n
    }

    fn ip_of(service: &Service) -> Option<Ipv4Addr> {
        Ipv4Addr::from_str(service.spec.as_ref()?.cluster_ip.as_deref()?).ok()
    }

    fn assigned(state: &ClusterState, name: &str, ip: Option<&str>) -> Result<String, String> {
        let mut s = svc(name, ip);
        assign(state, &mut s).map_err(|e| e.to_string())?;
        Ok(ip_of(&s).unwrap().to_string())
    }

    fn tombstone(state: &mut ClusterState, node: usize, name: &str) {
        state.nodes[node]
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .tombstones
            .push(Tombstone {
                resource_type: ResourceType::Service,
                namespace: "data".into(),
                name: name.into(),
                generation: 1,
                deleted_at: Default::default(),
                deleted_by: String::new(),
            });
    }

    #[test]
    fn validates_user_ips() {
        assert!(validate("10.30.4.4").is_ok());
        assert!(validate("10.30.1.0").is_ok());
        assert!(validate("10.30.0.2").is_ok());
        for (ip, want) in [
            ("10.96.0.10", "outside"),
            ("10.30.0.0", "reserved"),
            ("10.30.0.1", "reserved"),
            ("10.30.255.255", "reserved"),
            ("None", "not an IPv4"),
        ] {
            let err = validate(ip).unwrap_err();
            assert!(err.contains(want) && err.contains(ip), "{ip}: {err}");
        }
    }

    #[test]
    fn a_new_service_gets_its_preferred_ip() {
        let state = cluster(vec![vec![], vec![]]);
        let want = preferred(&NamespacedName::new("web", "data")).to_string();
        assert_eq!(assigned(&state, "web", None).unwrap(), want);
        assert!(usable(want.parse().unwrap()));
        assert_ne!(
            preferred(&NamespacedName::new("web", "data")),
            preferred(&NamespacedName::new("api", "data"))
        );
    }

    #[test]
    fn a_taken_preferred_ip_falls_back_to_the_lowest_free_ip() {
        let pref = preferred(&NamespacedName::new("web", "data")).to_string();
        let state = cluster(vec![
            vec![copy_of("a", &pref, 1), copy_of("b", "10.30.0.2", 1)],
            vec![copy_of("c", "10.30.0.3", 1)],
        ]);
        assert_eq!(assigned(&state, "web", None).unwrap(), "10.30.0.4");
    }

    #[test]
    fn keeps_the_ip_all_copies_agree_on() {
        let state = cluster(vec![
            vec![copy_of("web", "10.30.0.9", 1)],
            vec![copy_of("web", "10.30.0.9", 1)],
        ]);
        assert_eq!(assigned(&state, "web", None).unwrap(), "10.30.0.9");
        // a carried IP is the same as no IP
        assert_eq!(
            assigned(&state, "web", Some("10.30.0.9")).unwrap(),
            "10.30.0.9"
        );
    }

    #[test]
    fn a_carried_ip_outside_the_range_is_replaced() {
        let state = cluster(vec![vec![copy_of("web", "10.1.2.3", 1)]]);
        let pref = preferred(&NamespacedName::new("web", "data")).to_string();
        assert_eq!(assigned(&state, "web", Some("10.1.2.3")).unwrap(), pref);
    }

    #[test]
    fn a_valid_user_ip_is_used() {
        let state = cluster(vec![vec![copy_of("web", "10.30.0.9", 1)]]);
        assert_eq!(
            assigned(&state, "web", Some("10.30.4.4")).unwrap(),
            "10.30.4.4"
        );
    }

    #[test]
    fn a_user_ip_of_another_service_fails() {
        let state = cluster(vec![vec![], vec![copy_of("db", "10.30.4.4", 1)]]);
        let err = assigned(&state, "web", Some("10.30.4.4")).unwrap_err();
        assert!(
            err.contains("10.30.4.4") && err.contains("db.data"),
            "{err}"
        );
    }

    #[test]
    fn an_invalid_user_ip_fails() {
        let state = cluster(vec![vec![]]);
        for ip in ["10.96.0.10", "10.30.0.1", "10.30.0.0", "10.30.255.255"] {
            let err = assigned(&state, "web", Some(ip)).unwrap_err();
            assert!(err.contains("web.data") && err.contains(ip), "{err}");
        }
    }

    #[test]
    fn a_deleted_services_ip_is_free_at_once() {
        let pref = preferred(&NamespacedName::new("web", "data")).to_string();
        // `old` held the preferred IP and is gone from every node
        let state = cluster(vec![vec![], vec![]]);
        assert_eq!(assigned(&state, "web", None).unwrap(), pref);
    }

    #[test]
    fn a_tombstoned_copy_keeps_its_ip_in_use() {
        let pref = preferred(&NamespacedName::new("web", "data")).to_string();
        let mut state = cluster(vec![vec![copy_of("old", &pref, 9)], vec![]]);
        tombstone(&mut state, 1, "old");
        assert_eq!(assigned(&state, "web", None).unwrap(), "10.30.0.2");
        let err = assigned(&state, "web", Some(&pref)).unwrap_err();
        assert!(err.contains("old.data"), "{err}");
    }

    #[test]
    fn a_recreated_service_gets_its_old_ip_back() {
        let pref = preferred(&NamespacedName::new("web", "data")).to_string();
        let state = cluster(vec![vec![copy_of("web", &pref, 1)], vec![]]);
        assert_eq!(assigned(&state, "web", None).unwrap(), pref);
        let empty = cluster(vec![vec![], vec![]]);
        assert_eq!(assigned(&empty, "web", None).unwrap(), pref);
    }

    #[test]
    fn divergent_copies_take_a_free_ip_one_of_them_holds() {
        // 10.30.0.2 is also another Service's; 10.30.0.3 is free
        let state = cluster(vec![
            vec![
                copy_of("web", "10.30.0.2", 5),
                copy_of("db", "10.30.0.3", 1),
            ],
            vec![
                copy_of("web", "10.30.0.3", 5),
                copy_of("db", "10.30.0.2", 1),
            ],
            vec![copy_of("web", "10.30.0.5", 5)],
        ]);
        // db holds both 10.30.0.2 and 10.30.0.3, so only 10.30.0.5 is free
        assert_eq!(assigned(&state, "web", None).unwrap(), "10.30.0.5");

        let state = cluster(vec![
            vec![copy_of("web", "10.30.0.2", 5)],
            vec![
                copy_of("web", "10.30.0.3", 5),
                copy_of("db", "10.30.0.2", 1),
            ],
        ]);
        assert_eq!(assigned(&state, "web", None).unwrap(), "10.30.0.3");
        // a carried IP that another Service holds doesn't fail the replan
        assert_eq!(
            assigned(&state, "web", Some("10.30.0.2")).unwrap(),
            "10.30.0.3"
        );
    }

    #[test]
    fn divergent_copies_prefer_the_ip_most_copies_hold() {
        let state = cluster(vec![
            vec![copy_of("web", "10.30.0.7", 1)],
            vec![copy_of("web", "10.30.0.3", 1)],
            vec![copy_of("web", "10.30.0.7", 1)],
        ]);
        assert_eq!(assigned(&state, "web", None).unwrap(), "10.30.0.7");
    }

    #[test]
    fn divergent_copies_with_no_free_ip_get_a_fresh_one() {
        let pref = preferred(&NamespacedName::new("web", "data")).to_string();
        let state = cluster(vec![
            vec![copy_of("web", "10.30.0.2", 1), copy_of("a", "10.30.0.3", 5)],
            vec![copy_of("web", "10.30.0.3", 1), copy_of("b", "10.30.0.2", 5)],
        ]);
        assert_eq!(assigned(&state, "web", None).unwrap(), pref);
    }

    #[test]
    fn the_older_service_keeps_a_clashing_ip() {
        // both hold 10.30.0.7 on both nodes after a partition; web is older
        let state = cluster(vec![
            vec![
                copy_of("web", "10.30.0.7", 5),
                copy_of("db", "10.30.0.7", 1),
            ],
            vec![
                copy_of("web", "10.30.0.7", 5),
                copy_of("db", "10.30.0.7", 1),
            ],
        ]);
        assert_eq!(assigned(&state, "web", None).unwrap(), "10.30.0.7");
        let pref = preferred(&NamespacedName::new("db", "data")).to_string();
        assert_eq!(assigned(&state, "db", None).unwrap(), pref);
    }

    #[test]
    fn the_older_service_moves_when_keeping_the_ip_needs_a_refused_write() {
        // web is older, but db holds 10.30.0.7 on n2, where web doesn't: the node would
        // refuse web's write, so web moves and db keeps the IP
        let state = cluster(vec![
            vec![copy_of("web", "10.30.0.7", 5)],
            vec![copy_of("db", "10.30.0.7", 1)],
        ]);
        let pref = preferred(&NamespacedName::new("web", "data")).to_string();
        assert_eq!(assigned(&state, "web", None).unwrap(), pref);
    }

    #[test]
    fn a_tombstoned_copy_never_wins_a_clash() {
        let mut state = cluster(vec![
            vec![
                copy_of("web", "10.30.0.7", 1),
                copy_of("old", "10.30.0.7", 9),
            ],
            vec![copy_of("web", "10.30.0.7", 1)],
        ]);
        tombstone(&mut state, 1, "old");
        assert_eq!(assigned(&state, "web", None).unwrap(), "10.30.0.7");
    }

    #[test]
    fn a_tombstoned_leftover_on_another_node_does_not_move_a_live_service() {
        let mut state = cluster(vec![
            vec![copy_of("web", "10.30.0.7", 1)],
            vec![copy_of("web", "10.30.0.7", 1)],
            vec![copy_of("old", "10.30.0.7", 9)],
        ]);
        tombstone(&mut state, 0, "old");
        assert_eq!(assigned(&state, "web", None).unwrap(), "10.30.0.7");
    }

    #[test]
    fn a_headless_service_gets_a_cluster_ip() {
        let state = cluster(vec![vec![]]);
        let want = preferred(&NamespacedName::new("web", "data")).to_string();
        assert_eq!(assigned(&state, "web", Some("None")).unwrap(), want);
    }

    #[test]
    fn reads_planned_records_too() {
        // a planned record's manifest is the tagged `SupportedResources`
        let mut s = svc("db", Some("10.30.0.9"));
        crate::util::hash_k8s_resource(&mut s);
        let item = crate::object_list_item::ObjectListItem::try_from(
            &crate::supported_resources::SupportedResources::Service(s),
        )
        .unwrap();
        let state = cluster(vec![vec![item]]);
        let err = assigned(&state, "web", Some("10.30.0.9")).unwrap_err();
        assert!(err.contains("db.data"), "{err}");
    }
}
