//! Each container's CPU and memory from `podman stats` (openspec change `pod-usage`,
//! design D1). Parsing is lenient: a row it can't read is skipped.
use serde::{Deserialize, Serialize};

/// What one container uses.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContainerUsage {
    /// The container's id, or the prefix of it podman prints.
    pub id: String,
    /// CPU in cores: podman's percentage of one core, divided by 100.
    pub cpu_cores: f64,
    pub memory_bytes: u64,
    /// `None` when the container has no limit of its own: podman then reports the host's
    /// memory.
    pub memory_limit_bytes: Option<u64>,
}

/// A row of `podman stats --format json`. Podman 4 and 5 both print these fields.
#[derive(Deserialize)]
struct StatsRow {
    id: String,
    cpu_percent: String,
    /// `used / limit`, eg `12.3MB / 8.2GB`.
    mem_usage: String,
}

/// The containers in `podman stats --format json` output. A limit of at least
/// `host_memory_bytes` counts as none.
pub(crate) fn parse_stats(json: &str, host_memory_bytes: u64) -> Vec<ContainerUsage> {
    let rows: Vec<serde_json::Value> = serde_json::from_str(json).unwrap_or_default();
    rows.into_iter()
        .filter_map(|v| serde_json::from_value::<StatsRow>(v).ok())
        .filter_map(|row| {
            let cpu: f64 = row.cpu_percent.trim().trim_end_matches('%').parse().ok()?;
            let (used, limit) = row.mem_usage.split_once('/')?;
            let used = bytes(used)?;
            let limit = bytes(limit)?;
            Some(ContainerUsage {
                id: row.id,
                cpu_cores: cpu / 100.0,
                memory_bytes: used,
                memory_limit_bytes: (host_memory_bytes == 0 || limit < host_memory_bytes)
                    .then_some(limit),
            })
        })
        .collect()
}

/// A size as podman prints it, eg `12.3MB`, `512kB`, `1.5GiB` or `0B`.
fn bytes(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let (number, unit) = s.split_at(split);
    let number: f64 = number.trim().parse().ok()?;
    let factor: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "kb" => 1e3,
        "mb" => 1e6,
        "gb" => 1e9,
        "tb" => 1e12,
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((number * factor).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1_000_000_000;

    #[test]
    fn rows_become_cores_and_bytes() {
        let json = r#"[
            {"id": "a1b2c3d4e5f6", "name": "web-app", "cpu_percent": "25.00%",
             "mem_usage": "64MB / 8.2GB", "pids": "3"},
            {"id": "f6e5d4c3b2a1", "name": "busy", "cpu_percent": "150.5%",
             "mem_usage": "1.5GiB / 2GiB"},
            {"id": "000000000000", "name": "idle", "cpu_percent": "0.00%",
             "mem_usage": "0B / 8.2GB"}
        ]"#;
        let got = parse_stats(json, 8_200_000_000);
        assert_eq!(
            got,
            vec![
                ContainerUsage {
                    id: "a1b2c3d4e5f6".to_string(),
                    cpu_cores: 0.25,
                    memory_bytes: 64_000_000,
                    // the host's memory: no limit of its own
                    memory_limit_bytes: None,
                },
                ContainerUsage {
                    id: "f6e5d4c3b2a1".to_string(),
                    cpu_cores: 1.505,
                    memory_bytes: 1_610_612_736,
                    memory_limit_bytes: Some(2 * 1024 * 1024 * 1024),
                },
                ContainerUsage {
                    id: "000000000000".to_string(),
                    cpu_cores: 0.0,
                    memory_bytes: 0,
                    memory_limit_bytes: None,
                },
            ]
        );
    }

    #[test]
    fn units_from_bytes_to_terabytes() {
        for (s, want) in [
            ("0B", 0),
            ("512B", 512),
            ("1.5kB", 1500),
            ("2KiB", 2048),
            ("12.3MB", 12_300_000),
            ("3MiB", 3 * 1024 * 1024),
            ("1GB", GB),
            ("1TB", 1000 * GB),
            (" 4.5 GiB ", 4_831_838_208),
        ] {
            assert_eq!(bytes(s), Some(want), "{s}");
        }
        assert_eq!(bytes("lots"), None);
        assert_eq!(bytes("1PB"), None);
    }

    #[test]
    fn rows_it_cannot_read_are_skipped() {
        let json = r#"[
            {"id": "ok", "cpu_percent": "1%", "mem_usage": "1MB / 2MB"},
            {"id": "no-memory", "cpu_percent": "1%"},
            {"id": "bad-cpu", "cpu_percent": "--", "mem_usage": "1MB / 2MB"},
            {"id": "bad-memory", "cpu_percent": "1%", "mem_usage": "1MB"},
            "not a row"
        ]"#;
        let ids: Vec<String> = parse_stats(json, 8 * GB)
            .into_iter()
            .map(|u| u.id)
            .collect();
        assert_eq!(ids, ["ok"]);
        assert!(parse_stats("not json", 8 * GB).is_empty());
        assert!(parse_stats("", 8 * GB).is_empty());
    }
}
