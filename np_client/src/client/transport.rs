//! 客户端统一传输层。
//!
//! 所有协议（TCP、KCP、WS、QUIC）共享同一套连接池逻辑。
//! 当 `max_forward_paths == 0` 时不创建转发连接，所有代理消息回退到控制连接——
//! 等价于传统单连接模式。

use bytes::Bytes;
use dashmap::DashMap;
use log::{debug, info, warn};
use np_proto::client_server::BindTransportReq;
use np_proto::generic;
use np_proto::message_map::{get_message_size, MessageType};
use np_proto::utils::message_bridge;
use np_proto::utils::message_bridge::ProxySessionKey;
use np_proto::utils::transport::TRANSPORT_CONNECTION_TYPE_FORWARD;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, WriteHalf};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::time::{sleep, timeout};

use super::io::{
    package_and_send_message, package_and_send_message_checked, read_transport_events,
};
use super::now_secs;

#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;

pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

// ─── 事件类型 ──────────────────────────────────────────────────────────────────

/// 从任意传输路径收到的一帧协议消息。
///
/// `path_id = None` 表示来自控制连接；`Some(id)` 表示来自转发路径。
pub struct IncomingFrame {
    pub path_id: Option<u64>,
    pub frame: Bytes,
}

/// 传输层读取任务发送给客户端会话的事件。
pub enum TransportEvent {
    /// 收到一帧完整的协议消息。
    Frame(IncomingFrame),
    /// 某条传输路径关闭或读取出错。
    Closed {
        path_id: Option<u64>,
        reason: String,
    },
    /// 转发失败必须终止相应字节流，不能静默丢包后继续迁移。
    ProxyFailed {
        key: ProxySessionKey,
        reason: String,
    },
}

// ─── 类型别名 ──────────────────────────────────────────────────────────────────

/// 创建新转发连接/流的工厂闭包。
///
/// 这是依赖注入点：TCP/KCP/WS 提供建立新连接的闭包；
/// QUIC 提供在同一连接上打开新双向流的闭包。
pub type ConnectFuture<S> = Pin<Box<dyn Future<Output = anyhow::Result<S>> + Send>>;
pub type ForwardConnector<S> = Arc<dyn Fn() -> ConnectFuture<S> + Send + Sync>;

// ─── PooledForwardPath ─────────────────────────────────────────────────────────

/// 一条转发路径（物理连接或 QUIC 流）。
pub struct PooledForwardPath<S>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    /// 客户端分配的唯一连接 ID，上报给服务端用于绑定。
    pub connection_id: u64,
    /// 该路径的写半边，用于发送代理数据。
    pub writer: Arc<Mutex<WriteHalf<S>>>,
    /// 绑定到该路径的活跃代理会话数。
    pub active_sessions: AtomicUsize,
    /// 正在发送但未完成的字节数，用于负载均衡。
    pub inflight_bytes: AtomicUsize,
    /// 最后一次使用时间（Unix 秒），用于空闲超时判断。
    pub last_used_secs: AtomicU64,
    /// 最后一次收到数据的时间（Unix 秒），用于 ping/pong 检活。
    pub last_recv_secs: Arc<AtomicU64>,
    closed: AtomicBool,
    /// 该路径的读取任务。移除路径时 abort，避免任务继续占着读半边。
    read_task: StdMutex<Option<tokio::task::JoinHandle<anyhow::Result<()>>>>,
}

impl<S> Drop for PooledForwardPath<S>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    fn drop(&mut self) {
        if let Ok(mut guard) = self.read_task.lock() {
            if let Some(task) = guard.take() {
                task.abort();
            }
        }
    }
}

