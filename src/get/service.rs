use crate::api::ServiceSummary;
use crate::get::lister::NameFilters;
use crate::object_list_item::ObjectListItem;
use crate::util::age;
use itertools::Itertools;
use serde::Serialize;
use tabled::Tabled;

#[derive(Tabled, Serialize)]
#[tabled(rename_all = "UPPERCASE")]
pub struct ServiceListItem {
    #[serde(skip)]
    pub namespace: String,
    #[serde(skip)]
    pub name: String,
    #[serde(skip)]
    #[tabled(rename = "TYPE")]
    pub service_type: String,
    #[serde(skip)]
    pub cluster_ip: String,
    #[serde(skip)]
    pub external_ip: String,
    #[serde(skip)]
    pub ports: String,
    #[serde(skip)]
    pub age: String,
    #[tabled(skip)]
    #[serde(flatten)]
    pub manifest: serde_yaml::Value,
}

impl From<ServiceSummary> for ServiceListItem {
    fn from(s: ServiceSummary) -> Self {
        let ports = port_column(&s);
        ServiceListItem {
            namespace: s.namespace,
            name: s.name,
            ports,
            service_type: s.service_type,
            cluster_ip: s.cluster_ip.unwrap_or_else(|| "-".to_string()),
            external_ip: "-".to_string(),
            age: age(s.created_at),
            manifest: s.manifest,
        }
    }
}

/// The PORTS column: `80` for a port, and `5432:30432/TCP` for a port with a node port.
fn port_column(s: &ServiceSummary) -> String {
    s.ports
        .iter()
        .enumerate()
        .map(|(i, p)| match s.node_ports.get(i).copied().flatten() {
            Some(np) if s.service_type == "NodePort" => format!("{p}:{np}/TCP"),
            _ => p.to_string(),
        })
        .join(",")
}

impl From<ObjectListItem> for ServiceListItem {
    fn from(item: ObjectListItem) -> Self {
        ServiceSummary::from(&item).into()
    }
}

impl NameFilters for ServiceListItem {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn namespace(&self) -> String {
        self.namespace.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Local;

    fn summary(
        service_type: &str,
        ports: Vec<i32>,
        node_ports: Vec<Option<i32>>,
    ) -> ServiceSummary {
        ServiceSummary {
            namespace: "data".into(),
            name: "pg".into(),
            service_type: service_type.into(),
            ports,
            node_ports,
            cluster_ip: Some("10.30.0.7".into()),
            created_at: Local::now(),
            manifest: Default::default(),
        }
    }

    #[test]
    fn shows_the_type_and_node_ports() {
        let item: ServiceListItem =
            summary("NodePort", vec![5432, 9000], vec![Some(30432), Some(30433)]).into();
        assert_eq!(item.service_type, "NodePort");
        assert_eq!(item.ports, "5432:30432/TCP,9000:30433/TCP");
        let table = tabled::Table::new([item]).to_string();
        assert!(table.contains("TYPE"), "{table}");
        assert!(table.contains("5432:30432/TCP"), "{table}");
        assert!(table.contains("10.30.0.7"), "{table}");
    }

    #[test]
    fn a_cluster_ip_service_shows_its_ports_as_before() {
        let item: ServiceListItem = summary("ClusterIP", vec![80, 443], vec![None, None]).into();
        assert_eq!(item.service_type, "ClusterIP");
        assert_eq!(item.ports, "80,443");
    }
}
