use crate::global::config::GLOBAL_CONFIG;
use crate::global::manager::GLOBAL_MANAGER;
use crate::orm_entity::{
    login_history, operation_log, schema_version, traffic_hourly, tunnel, user,
};
use anyhow::Context;
use chrono::{Duration as ChronoDuration, Utc};
use sea_orm::sea_query::{Index, MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder};
use sea_orm::ActiveValue::{NotSet, Set};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectOptions, ConnectionTrait, Database, DatabaseConnection,
    DbBackend, EntityTrait, QueryFilter, Schema, Statement, TransactionTrait,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, OnceCell};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

mod user_identity;

const CURRENT_SCHEMA_VERSION: i32 = 6;

pub(crate) static GLOBAL_DB_POOL: OnceCell<DatabaseConnection> = OnceCell::const_new();
static TRAFFIC_FLUSHER: OnceCell<(CancellationToken, Mutex<Option<JoinHandle<()>>>)> =
    OnceCell::const_new();
static TRAFFIC_FLUSH_LOCK: Mutex<()> = Mutex::const_new(());

pub(crate) async fn init_database() -> anyhow::Result<()> {
    let mut opt = ConnectOptions::new(&GLOBAL_CONFIG.database_url);
    opt.max_connections(100)
        .min_connections(5)
        .connect_timeout(Duration::from_secs(8))
        .acquire_timeout(Duration::from_secs(8))
        .idle_timeout(Duration::from_secs(8))
        .max_lifetime(Duration::from_secs(8))
        .sqlx_logging(true)
        .sqlx_logging_level(log::LevelFilter::Info);
    // .set_schema_search_path("my_schema"); // Setting default PostgreSQL schema

    // 初始化全局连接池
    GLOBAL_DB_POOL
        .get_or_init(|| async {
            Database::connect(opt)
                .await
                .expect("Database initialization failed")
        })
        .await;
    let db = GLOBAL_DB_POOL.get().unwrap();
    let backend = db.get_database_backend();
    let schema = Schema::new(backend);

    match backend {
        DbBackend::MySql => {
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(user::Entity)
                    .if_not_exists()
                    .to_string(MysqlQueryBuilder),
            ))
            .await?;
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(tunnel::Entity)
                    .if_not_exists()
                    .to_string(MysqlQueryBuilder),
            ))
            .await?;
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(traffic_hourly::Entity)
                    .if_not_exists()
                    .to_string(MysqlQueryBuilder),
            ))
            .await?;
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(login_history::Entity)
                    .if_not_exists()
                    .to_string(MysqlQueryBuilder),
            ))
            .await?;
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(operation_log::Entity)
                    .if_not_exists()
                    .to_string(MysqlQueryBuilder),
            ))
            .await?;
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(schema_version::Entity)
                    .if_not_exists()
                    .to_string(MysqlQueryBuilder),
            ))
            .await?;
        }
        DbBackend::Postgres => {
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(user::Entity)
                    .if_not_exists()
                    .to_string(PostgresQueryBuilder),
            ))
            .await?;
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(tunnel::Entity)
                    .if_not_exists()
                    .to_string(PostgresQueryBuilder),
            ))
            .await?;
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(traffic_hourly::Entity)
                    .if_not_exists()
                    .to_string(PostgresQueryBuilder),
            ))
            .await?;
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(login_history::Entity)
                    .if_not_exists()
                    .to_string(PostgresQueryBuilder),
            ))
            .await?;
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(operation_log::Entity)
                    .if_not_exists()
                    .to_string(PostgresQueryBuilder),
            ))
            .await?;
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(schema_version::Entity)
                    .if_not_exists()
                    .to_string(PostgresQueryBuilder),
            ))
            .await?;
        }
        DbBackend::Sqlite => {
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(user::Entity)
                    .if_not_exists()
                    .to_string(SqliteQueryBuilder),
            ))
            .await?;
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(tunnel::Entity)
                    .if_not_exists()
                    .to_string(SqliteQueryBuilder),
            ))
            .await?;
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(traffic_hourly::Entity)
                    .if_not_exists()
                    .to_string(SqliteQueryBuilder),
            ))
            .await?;
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(login_history::Entity)
                    .if_not_exists()
                    .to_string(SqliteQueryBuilder),
            ))
            .await?;
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(operation_log::Entity)
                    .if_not_exists()
                    .to_string(SqliteQueryBuilder),
            ))
            .await?;
            db.execute(Statement::from_string(
                backend,
                schema
                    .create_table_from_entity(schema_version::Entity)
                    .if_not_exists()
                    .to_string(SqliteQueryBuilder),
            ))
            .await?;
        }
    }

    run_schema_migrations(db, backend).await?;

    Ok(())
}