impl<S> PooledForwardPath<S>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    /// 计算负载评分，用于最小负载选路。
    /// 主维度：活跃会话数；次维度：在途字节数。
    fn load_score(&self) -> usize {
        self.active_sessions
            .load(Ordering::Relaxed)
            .saturating_mul(1_000_000)
            .saturating_add(self.inflight_bytes.load(Ordering::Relaxed))
    }

    fn bind_session(&self) {
        self.active_sessions.fetch_add(1, Ordering::Relaxed);
        self.last_used_secs.store(now_secs(), Ordering::Relaxed);
    }

    fn unbind_session(&self) {
        let _ = self
            .active_sessions
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(1))
            });
        self.last_used_secs.store(now_secs(), Ordering::Relaxed);
    }
}

// ─── PooledTransportState ──────────────────────────────────────────────────────

/// 连接池传输层的共享状态。
///
/// 控制连接独立管理（不进池、不回收）。
/// 转发路径按需创建、空闲回收。
pub struct PooledTransportState<S>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    /// 控制连接的写半边（登录、心跳、隧道管理、代理回退）。
    pub control_writer: Arc<Mutex<WriteHalf<S>>>,
    /// 创建新转发连接/流的工厂闭包。
    pub connector: ForwardConnector<S>,
    /// 所有读取任务共享的事件通道发送端。
    pub event_tx: mpsc::UnboundedSender<TransportEvent>,
    /// 登录后服务端下发的临时令牌，转发连接凭此绑定。
    pub token: Mutex<String>,
    /// 服务端协商后的最大转发路径数，0 = 禁用连接池。
    pub max_forward_paths: AtomicU32,
    /// 与服务端协商后的最小保持连接数。
    pub min_forward_paths: AtomicU32,
    /// 转发路径空闲超时时间（秒）。
    pub idle_timeout_secs: AtomicU32,
    /// 对端已明确协商支持通过控制连接同步路径关闭。
    support_transport_close: AtomicBool,
    /// 创建新转发路径时的互斥锁，防止并发超出上限。
    pub forward_path_create_lock: Arc<Mutex<()>>,
    /// 单调递增的连接 ID 计数器。
    pub next_connection_id: AtomicU64,
    /// 绑定表和路径计数在同一短临界区中更新，不跨 await 持锁。
    pub session_paths: StdMutex<HashMap<ProxySessionKey, Arc<PooledForwardPath<S>>>>,
    failed_sessions: StdMutex<HashSet<ProxySessionKey>>,
    /// 连接 ID → 转发路径的索引表。
    pub forward_paths: DashMap<u64, Arc<PooledForwardPath<S>>>,
    /// 通知空闲清理任务立即退出，避免会话结束后再占住传输状态。
    shutdown_tx: watch::Sender<bool>,
}

