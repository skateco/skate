use crate::deps::{With, WithDB, WithPolicy};
use crate::exec::{RealExec, ShellExec};
use crate::skatelet::namespaces::{PolicyLease, load_for_admission};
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

#[async_trait::async_trait]
impl WithPolicy for SkateletDeps {
    async fn get_policy(&self, namespace: &str) -> anyhow::Result<PolicyLease> {
        load_for_admission(&self.db, namespace).await
    }
}

impl With<dyn ShellExec> for SkateletDeps {
    fn get(&self) -> Box<dyn ShellExec> {
        Box::new(RealExec {})
    }
}