async fn run_schema_migrations(db: &DatabaseConnection, backend: DbBackend) -> anyhow::Result<()> {
    let version = current_schema_version(db).await?;
    if version > CURRENT_SCHEMA_VERSION {
        anyhow::bail!(
            "database schema version {} is newer than server supported version {}",
            version,
            CURRENT_SCHEMA_VERSION
        );
    }

    if version < 1 {
        ensure_indexes(db, backend).await?;
        ensure_user_columns(db, backend).await?;
        set_schema_version(db, 1).await?;
    }

    if version < 2 {
        ensure_login_history_columns(db, backend).await?;
        set_schema_version(db, 2).await?;
    }

    if version < 3 {
        ensure_total_traffic_columns(db, backend).await?;
        backfill_total_traffic(db, backend).await?;
        set_schema_version(db, 3).await?;
    }

    if version < 4 {
        hash_existing_passwords(db).await?;
        set_schema_version(db, 4).await?;
    }

    if version < 5 {
        user_identity::ensure_username_unique(db, backend).await?;
        set_schema_version(db, 5).await?;
    }

    if version < 6 {
        ensure_bandwidth_limit_columns(db, backend).await?;
        set_schema_version(db, 6).await?;
    }

    Ok(())
}

async fn current_schema_version(db: &DatabaseConnection) -> anyhow::Result<i32> {
    let version = schema_version::Entity::find_by_id(1u32)
        .one(db)
        .await?
        .map(|row| row.version)
        .unwrap_or(0);
    Ok(version)
}

async fn set_schema_version(db: &DatabaseConnection, version: i32) -> anyhow::Result<()> {
    let now = Utc::now().naive_utc();
    if let Some(model) = schema_version::Entity::find_by_id(1u32).one(db).await? {
        let mut active: schema_version::ActiveModel = model.into();
        active.version = Set(version);
        active.updated_at = Set(now);
        active.update(db).await?;
    } else {
        let model = schema_version::ActiveModel {
            id: Set(1),
            version: Set(version),
            updated_at: Set(now),
        };
        model.insert(db).await?;
    }

    Ok(())
}

/// 将历史明文密码一次性升级为 PBKDF2 哈希（已是哈希的跳过，幂等）
async fn hash_existing_passwords(db: &DatabaseConnection) -> anyhow::Result<()> {
    let users = user::Entity::find().all(db).await?;
    for u in users {
        if crate::utils::password::is_hashed(&u.password) {
            continue;
        }
        let hashed = crate::utils::password::hash_password(&u.password)?;
        let mut active: user::ActiveModel = u.into();
        active.password = Set(hashed);
        active.update(db).await?;
    }
    Ok(())
}

async fn ensure_indexes(db: &DatabaseConnection, backend: DbBackend) -> anyhow::Result<()> {
    let traffic_index = Index::create()
        .name("idx_traffic_hourly_user_id_hour")
        .table(traffic_hourly::Entity)
        .col(traffic_hourly::Column::UserId)
        .col(traffic_hourly::Column::Hour)
        .if_not_exists()
        .to_owned();

    let operation_index = Index::create()
        .name("idx_operation_log_created_at")
        .table(operation_log::Entity)
        .col(operation_log::Column::CreatedAt)
        .if_not_exists()
        .to_owned();

    for index in [traffic_index, operation_index] {
        let sql = match backend {
            DbBackend::MySql => index.to_string(MysqlQueryBuilder),
            DbBackend::Postgres => index.to_string(PostgresQueryBuilder),
            DbBackend::Sqlite => index.to_string(SqliteQueryBuilder),
        };
        db.execute(Statement::from_string(backend, sql)).await?;
    }
    Ok(())
}

