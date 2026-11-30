use crate::admission::{POLICY_PATH, Policy, load_node_policy};
use crate::deps::{With, WithDB, WithPolicy};
use crate::exec::{RealExec, ShellExec};
use sqlx::SqlitePool;

#[derive(Clone)]
pub struct SkateletDeps {
    pub db: SqlitePool,
}

impl WithDB for SkateletDeps {
    fn get_db(&self) -> SqlitePool {
        self.db.clone()
    }
}

impl WithPolicy for SkateletDeps {
    fn get_policy(&self) -> Result<Policy, anyhow::Error> {
        load_node_policy(std::path::Path::new(POLICY_PATH))
    }
}

impl With<dyn ShellExec> for SkateletDeps {
    fn get(&self) -> Box<dyn ShellExec> {
        Box::new(RealExec {})
    }
}
