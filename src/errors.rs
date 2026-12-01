use crate::node_client::NodeClientError;
use crate::skatelet::database;
use handlebars::RenderError;
use std::error::Error as RustError;
use thiserror::Error;
use validator::ValidationErrors;

#[derive(Error, Debug)]
pub enum SkateError {
    #[error("Error: {0}")]
    String(String),
    #[error("Error: {0}")]
    Anyhow(#[from] anyhow::Error),
    #[error("Error: {0}")]
    IO(#[from] std::io::Error),
    #[error("Error: {0}")]
    Syslog(#[from] syslog::Error),
    #[error("Error: {0}")]
    Boxed(#[from] Box<dyn RustError>),
    #[error("Error: {0}")]
    Render(#[from] RenderError),
    #[error("Error: {0}")]
    SerdeYaml(#[from] serde_yaml::Error),
    #[error("Error: {0}")]
    SerdeJson(#[from] serde_json::Error),
    #[error("Error: {0}")]
    Ssh(#[from] NodeClientError),
    #[error("{}", format_multi(.0))]
    Multi(Vec<SkateError>),
    #[error("Error: {}", .0)]
    ValidationErrors(#[from] ValidationErrors),
    #[error("Database Error: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("Database Error: {0}")]
    Database(#[from] database::Error),
    #[error("Migration Error: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),
    #[error("unknown error")]
    Unknown,
}

/// One line per error, each without its own `Error: ` prefix.
fn format_multi(errors: &[SkateError]) -> String {
    let lines: Vec<String> = errors
        .iter()
        .map(|e| {
            let s = e.to_string();
            format!("  {}", s.strip_prefix("Error: ").unwrap_or(&s))
        })
        .collect();
    format!("Error: {} errors:\n{}", errors.len(), lines.join("\n"))
}

impl From<String> for SkateError {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_lists_each_error_once_without_debug_noise() {
        let err = SkateError::Multi(vec![
            SkateError::Boxed("node-1: sudo rejected the password".into()),
            SkateError::String("node-2: unreachable".into()),
        ]);
        assert_eq!(
            err.to_string(),
            "Error: 2 errors:\n  node-1: sudo rejected the password\n  node-2: unreachable"
        );
    }
}