impl<S> PooledTransportState<S>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    /// 根据服务端登录响应配置传输参数。
    pub async fn configure_from_login(
        &self,
        token: String,
        max_forward_paths: u32,
        min_forward_paths: u32,
        idle_timeout_secs: u32,
        support_transport_close: bool,
    ) {
        self.max_forward_paths
            .store(max_forward_paths, Ordering::Relaxed);
        self.idle_timeout_secs
            .store(idle_timeout_secs, Ordering::Relaxed);
        // 旧服务端回复 0；遵循确认值，避免旧端回收、客户端重建的循环。
        self.min_forward_paths
            .store(min_forward_paths.min(max_forward_paths), Ordering::Relaxed);
        self.support_transport_close
            .store(support_transport_close, Ordering::Relaxed);
        let mut guard = self.token.lock().await;
        *guard = token;
        info!(
            "transport pool configured: max_forward_paths={}, min_forward_paths={}, idle_timeout_secs={}",
            max_forward_paths,
            self.min_forward_paths.load(Ordering::Relaxed),
            idle_timeout_secs,
        );
    }

    /// 通过控制连接发送控制消息（登录、心跳、隧道管理）。
    pub async fn send_control_message(
        &self,
        serial: i32,
        message: &MessageType,
    ) -> anyhow::Result<()> {
        let result = package_and_send_message(self.control_writer.clone(), serial, message).await;
        if let Err(err) = &result {
            let _ = self.event_tx.send(TransportEvent::Closed {
                path_id: None,
                reason: err.to_string(),
            });
        }
        result
    }

    /// 发送代理消息，优先路由到转发路径。
    ///
    /// 以下情况回退到控制连接：
    /// - 连接池禁用（max == 0）
    /// - 令牌为空（尚未登录）
    /// - 消息无 session_id（非代理消息）
    pub async fn send_proxy_message(
        self: &Arc<Self>,
        serial: i32,
        message: &MessageType,
    ) -> anyhow::Result<()> {
        let Some(key) = message_bridge::pb_proxy_session_key(message) else {
            return self.send_control_message(serial, message).await;
        };
        anyhow::ensure!(!*self.shutdown_tx.borrow(), "transport is shutting down");
        let disconnect = message_bridge::pb_proxy_is_disconnect(message);
        if disconnect {
            self.failed_sessions.lock().unwrap().remove(&key);
            if self.session_paths.lock().unwrap().get(&key).is_none() {
                // 未绑定/失败的会话断开不应为了发送 FIN 再创建一条转发连接。
                return self.send_control_message(serial, message).await;
            }
        } else if self.failed_sessions.lock().unwrap().contains(&key) {
            anyhow::bail!("proxy session {key} has failed");
        }

        let path = match self.get_or_create_forward_path(key).await {
            Ok(path) => path,
            Err(err) => {
                self.fail_session(key, err.to_string());
                return Err(err);
            }
        };
        let Some(path) = path else {
            return self.send_control_message(serial, message).await;
        };
        if path.closed.load(Ordering::Acquire) {
            self.fail_session(key, "forward transport closed".into());
            anyhow::bail!("forward transport closed");
        }
        let message_size = get_message_size(message) + 13;
        let mut write_guard =
            PathWriteGuard::new(path.clone(), message_size, self.event_tx.clone());
        let result = package_and_send_message_checked(
            path.writer.clone(),
            serial,
            message,
            Some(&path.closed),
        )
        .await;
        write_guard.complete = result.is_ok();
        drop(write_guard);
        path.last_used_secs.store(now_secs(), Ordering::Relaxed);
        if result.is_err() {
            self.remove_forward_path(path.connection_id, "write failed")
                .await;
        }
        if disconnect {
            self.unbind_session_path(key);
        }
        result
    }

    fn fail_session(&self, key: ProxySessionKey, reason: String) {
        if !*self.shutdown_tx.borrow() && self.failed_sessions.lock().unwrap().insert(key) {
            let _ = self
                .event_tx
                .send(TransportEvent::ProxyFailed { key, reason });
        }
    }

    /// 将收到的消息绑定到其来源路径，用于回复路由。
    pub fn bind_incoming_message_path(&self, message: &MessageType, path_id: Option<u64>) {
        let Some(key) = message_bridge::pb_proxy_session_key(message) else {
            return;
        };
        if message_bridge::pb_proxy_is_disconnect(message) {
            self.unbind_session_path(key);
            return;
        }
        if self.failed_sessions.lock().unwrap().contains(&key) {
            return;
        }
        let Some(path_id) = path_id else {
            return;
        };
        if let Some(path) = self.forward_paths.get(&path_id).map(|p| p.clone()) {
            self.bind_session_path(key, path);
        }
    }

    fn bind_session_path(&self, key: ProxySessionKey, path: Arc<PooledForwardPath<S>>) -> bool {
        let mut routes = self.session_paths.lock().unwrap();
        if path.closed.load(Ordering::Acquire) {
            return false;
        }
        if routes
            .get(&key)
            .is_some_and(|old| old.connection_id == path.connection_id)
        {
            return true;
        }
        if let Some(old) = routes.insert(key, path.clone()) {
            old.unbind_session();
        }
        path.bind_session();
        true
    }

    fn bind_available_path(&self, key: ProxySessionKey) -> Option<Arc<PooledForwardPath<S>>> {
        loop {
            let path = self.select_least_loaded_path()?;
            if self.bind_session_path(key, path.clone()) {
                return Some(path);
            }
        }
    }

    /// 预创建转发路径到 `min_forward_paths` 数量，减少首次请求延迟。
    pub async fn warm_up(&self) {
        let min = self.min_forward_paths.load(Ordering::Relaxed) as usize;
        if min == 0 {
            return;
        }

        let token = self.token.lock().await.clone();
        if token.is_empty() {
            debug!("warm-up skipped: token is empty");
            return;
        }

        let _guard = self.forward_path_create_lock.lock().await;
        let initial_path_count = self.forward_paths.len();
        while !*self.shutdown_tx.borrow() && self.forward_paths.len() < min {
            match self.open_forward_path(token.clone()).await {
                Ok(_) => {}
                Err(e) => {
                    warn!("warm-up failed: {}", e);
                    break;
                }
            }
        }
        let path_count = self.forward_paths.len();
        if path_count != initial_path_count {
            info!("warm-up complete: {} forward paths ready", path_count);
        }
    }

    /// 移除指定转发路径（路径关闭或出错时调用）。
    pub async fn remove_forward_path(&self, connection_id: u64, reason: &str) {
        self.remove_forward_path_inner(connection_id, reason, true)
            .await;
    }

    async fn remove_forward_path_inner(&self, connection_id: u64, reason: &str, notify_peer: bool) {
        if let Some((_, path)) = self.forward_paths.remove(&connection_id) {
            path.closed.store(true, Ordering::Release);
            let mut failed = Vec::new();
            {
                let mut routes = self.session_paths.lock().unwrap();
                routes.retain(|key, bound| {
                    if bound.connection_id != connection_id {
                        return true;
                    }
                    bound.unbind_session();
                    failed.push(*key);
                    false
                });
            }
            for key in failed {
                self.fail_session(key, reason.into());
            }
            info!(
                "forward path removed ({reason}): connection_id={}, remaining={}",
                connection_id,
                self.forward_paths.len()
            );
            if notify_peer
                && self.support_transport_close.load(Ordering::Relaxed)
                && !*self.shutdown_tx.borrow()
            {
                // KCP 的 shutdown 不发送流结束信号，不能仅靠数据路径的 EOF 同步回收。
                let _ = self
                    .send_control_message(
                        0,
                        &MessageType::GenericTransportClosedNtf(generic::TransportClosedNtf {
                            connection_id,
                            reason: reason.into(),
                        }),
                    )
                    .await;
            }
            stop_forward_path(path).await;
        }
    }

    /// 关闭全部转发路径和控制连接写半边。
    pub async fn shutdown(self: &Arc<Self>) {
        let ids: Vec<u64> = self
            .forward_paths
            .iter()
            .map(|entry| *entry.key())
            .collect();
        let mut closing = tokio::task::JoinSet::new();
        for connection_id in ids {
            let state = self.clone();
            closing.spawn(async move {
                state.remove_forward_path(connection_id, "shutdown").await;
            });
        }
        while closing.join_next().await.is_some() {}
        let _ = timeout(SHUTDOWN_TIMEOUT, async {
            self.control_writer.lock().await.shutdown().await
        })
        .await;
    }

    /// 启动后台任务，定期清理空闲转发路径。
    ///
    /// `shutdown` 被置位，或本任务成为 state 的唯一持有者时退出。
    pub fn start_idle_cleanup(state: Arc<Self>) -> tokio::task::JoinHandle<()> {
        let mut shutdown_rx = state.shutdown_tx.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = sleep(Duration::from_secs(5)) => {}
                    result = shutdown_rx.changed() => {
                        if result.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                }
                if *shutdown_rx.borrow() || Arc::strong_count(&state) <= 1 {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = shutdown_rx.wait_for(|stop| *stop) => break,
                    _ = async {
                        state.ping_idle_forward_paths().await;
                        state.close_idle_forward_paths().await;
                        state.warm_up().await;
                    } => {}
                }
            }
        })
    }

    // ─── 私有方法 ──────────────────────────────────────────────────────────────

    async fn get_or_create_forward_path(
        self: &Arc<Self>,
        session_id: ProxySessionKey,
    ) -> anyhow::Result<Option<Arc<PooledForwardPath<S>>>> {
        let max_paths = self.max_forward_paths.load(Ordering::Relaxed);
        if max_paths == 0 {
            debug!(
                "pool disabled, session_id={} using control connection",
                session_id
            );
            return Ok(None);
        }

        let token = self.token.lock().await.clone();
        if token.is_empty() {
            debug!(
                "token is empty, session_id={} using control connection",
                session_id
            );
            return Ok(None);
        }

        // 快速路径：会话已绑定
        let existing = self.session_paths.lock().unwrap().get(&session_id).cloned();
        if let Some(path) = existing {
            return Ok(Some(path));
        }
        if let Some(path) = self.bind_available_path(session_id) {
            // 先使用健康路径。扩容在后台完成，不让新连接失败拖住现有流量。
            if path.active_sessions.load(Ordering::Relaxed) > 1 {
                self.maybe_expand();
            }
            return Ok(Some(path));
        }
        let path = timeout(CONNECT_TIMEOUT, async {
            let _guard = self.forward_path_create_lock.lock().await;
            let existing = self.session_paths.lock().unwrap().get(&session_id).cloned();
            if let Some(path) = existing {
                return Ok(path);
            }
            if let Some(path) = self.bind_available_path(session_id) {
                return Ok(path);
            }
            let path = self.open_forward_path(token).await?;
            self.bind_session_path(session_id, path.clone());
            Ok::<_, anyhow::Error>(path)
        })
        .await
        .map_err(|_| anyhow::anyhow!("forward connection timed out"))??;
        Ok(Some(path))
    }

    fn maybe_expand(self: &Arc<Self>) {
        if *self.shutdown_tx.borrow()
            || self.forward_paths.len() >= self.max_forward_paths.load(Ordering::Relaxed) as usize
        {
            return;
        }
        let Ok(guard) = self.forward_path_create_lock.clone().try_lock_owned() else {
            return;
        };
        let state = self.clone();
        tokio::spawn(async move {
            let _guard = guard;
            let mut shutdown_rx = state.shutdown_tx.subscribe();
            tokio::select! {
                biased;
                _ = shutdown_rx.wait_for(|stop| *stop) => {},
                _ = async {
                    if state.forward_paths.len() < state.max_forward_paths.load(Ordering::Relaxed) as usize {
                        let token = state.token.lock().await.clone();
                        if let Err(err) = state.open_forward_path(token).await {
                            warn!("forward pool expansion failed, retaining healthy paths: {err}");
                        }
                    }
                } => {}
            }
        });
    }

    async fn open_forward_path(&self, token: String) -> anyhow::Result<Arc<PooledForwardPath<S>>> {
        let connection_id = self.next_connection_id.fetch_add(1, Ordering::Relaxed);
        info!("opening forward path: connection_id={}", connection_id);

        anyhow::ensure!(!*self.shutdown_tx.borrow(), "transport is shutting down");
        let stream = timeout(CONNECT_TIMEOUT, (self.connector)())
            .await
            .map_err(|_| anyhow::anyhow!("forward connection timed out"))??;
        let (reader, writer) = tokio::io::split(stream);
        let writer = Arc::new(Mutex::new(writer));

        // 立即发送绑定请求——无需等待 ACK，因为同一连接上帧有序。
        package_and_send_message(
            writer.clone(),
            -3,
            &MessageType::ClientServerBindTransportReq(BindTransportReq {
                transport_token: token,
                connection_id,
                connection_type: TRANSPORT_CONNECTION_TYPE_FORWARD,
            }),
        )
        .await?;

        let path = Arc::new(PooledForwardPath {
            connection_id,
            writer,
            active_sessions: AtomicUsize::new(0),
            inflight_bytes: AtomicUsize::new(0),
            last_used_secs: AtomicU64::new(now_secs()),
            last_recv_secs: Arc::new(AtomicU64::new(now_secs())),
            closed: AtomicBool::new(false),
            read_task: StdMutex::new(None),
        });

        let read_task = tokio::spawn(read_transport_events(
            reader,
            Some(connection_id),
            self.event_tx.clone(),
            path.last_recv_secs.clone(),
            path.last_recv_secs.clone(),
        ));
        *path.read_task.lock().unwrap_or_else(|err| err.into_inner()) = Some(read_task);

        anyhow::ensure!(!*self.shutdown_tx.borrow(), "transport is shutting down");
        self.forward_paths.insert(connection_id, path.clone());
        debug!(
            "forward path opened: connection_id={}, total={}",
            connection_id,
            self.forward_paths.len()
        );

        Ok(path)
    }

    fn select_least_loaded_path(&self) -> Option<Arc<PooledForwardPath<S>>> {
        self.forward_paths
            .iter()
            .map(|entry| entry.value().clone())
            .filter(|path| !path.closed.load(Ordering::Acquire))
            .min_by_key(|path| (path.load_score(), path.connection_id))
    }

    fn unbind_session_path(&self, session_id: ProxySessionKey) {
        if let Some(path) = self.session_paths.lock().unwrap().remove(&session_id) {
            path.unbind_session();
        }
    }

    /// 对空闲转发路径发送 ping 探测，检测连接活性。
    ///
    /// 只要路径超过 PING_IDLE_SECS 秒没有收到数据，就发 ping 检活。
    /// 如果发送失败或超过 PONG_TIMEOUT_SECS 未收到任何回复，移除该路径。
    async fn ping_idle_forward_paths(&self) {
        /// 超过此时长没有收到数据即发 ping 探测（秒）。
        const PING_IDLE_SECS: u64 = 10;
        /// 发出 ping 后超过此时长仍无回复则判定死连接（秒）。
        const PONG_TIMEOUT_SECS: u64 = 15;

        let now = now_secs();
        let mut dead_ids: Vec<u64> = Vec::new();
        let mut ping_targets: Vec<(u64, Arc<PooledForwardPath<S>>)> = Vec::new();

        for entry in self.forward_paths.iter() {
            let path = entry.value();
            let last_recv = path.last_recv_secs.load(Ordering::Relaxed);
            let elapsed = now.saturating_sub(last_recv);

            if path.closed.load(Ordering::Acquire) || elapsed >= PING_IDLE_SECS + PONG_TIMEOUT_SECS
            {
                // 上次收到数据已超过 ping 间隔 + pong 超时，判定死连接
                dead_ids.push(*entry.key());
            } else if elapsed >= PING_IDLE_SECS {
                // 超过 ping 间隔但还在 pong 等待窗口内，发 ping
                ping_targets.push((*entry.key(), path.clone()));
            }
        }

        for connection_id in dead_ids {
            self.remove_forward_path(connection_id, "pong timeout")
                .await;
        }

        // 对需要探测的路径发 ping
        for (connection_id, path) in ping_targets {
            let result = package_and_send_message_checked(
                path.writer.clone(),
                -2,
                &MessageType::GenericPing(generic::Ping { ticks: 0 }),
                Some(&path.closed),
            )
            .await;
            if result.is_err() {
                self.remove_forward_path(connection_id, "ping write failed")
                    .await;
            }
        }
    }

    async fn close_idle_forward_paths(&self) {
        let idle_timeout_secs = self.idle_timeout_secs.load(Ordering::Relaxed);
        if idle_timeout_secs == 0 {
            return;
        }

        let min_paths = self.min_forward_paths.load(Ordering::Relaxed) as usize;
        if self.forward_paths.len() <= min_paths {
            return;
        }

        let now = now_secs();
        let removable_count = self.forward_paths.len().saturating_sub(min_paths);

        let mut idle_ids: Vec<u64> = self
            .forward_paths
            .iter()
            .filter(|entry| {
                entry.value().active_sessions.load(Ordering::Relaxed) == 0
                    && now.saturating_sub(entry.value().last_used_secs.load(Ordering::Relaxed))
                        >= u64::from(idle_timeout_secs)
            })
            .map(|entry| *entry.key())
            .collect();

        // 最多清理 removable_count 条，保证不低于 min_forward_paths
        idle_ids.truncate(removable_count);

        for connection_id in idle_ids {
            let claimed = {
                // 与新会话绑定使用同一临界区，避免把刚变忙的路径当作空闲路径回收。
                let _routes = self.session_paths.lock().unwrap();
                self.forward_paths.get(&connection_id).is_some_and(|path| {
                    if path.active_sessions.load(Ordering::Relaxed) != 0
                        || now.saturating_sub(path.last_used_secs.load(Ordering::Relaxed))
                            < u64::from(idle_timeout_secs)
                    {
                        return false;
                    }
                    path.closed.store(true, Ordering::Release);
                    true
                })
            };
            if claimed {
                self.remove_forward_path(connection_id, "idle").await;
            }
        }
    }
}

