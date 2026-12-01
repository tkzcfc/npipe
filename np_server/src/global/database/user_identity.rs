use crate::orm_entity::user;
use sea_orm::sea_query::{Index, MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};

/// Add the username uniqueness constraint without changing any legacy rows.
/// Duplicate identities are reported with their IDs and names so an operator
/// can resolve them explicitly before retrying the migration.
pub(super) async fn ensure_username_unique(
    db: &DatabaseConnection,
    backend: DbBackend,
) -> anyhow::Result<()> {
    // Let the database's own collation determine duplicate names. This also
    // catches legacy names such as differently-cased values on case-insensitive
    // MySQL collations before the unique index attempt.
    let duplicate_sql = match backend {
        DbBackend::MySql => {
            "SELECT username, GROUP_CONCAT(id SEPARATOR ',') AS user_ids FROM user GROUP BY username HAVING COUNT(*) > 1"
        }
        DbBackend::Postgres => {
            "SELECT username, string_agg(CAST(id AS TEXT), ',') AS user_ids FROM \"user\" GROUP BY username HAVING COUNT(*) > 1"
        }
        DbBackend::Sqlite => {
            "SELECT username, group_concat(id, ',') AS user_ids FROM user GROUP BY username HAVING COUNT(*) > 1"
        }
    };
    let duplicate_rows = db
        .query_all(Statement::from_string(backend, duplicate_sql))
        .await?;
    let duplicates = duplicate_rows
        .into_iter()
        .map(|row| {
            let username: String = row.try_get("", "username")?;
            let ids: String = row.try_get("", "user_ids")?;
            Ok(format!(
                "{username:?} (user IDs: [{}])",
                ids.replace(',', ", ")
            ))
        })
        .collect::<Result<Vec<_>, sea_orm::DbErr>>()?;
    anyhow::ensure!(
        duplicates.is_empty(),
        "cannot enforce unique usernames; duplicate accounts found: {}",
        duplicates.join(", ")
    );

    let existing = match backend {
        DbBackend::MySql => {
            let row = db
                .query_one(Statement::from_string(
                    backend,
                    "SELECT MIN(non_unique) AS non_unique, GROUP_CONCAT(column_name ORDER BY seq_in_index SEPARATOR ',') AS columns_in_index FROM information_schema.statistics WHERE table_schema = DATABASE() AND table_name = 'user' AND index_name = 'uq_user_username' GROUP BY index_name",
                ))
                .await?;
            row.map(|row| -> Result<bool, sea_orm::DbErr> {
                let non_unique: i64 = row.try_get("", "non_unique")?;
                let columns: String = row.try_get("", "columns_in_index")?;
                Ok(non_unique == 0 && columns == "username")
            })
            .transpose()?
        }
        DbBackend::Postgres => {
            let row = db
                .query_one(Statement::from_string(
                    backend,
                    "SELECT indexdef FROM pg_indexes WHERE schemaname = current_schema() AND tablename = 'user' AND indexname = 'uq_user_username'",
                ))
                .await?;
            row.map(|row| -> Result<bool, sea_orm::DbErr> {
                let definition: String = row.try_get("", "indexdef")?;
                let normalized = definition.to_lowercase().replace('"', "");
                Ok(
                    normalized.contains("create unique index")
                        && normalized.ends_with("(username)"),
                )
            })
            .transpose()?
        }
        DbBackend::Sqlite => {
            let row = db
                .query_one(Statement::from_string(
                    backend,
                    "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'uq_user_username'",
                ))
                .await?;
            row.map(|row| -> Result<bool, sea_orm::DbErr> {
                let definition: String = row.try_get("", "sql")?;
                let normalized = definition.to_lowercase().replace('"', "");
                Ok(
                    normalized.contains("create unique index")
                        && normalized.ends_with("(username)"),
                )
            })
            .transpose()?
        }
    };
    if let Some(is_correct_unique_index) = existing {
        anyhow::ensure!(
            is_correct_unique_index,
            "index uq_user_username exists but is not a unique index on user.username"
        );
        return Ok(());
    }

    let sql = username_index_sql(backend);
    db.execute(Statement::from_string(backend, sql)).await?;
    Ok(())
}

fn username_index_sql(backend: DbBackend) -> String {
    let mut index = Index::create()
        .name("uq_user_username")
        .table(user::Entity)
        .col(user::Column::Username)
        .unique()
        .to_owned();
    match backend {
        // MySQL has no CREATE INDEX IF NOT EXISTS. Existing installations are
        // checked through information_schema.statistics before reaching here.
        DbBackend::MySql => index.to_string(MysqlQueryBuilder),
        DbBackend::Postgres => index.if_not_exists().to_string(PostgresQueryBuilder),
        DbBackend::Sqlite => index.if_not_exists().to_string(SqliteQueryBuilder),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, Database, EntityTrait, Schema};

    #[test]
    fn mysql_unique_index_sql_does_not_use_unsupported_if_not_exists() {
        let sql = username_index_sql(DbBackend::MySql);
        assert_eq!(
            sql,
            "CREATE UNIQUE INDEX `uq_user_username` ON `user` (`username`)"
        );
        assert!(!sql.contains("IF NOT EXISTS"));
    }

    #[test]
    fn postgres_and_sqlite_index_sql_remain_idempotent() {
        assert_eq!(
            username_index_sql(DbBackend::Postgres),
            "CREATE UNIQUE INDEX IF NOT EXISTS \"uq_user_username\" ON \"user\" (\"username\")"
        );
        assert_eq!(
            username_index_sql(DbBackend::Sqlite),
            "CREATE UNIQUE INDEX IF NOT EXISTS \"uq_user_username\" ON \"user\" (\"username\")"
        );
    }

    async fn database() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let statement = Schema::new(DbBackend::Sqlite)
            .create_table_from_entity(user::Entity)
            .if_not_exists()
            .to_owned();
        db.execute(Statement::from_string(
            DbBackend::Sqlite,
            statement.to_string(SqliteQueryBuilder),
        ))
        .await
        .unwrap();
        db
    }

    fn model(id: u32, username: &str) -> user::ActiveModel {
        use sea_orm::ActiveValue::Set;
        user::ActiveModel {
            id: Set(id),
            username: Set(username.to_owned()),
            password: Set("hash".to_owned()),
            create_time: Set(chrono::Utc::now().naive_utc()),
            enabled: Set(1),
            web_access: Set(0),
            total_bytes_in: Set(0),
            total_bytes_out: Set(0),
            default_bandwidth_limit: Set(0),
        }
    }

    #[tokio::test]
    async fn migration_reports_duplicates_without_changing_rows() {
        let db = database().await;
        model(10, "shared").insert(&db).await.unwrap();
        model(20, "shared").insert(&db).await.unwrap();

        let error = ensure_username_unique(&db, DbBackend::Sqlite)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("shared"), "{error}");
        assert!(error.contains("10") && error.contains("20"), "{error}");
        assert_eq!(user::Entity::find().all(&db).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn migration_creates_an_idempotent_unique_index() {
        let db = database().await;
        ensure_username_unique(&db, DbBackend::Sqlite)
            .await
            .unwrap();
        ensure_username_unique(&db, DbBackend::Sqlite)
            .await
            .unwrap();

        model(10, "shared").insert(&db).await.unwrap();
        let error = model(20, "shared").insert(&db).await.unwrap_err();
        assert!(error.to_string().to_lowercase().contains("unique"));
        assert_eq!(user::Entity::find().all(&db).await.unwrap().len(), 1);
    }
}
