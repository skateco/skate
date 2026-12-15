//! Node ports for Services of type NodePort (openspec change `add-node-port-service`).
//!
//! The scheduler gives the node port, not the node, so that a Service has the same node
//! port on every node (design D1).

use crate::skatelet::database::resource::ResourceType;
use crate::state::state::{ClusterState, NodeState};
use crate::supported_resources::SupportedResources;
use crate::util::{NamespacedName, metadata_name};
use anyhow::anyhow;
use k8s_openapi::api::core::v1::{Service, ServicePort};
use std::collections::{BTreeMap, HashMap, HashSet};

pub const NODE_PORT_MIN: i32 = 30000;
pub const NODE_PORT_MAX: i32 = 32767;
/// What a skatelet that serves node ports lists in `SystemInfo.features`.
pub const NODE_PORTS_FEATURE: &str = "node-ports";

const NODE_PORT: &str = "NodePort";
const CLUSTER_IP: &str = "ClusterIP";

/// Whether `service` is of type NodePort.
pub fn is_node_port(service: &Service) -> bool {
    service.spec.as_ref().and_then(|s| s.type_.as_deref()) == Some(NODE_PORT)
}

/// Rejects a Service type skate can't serve, and a non-TCP port on a NodePort Service.
pub fn validate(service: &Service) -> Result<(), anyhow::Error> {
    let name = metadata_name(service);
    let spec = service.spec.clone().unwrap_or_default();
    match spec.type_.as_deref() {
        None | Some(CLUSTER_IP) | Some(NODE_PORT) => {}
        Some(other) => {
            return Err(anyhow!(
                "service {name}: type {other} is not supported, use ClusterIP or NodePort"
            ));
        }
    }
    if !is_node_port(service) {
        return Ok(());
    }
    for p in spec.ports.unwrap_or_default() {
        let protocol = p.protocol.as_deref().unwrap_or("TCP");
        if protocol != "TCP" {
            return Err(anyhow!(
                "service {name}: port {} uses {protocol}, but a NodePort service supports only TCP",
                port_label(&p)
            ));
        }
    }
    Ok(())
}

/// Fills in the node port of each port of a NodePort Service: the port the stored Service
/// already has, else the lowest free port. Rejects an out-of-range, duplicate or taken
/// node port. Does nothing for other Service types.
pub fn assign(state: &ClusterState, service: &mut Service) -> Result<(), anyhow::Error> {
    assign_reserving(state, service, &BTreeMap::new())
}

/// [`assign`], also avoiding the ports in `reserved`.
fn assign_reserving(
    state: &ClusterState,
    service: &mut Service,
    reserved: &BTreeMap<i32, NamespacedName>,
) -> Result<(), anyhow::Error> {
    if !is_node_port(service) {
        return Ok(());
    }
    let name = metadata_name(service);
    let mut used = used_node_ports(state, &name);
    for (np, other) in reserved {
        if other != &name {
            used.entry(*np).or_insert_with(|| other.clone());
        }
    }
    let stored = stored_node_ports(state, &name);

    let ports = service
        .spec
        .as_mut()
        .and_then(|s| s.ports.as_mut())
        .map(|p| p.as_mut_slice())
        .unwrap_or_default();

    for p in ports.iter_mut() {
        if p.node_port.is_none() {
            p.node_port = stored.get(&port_key(p)).copied();
        }
    }

    let mut own = HashSet::new();
    for p in ports.iter() {
        let Some(np) = p.node_port else { continue };
        if !(NODE_PORT_MIN..=NODE_PORT_MAX).contains(&np) {
            return Err(anyhow!(
                "service {name}: port {}: nodePort {np} is outside the range {NODE_PORT_MIN}-{NODE_PORT_MAX}",
                port_label(p)
            ));
        }
        if let Some(other) = used.get(&np) {
            return Err(anyhow!(
                "service {name}: port {}: nodePort {np} is already used by service {other}",
                port_label(p)
            ));
        }
        if !own.insert(np) {
            return Err(anyhow!(
                "service {name}: port {}: nodePort {np} is given to more than one port",
                port_label(p)
            ));
        }
    }

    let mut free =
        (NODE_PORT_MIN..=NODE_PORT_MAX).filter(|n| !used.contains_key(n) && !own.contains(n));
    for p in ports.iter_mut().filter(|p| p.node_port.is_none()) {
        let np = free.next().ok_or_else(|| {
            anyhow!(
                "service {name}: port {}: no node port is free in the range {NODE_PORT_MIN}-{NODE_PORT_MAX}",
                port_label(p)
            )
        })?;
        p.node_port = Some(np);
    }
    Ok(())
}