async fn ensure_user_columns(db: &DatabaseConnection, backend: DbBackend) -> anyhow::Result<()> {
    let columns = match backend {
        DbBackend::MySql => vec![
            "ALTER TABLE user ADD COLUMN enabled TINYINT NOT NULL DEFAULT 1",
            "ALTER TABLE user ADD COLUMN web_access TINYINT NOT NULL DEFAULT 0",
        ],
        DbBackend::Postgres => vec![
            "ALTER TABLE \"user\" ADD COLUMN IF NOT EXISTS enabled SMALLINT NOT NULL DEFAULT 1",
            "ALTER TABLE \"user\" ADD COLUMN IF NOT EXISTS web_access SMALLINT NOT NULL DEFAULT 0",
        ],
        DbBackend::Sqlite => vec![
            "ALTER TABLE user ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1",
            "ALTER TABLE user ADD COLUMN web_access INTEGER NOT NULL DEFAULT 0",
        ],
    };

    for sql in columns {
        if let Err(err) = db.execute(Statement::from_string(backend, sql)).await {
            let msg = err.to_string().to_lowercase();
            if !(msg.contains("duplicate")
                || msg.contains("exists")
                || msg.contains("duplicate column"))
            {
                return Err(err.into());
            }
        }
    }

    Ok(())
}

async fn ensure_login_history_columns(
    db: &DatabaseConnection,
    backend: DbBackend,
) -> anyhow::Result<()> {
    let columns = match backend {
        DbBackend::MySql => vec![
            "ALTER TABLE login_history ADD COLUMN login_source VARCHAR(16) NOT NULL DEFAULT 'client'",
            "ALTER TABLE login_history ADD COLUMN success TINYINT NOT NULL DEFAULT 1",
        ],
        DbBackend::Postgres => vec![
            "ALTER TABLE login_history ADD COLUMN IF NOT EXISTS login_source VARCHAR(16) NOT NULL DEFAULT 'client'",
            "ALTER TABLE login_history ADD COLUMN IF NOT EXISTS success SMALLINT NOT NULL DEFAULT 1",
        ],
        DbBackend::Sqlite => vec![
            "ALTER TABLE login_history ADD COLUMN login_source TEXT NOT NULL DEFAULT 'client'",
            "ALTER TABLE login_history ADD COLUMN success INTEGER NOT NULL DEFAULT 1",
        ],
    };

    for sql in columns {
        if let Err(err) = db.execute(Statement::from_string(backend, sql)).await {
            let msg = err.to_string().to_lowercase();
            if !(msg.contains("duplicate")
                || msg.contains("exists")
                || msg.contains("duplicate column"))
            {
                return Err(err.into());
            }
        }
    }

    Ok(())
}

async fn ensure_total_traffic_columns(
    db: &DatabaseConnection,
    backend: DbBackend,
) -> anyhow::Result<()> {
    let columns = match backend {
        DbBackend::MySql => vec![
            "ALTER TABLE user ADD COLUMN total_bytes_in BIGINT NOT NULL DEFAULT 0",
            "ALTER TABLE user ADD COLUMN total_bytes_out BIGINT NOT NULL DEFAULT 0",
        ],
        DbBackend::Postgres => vec![
            "ALTER TABLE \"user\" ADD COLUMN IF NOT EXISTS total_bytes_in BIGINT NOT NULL DEFAULT 0",
            "ALTER TABLE \"user\" ADD COLUMN IF NOT EXISTS total_bytes_out BIGINT NOT NULL DEFAULT 0",
        ],
        DbBackend::Sqlite => vec![
            "ALTER TABLE user ADD COLUMN total_bytes_in INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE user ADD COLUMN total_bytes_out INTEGER NOT NULL DEFAULT 0",
        ],
    };

    for sql in columns {
        if let Err(err) = db.execute(Statement::from_string(backend, sql)).await {
            let msg = err.to_string().to_lowercase();
            if !(msg.contains("duplicate")
                || msg.contains("exists")
                || msg.contains("duplicate column"))
            {
                return Err(err.into());
            }
        }
    }

    Ok(())
}

async fn ensure_bandwidth_limit_columns(
    db: &DatabaseConnection,
    backend: DbBackend,
) -> anyhow::Result<()> {
    let columns = match backend {
        DbBackend::MySql => vec![
            "ALTER TABLE user ADD COLUMN default_bandwidth_limit INT UNSIGNED NOT NULL DEFAULT 0",
            "ALTER TABLE tunnel ADD COLUMN bandwidth_limit INT UNSIGNED NOT NULL DEFAULT 0",
        ],
        DbBackend::Postgres => vec![
            "ALTER TABLE \"user\" ADD COLUMN IF NOT EXISTS default_bandwidth_limit INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE tunnel ADD COLUMN IF NOT EXISTS bandwidth_limit INTEGER NOT NULL DEFAULT 0",
        ],
        DbBackend::Sqlite => vec![
            "ALTER TABLE user ADD COLUMN default_bandwidth_limit INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE tunnel ADD COLUMN bandwidth_limit INTEGER NOT NULL DEFAULT 0",
        ],
    };

    for sql in columns {
        if let Err(err) = db.execute(Statement::from_string(backend, sql)).await {
            let msg = err.to_string().to_lowercase();
            if !(msg.contains("duplicate")
                || msg.contains("exists")
                || msg.contains("duplicate column"))
            {
                return Err(err.into());
            }
        }
    }

    Ok(())
}

