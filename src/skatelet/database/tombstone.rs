use super::resource::ResourceType;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqliteExecutor};

pub const TOMBSTONE_MAX_AGE_DAYS: i64 = 90;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Tombstone {
    pub resource_type: ResourceType,
    pub namespace: String,
    pub name: String,
    pub generation: i64,
    pub deleted_at: DateTime<Utc>,
    pub deleted_by: String,
}

impl Tombstone {
    pub fn matches(&self, resource_type: &ResourceType, namespace: &str, name: &str) -> bool {
        self.resource_type == *resource_type && self.namespace == namespace && self.name == name
    }
}

pub async fn get_tombstone(
    db: impl SqliteExecutor<'_>,
    resource_type: &ResourceType,
    namespace: &str,
    name: &str,
) -> super::Result<Option<Tombstone>> {
    let row = sqlx::query(
        "SELECT resource_type, namespace, name, generation, deleted_at, deleted_by FROM tombstones WHERE resource_type = $1 AND namespace = $2 AND name = $3",
    )
    .bind(resource_type.to_string())
    .bind(namespace)
    .bind(name)
    .fetch_optional(db)
    .await?;
    row.map(|r| from_row(&r)).transpose()
}

pub async fn list_tombstones(db: impl SqliteExecutor<'_>) -> super::Result<Vec<Tombstone>> {
    let rows = sqlx::query(
        "SELECT resource_type, namespace, name, generation, deleted_at, deleted_by FROM tombstones ORDER BY resource_type, namespace, name",
    )
    .fetch_all(db)
    .await?;
    rows.iter().map(from_row).collect()
}

pub async fn upsert_tombstone(
    db: impl SqliteExecutor<'_>,
    tombstone: &Tombstone,
) -> super::Result<()> {
    sqlx::query(
        r#"
            INSERT INTO tombstones (resource_type, namespace, name, generation, deleted_at, deleted_by)
            VALUES ($1, $2, $3, $4, $5, $6)
            ON CONFLICT (resource_type, namespace, name)
            DO UPDATE SET generation = $4, deleted_at = $5, deleted_by = $6
        "#,
    )
    .bind(tombstone.resource_type.to_string())
    .bind(&tombstone.namespace)
    .bind(&tombstone.name)
    .bind(tombstone.generation)
    .bind(tombstone.deleted_at)
    .bind(&tombstone.deleted_by)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn delete_tombstone(
    db: impl SqliteExecutor<'_>,
    resource_type: &ResourceType,
    namespace: &str,
    name: &str,
) -> super::Result<()> {
    sqlx::query("DELETE FROM tombstones WHERE resource_type = $1 AND namespace = $2 AND name = $3")
        .bind(resource_type.to_string())
        .bind(namespace)
        .bind(name)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn prune_tombstones(
    db: impl SqliteExecutor<'_>,
    now: DateTime<Utc>,
) -> super::Result<u64> {
    let cutoff = now - Duration::days(TOMBSTONE_MAX_AGE_DAYS);
    let result = sqlx::query("DELETE FROM tombstones WHERE deleted_at < $1")
        .bind(cutoff)
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

fn from_row(row: &sqlx::sqlite::SqliteRow) -> super::Result<Tombstone> {
    let kind: String = row.try_get("resource_type")?;
    Ok(Tombstone {
        resource_type: ResourceType::from(kind),
        namespace: row.try_get("namespace")?,
        name: row.try_get("name")?,
        generation: row.try_get("generation")?,
        deleted_at: row.try_get("deleted_at")?,
        deleted_by: row.try_get("deleted_by")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::deps::test_db;

    fn tombstone(name: &str, generation: i64, deleted_at: DateTime<Utc>) -> Tombstone {
        Tombstone {
            resource_type: ResourceType::ConfigMap,
            namespace: "web".to_string(),
            name: name.to_string(),
            generation,
            deleted_at,
            deleted_by: "ci".to_string(),
        }
    }

    #[tokio::test]
    async fn upsert_replaces_the_tombstone() {
        let db = test_db().await;
        let now = Utc::now();
        upsert_tombstone(&db, &tombstone("cfg", 3, now))
            .await
            .unwrap();
        upsert_tombstone(&db, &tombstone("cfg", 5, now))
            .await
            .unwrap();
        let all = list_tombstones(&db).await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].generation, 5);
        assert_eq!(all[0].deleted_by, "ci");
        assert_eq!(
            get_tombstone(&db, &ResourceType::ConfigMap, "web", "cfg")
                .await
                .unwrap()
                .map(|t| t.generation),
            Some(5)
        );
    }

    #[tokio::test]
    async fn delete_removes_only_that_tombstone() {
        let db = test_db().await;
        let now = Utc::now();
        upsert_tombstone(&db, &tombstone("a", 1, now))
            .await
            .unwrap();
        upsert_tombstone(&db, &tombstone("b", 1, now))
            .await
            .unwrap();
        delete_tombstone(&db, &ResourceType::ConfigMap, "web", "a")
            .await
            .unwrap();
        let names: Vec<_> = list_tombstones(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, vec!["b"]);
    }

    #[tokio::test]
    async fn prune_drops_tombstones_older_than_90_days() {
        let db = test_db().await;
        let now = Utc::now();
        upsert_tombstone(&db, &tombstone("old", 1, now - Duration::days(91)))
            .await
            .unwrap();
        upsert_tombstone(&db, &tombstone("new", 1, now - Duration::days(89)))
            .await
            .unwrap();
        assert_eq!(prune_tombstones(&db, now).await.unwrap(), 1);
        let names: Vec<_> = list_tombstones(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, vec!["new"]);
    }
}