/// Prepares stored records for a replan against part of the cluster (`skate create node`,
/// reschedule): drops, with a warning, a Service that skate now refuses, which an older
/// skate stored, and gives node ports from the whole cluster in `state`, so a node that
/// the replan sees alone gets the same ports as the others.
pub fn prepare_replan(
    state: &ClusterState,
    objects: Vec<SupportedResources>,
) -> Vec<SupportedResources> {
    let mut reserved = BTreeMap::new();
    objects
        .into_iter()
        .filter_map(|o| {
            let SupportedResources::Service(mut svc) = o else {
                return Some(o);
            };
            let name = metadata_name(&svc);
            if let Err(e) =
                validate(&svc).and_then(|_| assign_reserving(state, &mut svc, &reserved))
            {
                eprintln!("WARNING: skipping service {name}: {e}");
                return None;
            }
            for np in node_ports(&svc) {
                reserved.insert(np, name.clone());
            }
            Some(SupportedResources::Service(svc))
        })
        .collect()
}

/// A warning for each schedulable node whose skatelet does not serve node ports.
pub fn old_skatelet_warnings(state: &ClusterState, service: &Service) -> Vec<String> {
    if !is_node_port(service) {
        return vec![];
    }
    let name = metadata_name(service);
    state
        .nodes
        .iter()
        .filter(|n| n.schedulable())
        .filter(|n| !serves_node_ports(n))
        .map(|n| {
            format!(
                "WARNING: node {} runs a skatelet without node port support: service {name} gets no node port there until the node is upgraded",
                n.node_name
            )
        })
        .collect()
}

fn serves_node_ports(node: &NodeState) -> bool {
    node.host_info
        .as_ref()
        .and_then(|h| h.system_info.as_ref())
        .is_some_and(|si| si.features.iter().any(|f| f == NODE_PORTS_FEATURE))
}

/// The node ports of every NodePort Service other than `except`. A deleted Service's
/// leftover copies (tombstoned) don't count.
fn used_node_ports(state: &ClusterState, except: &NamespacedName) -> BTreeMap<i32, NamespacedName> {
    let mut used = BTreeMap::new();
    for item in state.quiet_catalogue(&[ResourceType::Service], None, None) {
        let name = &item.object.name;
        let Some(svc) = item
            .object
            .manifest
            .clone()
            .and_then(|m| serde_yaml::from_value::<Service>(m).ok())
        else {
            continue;
        };
        if name == except || !is_node_port(&svc) {
            continue;
        }
        for np in node_ports(&svc) {
            used.entry(np).or_insert_with(|| name.clone());
        }
    }
    used
}

/// The node port of each port of the stored copy of `name`, by [`port_key`].
fn stored_node_ports(state: &ClusterState, name: &NamespacedName) -> HashMap<String, i32> {
    let latest = state.quiet_catalogue(
        &[ResourceType::Service],
        Some(&name.namespace),
        Some(&name.name),
    );
    let Some(svc) = latest
        .first()
        .and_then(|item| item.object.manifest.clone())
        .and_then(|m| serde_yaml::from_value::<Service>(m).ok())
    else {
        return HashMap::new();
    };
    if !is_node_port(&svc) {
        return HashMap::new();
    }
    svc.spec
        .and_then(|s| s.ports)
        .unwrap_or_default()
        .iter()
        .filter_map(|p| p.node_port.map(|np| (port_key(p), np)))
        .collect()
}

/// The node ports a Service's ports have.
pub fn node_ports(service: &Service) -> Vec<i32> {
    service
        .spec
        .as_ref()
        .and_then(|s| s.ports.as_ref())
        .map(|ports| ports.iter().filter_map(|p| p.node_port).collect())
        .unwrap_or_default()
}

