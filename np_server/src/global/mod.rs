use crate::global::config::GLOBAL_CONFIG;
use crate::global::database::{
    flush_traffic_once, init_database, start_traffic_flush_loop, stop_traffic_flush_loop,
};
use crate::global::logger::init_logger;
use crate::global::manager::player::start_transport_idle_cleanup_loop;
use crate::global::manager::GLOBAL_MANAGER;

pub mod config;
pub mod database;
pub mod forward_rule;
pub mod logger;
pub mod manager;
pub mod opts;
pub(crate) mod system_monitor;

pub(crate) use database::GLOBAL_DB_POOL;

pub(crate) async fn init_global() -> anyhow::Result<()> {
    np_base::net::limit::set_max_inflight_connections(GLOBAL_CONFIG.max_inflight_connections);

    init_logger()?;
    init_database().await?;

    // 加载所有通道信息
    GLOBAL_MANAGER.tunnel_manager.load_all_tunnel().await?;

    // 加载所有的玩家信息
    GLOBAL_MANAGER.player_manager.load_all_player().await?;

    GLOBAL_MANAGER.proxy_manager.sync_tunnels().await;

    // 后台采样 CPU / 内存，避免仪表盘请求扫全部进程
    system_monitor::start();

    // 启动流量定期刷库任务
    start_traffic_flush_loop().await;

    // 启动转发连接空闲清理任务
    start_transport_idle_cleanup_loop();

    Ok(())
}

/// Stop background flushing and all traffic producers, then persist the final
/// in-memory counters before the process is allowed to exit successfully.
pub(crate) async fn shutdown_global() -> anyhow::Result<()> {
    let mut failures = Vec::new();

    if let Err(err) = stop_traffic_flush_loop().await {
        log::error!("failed to stop traffic flusher cleanly: {err:#}");
        failures.push(format!("traffic flusher shutdown: {err:#}"));
    }

    GLOBAL_MANAGER.proxy_manager.shutdown().await;
    GLOBAL_MANAGER.player_manager.shutdown().await;

    if let Err(err) = flush_traffic_once().await {
        log::error!("final traffic flush failed: {err:#}");
        failures.push(format!("final traffic flush: {err:#}"));
    }

    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("server shutdown was not clean: {}", failures.join("; "))
    }
}