async fn backfill_total_traffic(db: &DatabaseConnection, backend: DbBackend) -> anyhow::Result<()> {
    let sql = match backend {
        DbBackend::MySql => {
            "UPDATE user u SET total_bytes_in = COALESCE((SELECT SUM(t.bytes_in) FROM traffic_hourly t WHERE t.user_id = u.id), 0), total_bytes_out = COALESCE((SELECT SUM(t.bytes_out) FROM traffic_hourly t WHERE t.user_id = u.id), 0)"
        }
        DbBackend::Postgres => {
            "UPDATE \"user\" u SET total_bytes_in = COALESCE((SELECT SUM(t.bytes_in) FROM traffic_hourly t WHERE t.user_id = u.id), 0), total_bytes_out = COALESCE((SELECT SUM(t.bytes_out) FROM traffic_hourly t WHERE t.user_id = u.id), 0)"
        }
        DbBackend::Sqlite => {
            "UPDATE user SET total_bytes_in = COALESCE((SELECT SUM(t.bytes_in) FROM traffic_hourly t WHERE t.user_id = user.id), 0), total_bytes_out = COALESCE((SELECT SUM(t.bytes_out) FROM traffic_hourly t WHERE t.user_id = user.id), 0)"
        }
    };

    db.execute(Statement::from_string(backend, sql)).await?;
    Ok(())
}

pub(crate) async fn start_traffic_flush_loop() {
    TRAFFIC_FLUSHER
        .get_or_init(|| async {
            let cancellation = CancellationToken::new();
            let task_cancellation = cancellation.clone();
            let handle = tokio::spawn(async move {
                traffic_flush_loop(task_cancellation).await;
            });
            (cancellation, Mutex::new(Some(handle)))
        })
        .await;
}

pub(crate) async fn stop_traffic_flush_loop() -> anyhow::Result<()> {
    let Some((cancellation, handle)) = TRAFFIC_FLUSHER.get() else {
        return Ok(());
    };
    cancellation.cancel();
    if let Some(handle) = handle.lock().await.take() {
        handle.await.context("traffic flush task failed to join")?;
    }
    Ok(())
}

/// 每 5 分钟将玩家内存中的流量计数刷入数据库
async fn traffic_flush_loop(cancellation: CancellationToken) {
    loop {
        tokio::select! {
            _ = cancellation.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(300)) => {
                if let Err(err) = flush_traffic_once().await {
                    log::error!("periodic traffic flush failed: {err:#}");
                }
                if let Some(db) = GLOBAL_DB_POOL.get() {
                    purge_expired_records(db).await;
                }
            }
        }
    }
}

