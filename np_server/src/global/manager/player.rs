use crate::global::manager::proxy::ProxyManager;
use crate::global::GLOBAL_DB_POOL;
use crate::orm_entity::prelude::User;
use crate::orm_entity::user;
use crate::player::{Player, PlayerId};
use crate::utils::str::{is_valid_password, is_valid_username};
use chrono::Utc;
use dashmap::DashMap;
use sea_orm::sea_query::Expr;
use sea_orm::ActiveValue::Set;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::global::manager::GLOBAL_MANAGER;
use std::time::Duration;
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedRwLockReadGuard, RwLock};

pub struct PlayerManager {
    pub(crate) player_map: DashMap<PlayerId, Arc<RwLock<Player>>>,
    account_locks: DashMap<PlayerId, Arc<Mutex<()>>>,
    username_lock: Mutex<()>,
    login_gate: Arc<RwLock<()>>,
    shutting_down: AtomicBool,
}

impl PlayerManager {
    pub(crate) fn new() -> PlayerManager {
        PlayerManager {
            player_map: DashMap::new(),
            account_locks: DashMap::new(),
            username_lock: Mutex::new(()),
            login_gate: Arc::new(RwLock::new(())),
            shutting_down: AtomicBool::new(false),
        }
    }

    pub(crate) async fn account_lock(&self, player_id: PlayerId) -> OwnedMutexGuard<()> {
        let lock = self
            .account_locks
            .entry(player_id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        lock.lock_owned().await
    }

    /// Reserve a short final login commit section. Shutdown takes the write side,
    /// so a login either commits before shutdown starts or observes shutdown.
    pub(crate) async fn login_commit_guard(&self) -> Option<OwnedRwLockReadGuard<()>> {
        let guard = self.login_gate.clone().read_owned().await;
        (!self.shutting_down.load(Ordering::Acquire)).then_some(guard)
    }

    pub(crate) async fn shutdown(&self) {
        let shutdown_guard = self.login_gate.clone().write_owned().await;
        self.shutting_down.store(true, Ordering::Release);
        drop(shutdown_guard);

        let players = self
            .player_map
            .iter()
            .map(|entry| entry.value().clone())
            .collect::<Vec<_>>();
        for player in players {
            player.write().await.kick_offline("server shutdown");
        }
    }

    pub async fn load_all_player(&self) -> anyhow::Result<()> {
        let users = User::find().all(GLOBAL_DB_POOL.get().unwrap()).await?;
        for user in users {
            self.create_player(user.id);
        }
        Ok(())
    }

    /// 纯 DashMap 查询，无需 async。
    pub fn contain(&self, player_id: PlayerId) -> bool {
        self.player_map.contains_key(&player_id)
    }

    /// 纯 DashMap 查询，无需 async。
    pub fn get_player(&self, player_id: PlayerId) -> Option<Arc<RwLock<Player>>> {
        self.player_map.get(&player_id).map(|r| r.clone())
    }

    pub async fn get_player_by_transport_token(&self, token: &str) -> Option<Arc<RwLock<Player>>> {
        if token.is_empty() {
            return None;
        }

        let players = self
            .player_map
            .iter()
            .map(|entry| entry.value().clone())
            .collect::<Vec<_>>();

        for player in players {
            if player.read().await.is_valid_transport_token(token) {
                return Some(player);
            }
        }

        None
    }

    /// 纯 DashMap 插入，无需 async。
    pub fn create_player(&self, player_id: PlayerId) -> Arc<RwLock<Player>> {
        let player = Player::new(player_id);
        self.player_map.insert(player_id, player.clone());
        player
    }

    /// 删除玩家
    pub async fn delete_player(&self, player_id: u32) -> anyhow::Result<()> {
        let player_tunnels: Vec<_> = GLOBAL_MANAGER
            .tunnel_manager
            .tunnels
            .read()
            .await
            .iter()
            .filter_map(|x| {
                if x.sender == player_id || x.receiver == player_id {
                    Some(x.id)
                } else {
                    None
                }
            })
            .collect();

        for tunnel_id in player_tunnels {
            GLOBAL_MANAGER
                .tunnel_manager
                .delete_tunnel(tunnel_id)
                .await?;
        }

        let _account_guard = self.account_lock(player_id).await;
        let db = GLOBAL_DB_POOL.get().unwrap();
        let rows_affected = User::delete_by_id(player_id).exec(db).await?.rows_affected;
        anyhow::ensure!(
            rows_affected == 1,
            "delete_player: rows_affected = {}",
            rows_affected
        );

        // DashMap::remove: O(1)，只锁对应 shard，无需遍历
        if let Some((_, player)) = self.player_map.remove(&player_id) {
            player.write().await.close_session();
        }

        Ok(())
    }

    /// 新加玩家
    pub async fn add_player(
        &self,
        username: &str,
        password: &str,
        default_bandwidth_limit: u32,
    ) -> anyhow::Result<(i32, String)> {
        if !is_valid_username(username) || !is_valid_password(password) {
            return Ok((-1, "usernames may not exceed 30 characters, and passwords may not exceed 15 characters.".into()));
        }

        // Serialize same-process add/rename name checks; the DB unique index
        // remains authoritative across processes.
        let _username_guard = self.username_lock.lock().await;
        if User::find()
            .filter(user::Column::Username.eq(username))
            .one(GLOBAL_DB_POOL.get().unwrap())
            .await?
            .is_some()
        {
            return Ok((-2, "user already exists".into()));
        }

        let mut count = 0;
        loop {
            count += 1;
            if count > 10000 {
                return Ok((-3, "too many cycles".into()));
            }

            let id: u32 = rand::random_range(10000000..99999999);
            if self.contain(id) {
                continue;
            }

            let new_user = user::ActiveModel {
                id: Set(id),
                username: Set(username.to_owned()),
                password: Set(crate::utils::password::hash_password(password)?),
                create_time: Set(Utc::now().naive_utc()),
                enabled: Set(1),
                web_access: Set(0),
                total_bytes_in: Set(0),
                total_bytes_out: Set(0),
                default_bandwidth_limit: Set(default_bandwidth_limit),
            };

            match new_user.insert(GLOBAL_DB_POOL.get().unwrap()).await {
                Ok(_) => {}
                Err(error) if is_username_unique_violation(&error) => {
                    return Ok((-2, "user already exists".into()));
                }
                Err(error) if is_unique_violation(&error) => continue,
                Err(error) => return Err(error.into()),
            }
            self.create_player(id);
            return Ok((0, "".into()));
        }
    }

    /// 修改玩家用户名
    pub async fn rename_player(&self, player_id: u32, username: &str) -> anyhow::Result<()> {
        anyhow::ensure!(is_valid_username(username), "username format error");

        let _username_guard = self.username_lock.lock().await;
        let _account_guard = self.account_lock(player_id).await;

        if let Some(existing_user) = User::find()
            .filter(user::Column::Username.eq(username))
            .one(GLOBAL_DB_POOL.get().unwrap())
            .await?
        {
            anyhow::ensure!(existing_user.id == player_id, "user already exists");
        }

        let user = User::find_by_id(player_id)
            .one(GLOBAL_DB_POOL.get().unwrap())
            .await?;
        anyhow::ensure!(user.is_some(), "can't find user: {}", player_id);

        let result = User::update_many()
            .col_expr(user::Column::Username, Expr::value(username.to_owned()))
            .filter(user::Column::Id.eq(player_id))
            .exec(GLOBAL_DB_POOL.get().unwrap())
            .await;
        match result {
            Ok(result) => {
                anyhow::ensure!(result.rows_affected == 1, "can't find user: {}", player_id)
            }
            Err(error) if is_username_unique_violation(&error) => {
                anyhow::bail!("user already exists")
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    /// 重置玩家密码
    pub async fn reset_player_password(
        &self,
        player_id: u32,
        password: &str,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(is_valid_password(password), "password format error");

        let _account_guard = self.account_lock(player_id).await;

        let user = User::find_by_id(player_id)
            .one(GLOBAL_DB_POOL.get().unwrap())
            .await?;
        anyhow::ensure!(user.is_some(), "can't find user: {}", player_id);

        let hash = crate::utils::password::hash_password(password)?;
        let result = User::update_many()
            .col_expr(user::Column::Password, Expr::value(hash))
            .col_expr(user::Column::WebAccess, Expr::value(0))
            .filter(user::Column::Id.eq(player_id))
            .exec(GLOBAL_DB_POOL.get().unwrap())
            .await?;
        anyhow::ensure!(result.rows_affected == 1, "can't find user: {}", player_id);
        if let Some(player) = self.get_player(player_id) {
            player.write().await.kick_offline("password reset");
        }
        Ok(())
    }

    /// 修改玩家启用状态
    pub async fn update_player_status(&self, player_id: u32, enabled: u8) -> anyhow::Result<()> {
        let _account_guard = self.account_lock(player_id).await;
        let result = User::update_many()
            .col_expr(user::Column::Enabled, Expr::value(enabled))
            .filter(user::Column::Id.eq(player_id))
            .exec(GLOBAL_DB_POOL.get().unwrap())
            .await?;
        anyhow::ensure!(result.rows_affected == 1, "can't find user: {}", player_id);

        if enabled == 0 {
            if let Some(player) = self.get_player(player_id) {
                player.write().await.kick_offline("account disabled");
            }
        }

        Ok(())
    }

    /// 修改玩家新建隧道的默认带宽限速（KiB/s），已有隧道不受影响
    pub async fn update_player_default_bandwidth_limit(
        &self,
        player_id: u32,
        default_bandwidth_limit: u32,
    ) -> anyhow::Result<()> {
        let result = User::update_many()
            .col_expr(
                user::Column::DefaultBandwidthLimit,
                Expr::value(default_bandwidth_limit),
            )
            .filter(user::Column::Id.eq(player_id))
            .exec(GLOBAL_DB_POOL.get().unwrap())
            .await?;
        anyhow::ensure!(result.rows_affected == 1, "can't find user: {}", player_id);
        Ok(())
    }

    /// 玩家新建隧道的默认带宽限速，玩家不存在时为不限速
    pub async fn default_bandwidth_limit(&self, player_id: PlayerId) -> anyhow::Result<u32> {
        if player_id == 0 {
            return Ok(0);
        }
        Ok(User::find_by_id(player_id)
            .one(GLOBAL_DB_POOL.get().unwrap())
            .await?
            .map_or(0, |user| user.default_bandwidth_limit))
    }

    /// 修改玩家后台访问权限
    pub async fn update_player_web_access(
        &self,
        player_id: u32,
        web_access: u8,
    ) -> anyhow::Result<()> {
        let result = User::update_many()
            .col_expr(user::Column::WebAccess, Expr::value(web_access))
            .filter(user::Column::Id.eq(player_id))
            .exec(GLOBAL_DB_POOL.get().unwrap())
            .await?;
        anyhow::ensure!(result.rows_affected == 1, "can't find user: {}", player_id);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_rejects_later_login_commits() {
        let manager = PlayerManager::new();
        manager.shutdown().await;
        assert!(manager.login_commit_guard().await.is_none());
    }
}

fn is_unique_violation(error: &sea_orm::DbErr) -> bool {
    let message = error.to_string().to_lowercase();
    message.contains("unique constraint")
        || message.contains("duplicate key")
        || message.contains("duplicate entry")
        || message.contains("is not unique")
}

fn is_username_unique_violation(error: &sea_orm::DbErr) -> bool {
    let message = error.to_string().to_lowercase();
    is_unique_violation(error)
        && (message.contains("username") || message.contains("uq_user_username"))
}

pub(crate) fn start_transport_idle_cleanup_loop() {
    tokio::spawn(async move {
        /// 控制连接空闲超时时间（秒），超过该时间未收到客户端消息则踢下线
        const SESSION_IDLE_TIMEOUT_SECS: i64 = 180;

        loop {
            tokio::time::sleep(Duration::from_secs(10)).await;
            let now = Utc::now().timestamp();
            let players: Vec<Arc<RwLock<Player>>> = GLOBAL_MANAGER
                .player_manager
                .player_map
                .iter()
                .map(|entry| entry.value().clone())
                .collect::<Vec<_>>();

            for player in players {
                let (online, has_forward, has_failed, control_idle) = {
                    let p = player.read().await;
                    let online = p.is_online();
                    if !online {
                        (false, false, false, false)
                    } else {
                        let control_idle = p.get_last_recv_time() > 0
                            && now.saturating_sub(p.get_last_recv_time())
                                >= SESSION_IDLE_TIMEOUT_SECS;
                        (
                            true,
                            p.has_forward_connections(),
                            p.has_failed_forward_sessions(),
                            control_idle,
                        )
                    }
                };
                if !online {
                    continue;
                }

                // 没有转发连接、失败标记且控制连接仍活跃时，不拿写锁。
                if !has_forward && !has_failed && !control_idle {
                    continue;
                }

                let failed_sessions = {
                    let mut p = player.write().await;
                    p.purge_failed_forward_sessions(now);
                    let failed_sessions = if has_forward {
                        p.close_idle_forward_connections(now)
                    } else {
                        Vec::new()
                    };
                    if p.is_online()
                        && p.get_last_recv_time() > 0
                        && now.saturating_sub(p.get_last_recv_time()) >= SESSION_IDLE_TIMEOUT_SECS
                    {
                        p.kick_offline("session idle timeout");
                    }
                    failed_sessions
                };
                ProxyManager::fail_forward_sessions(failed_sessions).await;
            }
        }
    });
}