/// Matches a port to its stored copy: by name, else by port number.
fn port_key(p: &ServicePort) -> String {
    match p.name.as_deref() {
        Some(n) if !n.is_empty() => format!("name:{n}"),
        _ => format!("port:{}", p.port),
    }
}

fn port_label(p: &ServicePort) -> String {
    match p.name.as_deref() {
        Some(n) if !n.is_empty() => format!("{n} ({})", p.port),
        _ => p.port.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::objects::{node_state, stored_record};

    /// A Service as the scheduler gets it: parsed and fixed up.
    fn svc(yaml: &str) -> Service {
        let yaml = match yaml.starts_with("apiVersion") {
            true => yaml.to_string(),
            false => format!("apiVersion: v1\nkind: Service\n{yaml}"),
        };
        let v: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        match crate::supported_resources::SupportedResources::try_from(&v)
            .unwrap()
            .fixup()
            .unwrap()
        {
            crate::supported_resources::SupportedResources::Service(s) => s,
            other => panic!("not a service: {other:?}"),
        }
    }

    fn node_port_svc(name: &str, ports: &str) -> String {
        format!(
            "apiVersion: v1\nkind: Service\nmetadata: {{name: {name}, namespace: data}}\nspec:\n  type: NodePort\n  selector: {{app: {name}}}\n  ports: {ports}\n"
        )
    }

    /// Nodes n1 and n2, which both store `stored`.
    fn cluster(stored: &[String]) -> ClusterState {
        let node = |name: &str| {
            let mut n = node_state(name);
            let si = n.host_info.as_mut().unwrap().system_info.as_mut().unwrap();
            si.resources = stored.iter().map(|y| stored_record(y, |_| {})).collect();
            si.features = vec![NODE_PORTS_FEATURE.to_string()];
            n
        };
        ClusterState {
            cluster_name: "test".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![node("n1"), node("n2")],
        }
    }

    #[test]
    fn rejects_unsupported_types() {
        for t in ["LoadBalancer", "ExternalName"] {
            let s = svc(&format!(
                "metadata: {{name: api, namespace: web}}\nspec:\n  type: {t}\n  ports: [{{port: 80}}]\n"
            ));
            let err = validate(&s).unwrap_err().to_string();
            assert!(err.contains("api.web") && err.contains(t), "{err}");
        }
        for t in ["", "type: ClusterIP\n  ", "type: NodePort\n  "] {
            let s = svc(&format!(
                "metadata: {{name: api, namespace: web}}\nspec:\n  {t}ports: [{{port: 80}}]\n"
            ));
            assert!(validate(&s).is_ok(), "{t}");
        }
    }

    #[test]
    fn rejects_udp_on_node_port() {
        let s = svc(&node_port_svc("dns", "[{port: 53, protocol: UDP}]"));
        let err = validate(&s).unwrap_err().to_string();
        assert!(err.contains("53") && err.contains("only TCP"), "{err}");
        // a UDP port on a ClusterIP service is left as before
        let s = svc(
            "metadata: {name: dns, namespace: data}\nspec:\n  ports: [{port: 53, protocol: UDP}]\n",
        );
        assert!(validate(&s).is_ok());
    }

    #[test]
    fn allocates_the_lowest_free_port() {
        let state = cluster(&[
            node_port_svc("a", "[{port: 1, nodePort: 30000}]"),
            node_port_svc("b", "[{port: 1, nodePort: 30001}]"),
        ]);
        let mut s = svc(&node_port_svc(
            "pg",
            "[{port: 5432}, {port: 5433, nodePort: 30002}]",
        ));
        assign(&state, &mut s).unwrap();
        assert_eq!(node_ports(&s), vec![30003, 30002]);
    }

    #[test]
    fn keeps_a_user_port() {
        let state = cluster(&[]);
        let mut s = svc(&node_port_svc("pg", "[{port: 5432, nodePort: 30432}]"));
        assign(&state, &mut s).unwrap();
        assert_eq!(node_ports(&s), vec![30432]);
    }

    #[test]
    fn keeps_the_stored_port_by_name_or_number() {
        let state = cluster(&[node_port_svc(
            "pg",
            "[{name: sql, port: 5432, nodePort: 30100}, {port: 9000, nodePort: 30101}]",
        )]);
        // reordered, renumbered by name, and one new port
        let mut s = svc(&node_port_svc(
            "pg",
            "[{port: 9001}, {port: 9000}, {name: sql, port: 6432}]",
        ));
        assign(&state, &mut s).unwrap();
        assert_eq!(node_ports(&s), vec![30000, 30101, 30100]);
    }

    #[test]
    fn rejects_out_of_range() {
        let mut s = svc(&node_port_svc("pg", "[{port: 80, nodePort: 8080}]"));
        let err = assign(&cluster(&[]), &mut s).unwrap_err().to_string();
        assert!(err.contains("30000-32767"), "{err}");
    }

    #[test]
    fn rejects_a_port_another_service_uses() {
        let state = cluster(&[node_port_svc("db", "[{port: 1, nodePort: 30002}]")]);
        let mut s = svc(&node_port_svc("pg", "[{port: 80, nodePort: 30002}]"));
        let err = assign(&state, &mut s).unwrap_err().to_string();
        assert!(err.contains("db.data") && err.contains("30002"), "{err}");
    }

    #[test]
    fn ignores_ports_of_cluster_ip_services() {
        let state = cluster(&[
            "apiVersion: v1\nkind: Service\nmetadata: {name: db, namespace: data}\nspec:\n  selector: {app: db}\n  ports: [{port: 1, nodePort: 30000}]\n".to_string(),
        ]);
        let mut s = svc(&node_port_svc("pg", "[{port: 80}]"));
        assign(&state, &mut s).unwrap();
        assert_eq!(node_ports(&s), vec![30000]);
    }

    #[test]
    fn rejects_a_duplicate_port() {
        let mut s = svc(&node_port_svc(
            "pg",
            "[{name: a, port: 80, nodePort: 30005}, {name: b, port: 81, nodePort: 30005}]",
        ));
        let err = assign(&cluster(&[]), &mut s).unwrap_err().to_string();
        assert!(err.contains("more than one port"), "{err}");
    }

    #[test]
    fn rejects_a_full_range() {
        let all: Vec<_> = (NODE_PORT_MIN..=NODE_PORT_MAX)
            .map(|p| format!("{{name: p{p}, port: {p}, nodePort: {p}}}"))
            .collect();
        let state = cluster(&[node_port_svc("all", &format!("[{}]", all.join(", ")))]);
        let mut s = svc(&node_port_svc("pg", "[{port: 80}]"));
        let err = assign(&state, &mut s).unwrap_err().to_string();
        assert!(err.contains("no node port is free"), "{err}");
    }

    #[test]
    fn replan_skips_refused_services_and_shares_ports() {
        let state = cluster(&[node_port_svc("db", "[{port: 1, nodePort: 30000}]")]);
        let objects = vec![
            SupportedResources::Service(svc(&node_port_svc("a", "[{port: 80}]"))),
            SupportedResources::Service(svc(
                "metadata: {name: lb, namespace: data}\nspec:\n  type: LoadBalancer\n  ports: [{port: 80}]\n",
            )),
            SupportedResources::Service(svc(&node_port_svc("b", "[{port: 80}]"))),
        ];
        let out = prepare_replan(&state, objects);
        let ports: Vec<_> = out
            .iter()
            .map(|o| match o {
                SupportedResources::Service(s) => (metadata_name(s).name, node_ports(s)),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            ports,
            vec![
                ("a".to_string(), vec![30001]),
                ("b".to_string(), vec![30002])
            ]
        );
    }

    #[test]
    fn warns_about_old_skatelets() {
        let mut state = cluster(&[]);
        state.nodes[1]
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .features
            .clear();
        let s = svc(&node_port_svc("pg", "[{port: 80}]"));
        let w = old_skatelet_warnings(&state, &s);
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("n2") && w[0].contains("pg.data"), "{}", w[0]);
        let cluster_ip =
            svc("metadata: {name: pg, namespace: data}\nspec:\n  ports: [{port: 80}]\n");
        assert!(old_skatelet_warnings(&state, &cluster_ip).is_empty());
    }
}