pub(crate) async fn flush_traffic_once() -> anyhow::Result<()> {
    let _flush_guard = TRAFFIC_FLUSH_LOCK.lock().await;
    let db = GLOBAL_DB_POOL
        .get()
        .context("database pool is not initialized")?;
    let hour = Utc::now().format("%Y-%m-%d %H").to_string();

    // Clone all player handles before awaiting so no DashMap references survive
    // into asynchronous work.
    let players = GLOBAL_MANAGER
        .player_manager
        .player_map
        .iter()
        .map(|entry| (*entry.key(), entry.value().clone()))
        .collect::<Vec<_>>();

    let mut failures = Vec::new();
    for (player_id, player) in players {
        if let Err(err) = persist_player_traffic(db, player_id, player, &hour).await {
            failures.push(format!("user_id={player_id}: {err:#}"));
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("traffic flush failed for {}", failures.join("; "))
    }
}

async fn persist_player_traffic(
    db: &DatabaseConnection,
    player_id: u32,
    player: Arc<tokio::sync::RwLock<crate::player::Player>>,
    hour: &str,
) -> anyhow::Result<()> {
    let (rx, tx) = {
        let player = player.read().await;
        player.take_traffic()
    };
    if rx == 0 && tx == 0 {
        return Ok(());
    }

    let save_result = async {
        let rx = i64::try_from(rx).context("inbound traffic exceeds database integer range")?;
        let tx = i64::try_from(tx).context("outbound traffic exceeds database integer range")?;
        let txn = db.begin().await?;

        let existing = traffic_hourly::Entity::find()
            .filter(traffic_hourly::Column::UserId.eq(player_id))
            .filter(traffic_hourly::Column::Hour.eq(hour))
            .one(&txn)
            .await?;

        if let Some(model) = existing {
            let mut active: traffic_hourly::ActiveModel = model.into();
            active.bytes_in = Set(active
                .bytes_in
                .unwrap()
                .checked_add(rx)
                .context("hourly inbound traffic overflow")?);
            active.bytes_out = Set(active
                .bytes_out
                .unwrap()
                .checked_add(tx)
                .context("hourly outbound traffic overflow")?);
            active.update(&txn).await?;
        } else {
            let new_row = traffic_hourly::ActiveModel {
                id: NotSet,
                user_id: Set(player_id),
                bytes_in: Set(rx),
                bytes_out: Set(tx),
                hour: Set(hour.to_owned()),
            };
            new_row.insert(&txn).await?;
        }

        if let Some(model) = user::Entity::find_by_id(player_id).one(&txn).await? {
            let mut active: user::ActiveModel = model.into();
            active.total_bytes_in = Set(active
                .total_bytes_in
                .unwrap()
                .checked_add(rx)
                .context("total inbound traffic overflow")?);
            active.total_bytes_out = Set(active
                .total_bytes_out
                .unwrap()
                .checked_add(tx)
                .context("total outbound traffic overflow")?);
            active.update(&txn).await?;
        }

        txn.commit().await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;

    if let Err(err) = save_result {
        player.read().await.add_traffic(rx, tx);
        return Err(err)
            .with_context(|| format!("failed to persist traffic counters (rx={rx}, tx={tx})"));
    }
    Ok(())
}

const LOGIN_HISTORY_KEEP_DAYS: i64 = 90;
const OPERATION_LOG_KEEP_DAYS: i64 = 180;
const TRAFFIC_HOURLY_KEEP_DAYS: i64 = 90;

async fn purge_expired_records(db: &DatabaseConnection) {
    let now = Utc::now();
    let login_cutoff = (now - ChronoDuration::days(LOGIN_HISTORY_KEEP_DAYS)).naive_utc();
    let operation_cutoff = (now - ChronoDuration::days(OPERATION_LOG_KEEP_DAYS)).naive_utc();
    let traffic_cutoff = (now - ChronoDuration::days(TRAFFIC_HOURLY_KEEP_DAYS))
        .format("%Y-%m-%d %H")
        .to_string();

    match login_history::Entity::delete_many()
        .filter(login_history::Column::LoginTime.lt(login_cutoff))
        .exec(db)
        .await
    {
        Ok(res) if res.rows_affected > 0 => {
            log::info!("purged {} login_history rows", res.rows_affected);
        }
        Err(err) => log::error!("purge login_history failed: {err}"),
        _ => {}
    }

    match operation_log::Entity::delete_many()
        .filter(operation_log::Column::CreatedAt.lt(operation_cutoff))
        .exec(db)
        .await
    {
        Ok(res) if res.rows_affected > 0 => {
            log::info!("purged {} operation_log rows", res.rows_affected);
        }
        Err(err) => log::error!("purge operation_log failed: {err}"),
        _ => {}
    }

    match traffic_hourly::Entity::delete_many()
        .filter(traffic_hourly::Column::Hour.lt(traffic_cutoff))
        .exec(db)
        .await
    {
        Ok(res) if res.rows_affected > 0 => {
            log::info!("purged {} traffic_hourly rows", res.rows_affected);
        }
        Err(err) => log::error!("purge traffic_hourly failed: {err}"),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_transaction_restores_taken_traffic_counters() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let player = crate::player::Player::new(42);
        player.read().await.add_traffic(123, 456);

        let error = persist_player_traffic(&db, 42, player.clone(), "2026-01-02 03")
            .await
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("failed to persist traffic counters"));
        assert_eq!(player.read().await.get_traffic(), (123, 456));
    }
}