async fn stop_forward_path<S>(path: Arc<PooledForwardPath<S>>)
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let task = path
        .read_task
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .take();
    if let Some(task) = task {
        task.abort();
        let _ = task.await;
    }
    let _ = timeout(SHUTDOWN_TIMEOUT, async {
        path.writer.lock().await.shutdown().await
    })
    .await;
}

/// 写入被取消时可能已经发送了半帧；禁止后续消息继续使用这条路径。
struct PathWriteGuard<S: AsyncRead + AsyncWrite + Send + 'static> {
    path: Arc<PooledForwardPath<S>>,
    size: usize,
    events: mpsc::UnboundedSender<TransportEvent>,
    complete: bool,
}

impl<S: AsyncRead + AsyncWrite + Send + 'static> PathWriteGuard<S> {
    fn new(
        path: Arc<PooledForwardPath<S>>,
        size: usize,
        events: mpsc::UnboundedSender<TransportEvent>,
    ) -> Self {
        path.inflight_bytes.fetch_add(size, Ordering::Relaxed);
        Self {
            path,
            size,
            events,
            complete: false,
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Send + 'static> Drop for PathWriteGuard<S> {
    fn drop(&mut self) {
        self.path
            .inflight_bytes
            .fetch_sub(self.size, Ordering::Relaxed);
        if !self.complete {
            self.path.closed.store(true, Ordering::Release);
            let _ = self.events.send(TransportEvent::Closed {
                path_id: Some(self.path.connection_id),
                reason: "forward write failed or cancelled".into(),
            });
        }
    }
}

// ─── ClientTransport ───────────────────────────────────────────────────────────

/// `PooledTransportState` 的薄封装，对外提供客户端会话使用的公共 API。
///
/// 客户端会话仅与此类型交互——它透明地处理单连接（池禁用）和多连接（池启用）两种模式。
pub struct ClientTransport<S>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    state: Arc<PooledTransportState<S>>,
}

