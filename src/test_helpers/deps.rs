use crate::admission::Policy;
use crate::deps::{With, WithDB, WithPolicy};
use crate::exec::ShellExec;
use crate::test_helpers::exec::RecordingExec;
use anyhow::anyhow;
use sqlx::SqlitePool;
use sqlx::sqlite::SqlitePoolOptions;

/// An in-memory skatelet database with migrations applied.
pub async fn test_db() -> SqlitePool {
    // one connection: every new connection to sqlite::memory: is a separate database
    let db = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("failed to open in-memory db");
    sqlx::migrate!("./migrations")
        .run(&db)
        .await
        .expect("failed to migrate");
    db
}

/// Skatelet deps backed by a recording exec mock, an in-memory db and a fixed policy
/// (`None` makes loading the policy fail).
#[derive(Clone)]
pub struct TestDeps {
    pub db: SqlitePool,
    pub exec: RecordingExec,
    pub policy: Option<Policy>,
}

impl TestDeps {
    pub async fn new(policy: Option<Policy>) -> Self {
        TestDeps {
            db: test_db().await,
            exec: RecordingExec::default(),
            policy,
        }
    }
}

impl With<dyn ShellExec> for TestDeps {
    fn get(&self) -> Box<dyn ShellExec> {
        Box::new(self.exec.clone())
    }
}

impl WithDB for TestDeps {
    fn get_db(&self) -> SqlitePool {
        self.db.clone()
    }
}

#[async_trait::async_trait]
impl WithPolicy for TestDeps {
    async fn get_policy(
        &self,
        _namespace: &str,
    ) -> anyhow::Result<crate::skatelet::namespaces::PolicyLease> {
        self.policy
            .clone()
            .map(Into::into)
            .ok_or_else(|| anyhow!("failed to load policy"))
    }
}