impl<S> Clone for ClientTransport<S>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
        }
    }
}

impl<S> ClientTransport<S>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    /// 创建新的传输实例。
    pub fn new(
        control_writer: Arc<Mutex<WriteHalf<S>>>,
        connector: ForwardConnector<S>,
        event_tx: mpsc::UnboundedSender<TransportEvent>,
        min_forward_paths: u32,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let state = Arc::new(PooledTransportState {
            control_writer,
            connector,
            event_tx,
            token: Mutex::new(String::new()),
            max_forward_paths: AtomicU32::new(0),
            min_forward_paths: AtomicU32::new(min_forward_paths),
            idle_timeout_secs: AtomicU32::new(0),
            support_transport_close: AtomicBool::new(false),
            forward_path_create_lock: Arc::new(Mutex::new(())),
            next_connection_id: AtomicU64::new(1),
            session_paths: StdMutex::new(HashMap::new()),
            failed_sessions: StdMutex::new(HashSet::new()),
            forward_paths: DashMap::new(),
            shutdown_tx,
        });
        let cleanup_task = PooledTransportState::start_idle_cleanup(state.clone());
        (Self { state }, cleanup_task)
    }

    /// 发送控制消息。
    pub async fn send_control_message(
        &self,
        serial: i32,
        message: &MessageType,
    ) -> anyhow::Result<()> {
        self.state.send_control_message(serial, message).await
    }

    /// 发送代理消息。
    pub async fn send_proxy_message(
        &self,
        serial: i32,
        message: &MessageType,
    ) -> anyhow::Result<()> {
        self.state.send_proxy_message(serial, message).await
    }

    /// 绑定收到消息的来源路径。
    pub fn bind_incoming_message_path(&self, message: &MessageType, path_id: Option<u64>) {
        self.state.bind_incoming_message_path(message, path_id);
    }

    /// 根据登录响应配置传输参数。
    pub async fn configure_from_login(
        &self,
        token: String,
        max_forward_paths: u32,
        min_forward_paths: u32,
        idle_timeout_secs: u32,
        support_transport_close: bool,
    ) {
        self.state
            .configure_from_login(
                token,
                max_forward_paths,
                min_forward_paths,
                idle_timeout_secs,
                support_transport_close,
            )
            .await;
    }

    /// 预热转发路径到 min_forward_paths 数量。
    pub async fn warm_up(&self) {
        self.state.warm_up().await;
    }

    pub fn min_connections(&self) -> u32 {
        self.state.min_forward_paths.load(Ordering::Relaxed)
    }

    /// 通知后台创建、检活和空闲清理任务立即退出。
    pub fn request_shutdown(&self) {
        self.state.shutdown_tx.send_replace(true);
    }

    /// 关掉全部转发路径和控制连接写半边。
    pub async fn shutdown(&self) {
        self.state.shutdown().await;
    }

    /// 移除转发路径。path_id 为 None 时无操作（控制连接不在此移除）。
    pub async fn remove_path(&self, path_id: Option<u64>) {
        if let Some(id) = path_id {
            self.state.remove_forward_path(id, "closed").await;
        }
    }

    /// 对端已关闭路径，不再回传同一关闭通知。
    pub async fn peer_closed_path(&self, connection_id: u64, reason: &str) {
        if self.state.support_transport_close.load(Ordering::Relaxed) {
            self.state
                .remove_forward_path_inner(connection_id, reason, false)
                .await;
        }
    }
}

/// 持有后台任务。显式 `stop` 会 abort 并等待；future 被取消时 Drop 也会 abort。
pub(super) struct TaskGuard<T> {
    handle: Option<tokio::task::JoinHandle<T>>,
}

impl<T> TaskGuard<T> {
    pub(super) fn new(handle: tokio::task::JoinHandle<T>) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    /// 任务已自行结束，丢掉 JoinHandle，避免再次 poll。
    pub(super) fn detach(&mut self) {
        self.handle.take();
    }

    /// 等待任务自行结束。
    pub(super) async fn join(&mut self) {
        if let Some(mut handle) = self.handle.take() {
            if timeout(SHUTDOWN_TIMEOUT, &mut handle).await.is_err() {
                handle.abort();
                let _ = handle.await;
            }
        }
    }

    /// 终止任务并等待它退出。
    pub(super) async fn stop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl<T> Drop for TaskGuard<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

impl<T> Future for TaskGuard<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.get_mut().handle.as_mut() {
            Some(handle) => Pin::new(handle).poll(cx),
            None => Poll::Pending,
        }
    }
}
