use crate::peer::package_and_send_message;
use chrono::Utc;
use log::{debug, info, trace};
use np_base::net::WriterMessage;
use np_proto::generic;
use np_proto::message_map::MessageType;
use np_proto::server_client;
use np_proto::utils::message_bridge;
use np_proto::utils::message_bridge::ProxySessionKey;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::RwLock;

pub type PlayerId = u32;

/// 转发路径断开后，其上会话的失败标记保留时长（秒）。
///
/// 标记期间迟到的数据帧直接丢弃，不允许迁移到其它路径继续传输；
/// 收到客户端的断开消息或超时后清除，保证失败标记有界。
const FAILED_FORWARD_SESSION_TTL_SECS: i64 = 60;

/// 在线用户名下的一条已认证转发路径。
///
/// 这条路径可以是 TCP/KCP/WS 的物理连接，也可以是 QUIC 的逻辑流。
/// 控制连接单独存储在 `Player` 里，本结构只用于代理流量转发路径。
#[allow(dead_code)]
pub struct PlayerConnection {
    /// 该转发路径对应的服务端 `net_session` 会话 ID。
    pub session_id: u32,
    /// 该转发路径的写消息通道，用于向客户端连接或 QUIC 流发送数据。
    pub tx: UnboundedSender<WriterMessage>,
    /// 该转发路径的远端地址。
    pub addr: String,
    /// 建立时间（Unix 秒）。
    pub connected_at: i64,
    /// 最近一次使用时间（Unix 秒）。原子更新，数据包路径不必拿写锁。
    pub last_active_at: AtomicI64,
    /// 当前绑定到该路径上的代理会话数量。
    pub active_sessions: usize,
    /// 当前正在该路径上写出但尚未完成的字节数。
    pub inflight_bytes: u64,
}

/// 代理消息发送前的路由结果。
pub(crate) enum ProxySendPrep {
    /// 已有可用发送端，调用方在锁外组包发送。
    Ready(UnboundedSender<WriterMessage>),
    /// 需要写锁建立路由或解除绑定。
    NeedsWrite,
}

/// 用户在服务端的运行时状态。
///
/// `Player` 表示账号级在线状态。它拥有一条控制连接，以及新传输架构使用的可选转发连接池。
pub struct Player {
    /// 控制连接的写通道，单连接模式也继续使用它承载全部消息。
    tx: Option<UnboundedSender<WriterMessage>>,
    /// 当前在线用户的玩家 ID。
    player_id: PlayerId,
    /// 控制连接对应的服务端会话 ID，0 表示当前不在线。
    session_id: u32,
    /// 控制连接的远端地址。
    addr: String,
    /// 控制连接上线时间（Unix 时间戳，秒）。
    online_time: i64,
    /// 当前控制连接使用的接入协议，例如 tcp/kcp/ws/quic。
    connection_protocol: String,
    /// 入站流量计数器，从客户端接收的数据量，`Peer` 可通过共享引用无锁累加。
    pub traffic_rx: Arc<AtomicU64>,
    /// 出站流量计数器，发送给客户端的数据量，`Peer` 可通过共享引用无锁累加。
    pub traffic_tx: Arc<AtomicU64>,
    /// 通过临时令牌绑定后的转发连接池，键为客户端生成的连接 ID。
    forward_connections: HashMap<u64, PlayerConnection>,
    /// 代理会话到转发连接的路由表，键包含隧道 ID，值为连接 ID。
    forward_session_routes: HashMap<ProxySessionKey, u64>,
    /// 所在转发路径已断开的代理会话，值为标记时间（Unix 秒）。
    ///
    /// 路径断开会丢失在途字节，会话不能静默迁移到别的路径，只能终止。
    failed_forward_sessions: HashMap<ProxySessionKey, i64>,
    /// 控制连接登录成功后生成的临时令牌，用于后续转发连接快速绑定；控制连接断开时清理。
    transport_token: String,
    /// 服务端与客户端协商后的最大转发连接数量，0 表示关闭多连接传输模式并保持单连接行为。
    transport_max_connections: u32,
    transport_min_connections: u32,
    /// 转发连接空闲关闭时间（秒），超过该时间未使用的转发路径可以被关闭。
    transport_idle_timeout_secs: u32,
    support_transport_close: bool,
    /// 控制连接最后一次收到客户端消息的时间（Unix 时间戳，秒），使用原子操作避免写锁竞争。
    last_recv_time: Arc<AtomicI64>,
}

impl Player {
    pub fn new(player_id: PlayerId) -> Arc<RwLock<Player>> {
        Arc::new(RwLock::new(Player {
            tx: None,
            player_id,
            session_id: 0,
            addr: String::new(),
            online_time: 0,
            connection_protocol: String::new(),
            traffic_rx: Arc::new(AtomicU64::new(0)),
            traffic_tx: Arc::new(AtomicU64::new(0)),
            forward_connections: HashMap::new(),
            forward_session_routes: HashMap::new(),
            failed_forward_sessions: HashMap::new(),
            transport_token: String::new(),
            transport_max_connections: 0,
            transport_min_connections: 0,
            transport_idle_timeout_secs: 0,
            support_transport_close: false,
            last_recv_time: Arc::new(AtomicI64::new(0)),
        }))
    }

    /// 获取并重置流量计数，返回 (rx, tx)
    pub fn take_traffic(&self) -> (u64, u64) {
        (
            self.traffic_rx.swap(0, Ordering::Relaxed),
            self.traffic_tx.swap(0, Ordering::Relaxed),
        )
    }

    /// 将已取出的流量加回计数器，用于刷库失败后的补偿
    pub fn add_traffic(&self, rx: u64, tx: u64) {
        self.traffic_rx.fetch_add(rx, Ordering::Relaxed);
        self.traffic_tx.fetch_add(tx, Ordering::Relaxed);
    }

    /// 获取当前流量（不重置）
    pub fn get_traffic(&self) -> (u64, u64) {
        (
            self.traffic_rx.load(Ordering::Relaxed),
            self.traffic_tx.load(Ordering::Relaxed),
        )
    }

    /// 克隆流量计数器引用，供 Peer 无锁访问
    pub fn clone_traffic_counters(&self) -> (Arc<AtomicU64>, Arc<AtomicU64>) {
        (self.traffic_rx.clone(), self.traffic_tx.clone())
    }

    // 获取玩家Id
    #[inline]
    pub fn get_player_id(&self) -> PlayerId {
        self.player_id
    }

    // 获取会话id
    #[inline]
    pub fn get_session_id(&self) -> u32 {
        self.session_id
    }

    // 获取IP地址
    #[inline]
    pub fn get_addr(&self) -> &str {
        &self.addr
    }

    // 获取上线时间
    #[inline]
    pub fn get_online_time(&self) -> i64 {
        self.online_time
    }

    // 获取当前连接协议
    #[inline]
    pub fn get_connection_protocol(&self) -> &str {
        &self.connection_protocol
    }

    // 是否在线
    #[inline]
    pub fn is_online(&self) -> bool {
        self.session_id > 0
    }

    /// 更新最后收到客户端消息的时间（无锁操作）
    #[inline]
    #[allow(dead_code)]
    pub fn update_last_recv_time(&self) {
        self.last_recv_time
            .store(Utc::now().timestamp(), Ordering::Relaxed);
    }

    /// 获取最后收到客户端消息的时间
    #[inline]
    pub fn get_last_recv_time(&self) -> i64 {
        self.last_recv_time.load(Ordering::Relaxed)
    }

    /// 克隆 last_recv_time 的原子引用，供 Peer 无锁更新
    #[inline]
    pub fn clone_last_recv_time(&self) -> Arc<AtomicI64> {
        self.last_recv_time.clone()
    }

    pub fn is_valid_transport_token(&self, token: &str) -> bool {
        !token.is_empty()
            && self.is_online()
            && self.transport_max_connections > 0
            && self.transport_token == token
    }

    pub fn configure_transport(
        &mut self,
        max_connections: u32,
        min_connections: u32,
        idle_timeout_secs: u32,
        support_transport_close: bool,
    ) -> String {
        self.transport_max_connections = max_connections;
        self.transport_min_connections = min_connections.min(max_connections);
        self.transport_idle_timeout_secs = idle_timeout_secs;
        self.support_transport_close = support_transport_close;
        self.forward_connections.clear();
        self.forward_session_routes.clear();
        self.failed_forward_sessions.clear();

        if max_connections == 0 {
            self.transport_token.clear();
            info!(
                "transport pool disabled, player_id:{}, idle_timeout_secs:{}",
                self.player_id, idle_timeout_secs
            );
            return String::new();
        }

        self.transport_token = generate_transport_token();
        info!(
            "transport pool configured, player_id:{}, max_connections:{}, idle_timeout_secs:{}",
            self.player_id, max_connections, idle_timeout_secs
        );
        self.transport_token.clone()
    }

    pub fn add_forward_connection(
        &mut self,
        connection_id: u64,
        session_id: u32,
        tx: UnboundedSender<WriterMessage>,
        addr: &SocketAddr,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(self.is_online(), "control connection is offline");
        anyhow::ensure!(
            self.transport_max_connections > 0,
            "transport pool is disabled"
        );
        anyhow::ensure!(
            self.forward_connections.len() < self.transport_max_connections as usize,
            "too many forward connections"
        );
        anyhow::ensure!(
            !self.forward_connections.contains_key(&connection_id),
            "duplicate forward connection id"
        );

        let now = Utc::now().timestamp();
        self.forward_connections.insert(
            connection_id,
            PlayerConnection {
                session_id,
                tx,
                addr: addr.to_string(),
                connected_at: now,
                last_active_at: AtomicI64::new(now),
                active_sessions: 0,
                inflight_bytes: 0,
            },
        );
        info!(
            "forward transport connected, player_id:{}, connection_id:{}, session_id:{}, addr:{}, current_connections:{}/{}",
            self.player_id,
            connection_id,
            session_id,
            addr,
            self.forward_connections.len(),
            self.transport_max_connections
        );
        Ok(())
    }

    /// 转发连接断开。返回绑定在该路径上、需要通知两端终止的代理会话。
    #[must_use]
    pub fn remove_forward_connection(
        &mut self,
        connection_id: u64,
        session_id: u32,
    ) -> Vec<ProxySessionKey> {
        // 重登后客户端的连接 ID 会从 1 重启；旧连接的迟到 EOF 不能关闭新池中的同名路径。
        if self
            .forward_connections
            .get(&connection_id)
            .is_some_and(|connection| connection.session_id == session_id)
        {
            self.close_forward_connection(connection_id, true)
        } else {
            Vec::new()
        }
    }

    /// 客户端通知路径已关闭。返回需要通知两端终止的代理会话。
    #[must_use]
    pub fn peer_closed_forward_connection(&mut self, connection_id: u64) -> Vec<ProxySessionKey> {
        if self.support_transport_close {
            self.close_forward_connection(connection_id, false)
        } else {
            Vec::new()
        }
    }

    fn close_forward_connection(
        &mut self,
        connection_id: u64,
        notify_peer: bool,
    ) -> Vec<ProxySessionKey> {
        if let Some(connection) = self.forward_connections.remove(&connection_id) {
            info!(
                "forward transport disconnected, player_id:{}, connection_id:{}, remaining_connections:{}",
                self.player_id,
                connection_id,
                self.forward_connections.len()
            );
            if notify_peer && self.support_transport_close {
                let _ = self.send_push(&MessageType::GenericTransportClosedNtf(
                    generic::TransportClosedNtf {
                        connection_id,
                        reason: "server closed forward path".into(),
                    },
                ));
            }
            let _ = connection.tx.send(WriterMessage::Close);
        }
        let now = Utc::now().timestamp();
        let mut failed = Vec::new();
        self.forward_session_routes
            .retain(|key, route_connection_id| {
                if *route_connection_id != connection_id {
                    return true;
                }
                failed.push(*key);
                false
            });
        for key in &failed {
            self.failed_forward_sessions.insert(*key, now);
        }
        failed
    }

    /// 回收空闲转发路径。空闲路径上没有活跃会话，正常情况下返回空列表。
    #[must_use]
    pub fn close_idle_forward_connections(&mut self, now: i64) -> Vec<ProxySessionKey> {
        if self.transport_idle_timeout_secs == 0 {
            return Vec::new();
        }

        let idle_timeout_secs = i64::from(self.transport_idle_timeout_secs);
        let connection_ids = self
            .forward_connections
            .iter()
            .filter(|(_, connection)| {
                connection.active_sessions == 0
                    && now.saturating_sub(connection.last_active_at.load(Ordering::Relaxed))
                        >= idle_timeout_secs
            })
            .map(|(connection_id, _)| *connection_id)
            .take(
                self.forward_connections
                    .len()
                    .saturating_sub(self.transport_min_connections as usize),
            )
            .collect::<Vec<_>>();

        connection_ids
            .into_iter()
            .flat_map(|connection_id| self.close_forward_connection(connection_id, true))
            .collect()
    }

    /// 会话所在路径是否已经断开。
    pub fn is_failed_forward_session(&self, session_id: &ProxySessionKey) -> bool {
        self.failed_forward_sessions.contains_key(session_id)
    }

    /// 客户端发来断开消息：解除路由并清除失败标记。
    pub fn on_client_proxy_disconnect(&mut self, session_id: ProxySessionKey) {
        self.unbind_forward_session(session_id);
        self.failed_forward_sessions.remove(&session_id);
    }

    pub fn has_failed_forward_sessions(&self) -> bool {
        !self.failed_forward_sessions.is_empty()
    }

    /// 清除超时的失败标记，防止客户端一直不回断开消息时标记无限累积。
    pub fn purge_failed_forward_sessions(&mut self, now: i64) {
        self.failed_forward_sessions.retain(|_, failed_at| {
            now.saturating_sub(*failed_at) < FAILED_FORWARD_SESSION_TTL_SECS
        });
    }

    pub fn bind_forward_session(&mut self, session_id: ProxySessionKey, connection_id: u64) {
        if !self.forward_connections.contains_key(&connection_id) {
            debug!(
                "ignore forward session bind, player_id:{}, session_id:{}, missing_connection_id:{}",
                self.player_id, session_id, connection_id
            );
            return;
        }

        if self
            .forward_session_routes
            .get(&session_id)
            .copied()
            .is_some_and(|old_connection_id| old_connection_id == connection_id)
        {
            if let Some(connection) = self.forward_connections.get(&connection_id) {
                connection
                    .last_active_at
                    .store(Utc::now().timestamp(), Ordering::Relaxed);
            }
            return;
        }

        if let Some(old_connection_id) = self
            .forward_session_routes
            .insert(session_id, connection_id)
        {
            if let Some(connection) = self.forward_connections.get_mut(&old_connection_id) {
                connection.active_sessions = connection.active_sessions.saturating_sub(1);
            }
        }

        if let Some(connection) = self.forward_connections.get_mut(&connection_id) {
            connection.active_sessions += 1;
            connection
                .last_active_at
                .store(Utc::now().timestamp(), Ordering::Relaxed);
            debug!(
                "forward session bound, player_id:{}, proxy_session_id:{}, connection_id:{}, active_sessions:{}",
                self.player_id, session_id, connection_id, connection.active_sessions
            );
        }
    }

    pub fn unbind_forward_session(&mut self, session_id: ProxySessionKey) {
        if let Some(connection_id) = self.forward_session_routes.remove(&session_id) {
            if let Some(connection) = self.forward_connections.get_mut(&connection_id) {
                connection.active_sessions = connection.active_sessions.saturating_sub(1);
                connection
                    .last_active_at
                    .store(Utc::now().timestamp(), Ordering::Relaxed);
                debug!(
                    "forward session unbound, player_id:{}, proxy_session_id:{}, connection_id:{}, active_sessions:{}",
                    self.player_id, session_id, connection_id, connection.active_sessions
                );
            }
        }
    }

    pub fn has_forward_connections(&self) -> bool {
        !self.forward_connections.is_empty()
    }

    pub fn clear_tunnel_sessions(&mut self, tunnel_id: u32) {
        let sessions: Vec<_> = self
            .forward_session_routes
            .keys()
            .filter(|key| key.tunnel_id == tunnel_id)
            .copied()
            .collect();
        for session in sessions {
            self.unbind_forward_session(session);
        }
        self.failed_forward_sessions
            .retain(|key, _| key.tunnel_id != tunnel_id);
    }

    /// 会话已经绑定到这条转发连接时，只刷新活跃时间。
    pub fn touch_forward_session(&self, session_id: ProxySessionKey, connection_id: u64) -> bool {
        if self.forward_session_routes.get(&session_id).copied() != Some(connection_id) {
            return false;
        }
        let Some(connection) = self.forward_connections.get(&connection_id) else {
            return false;
        };
        connection
            .last_active_at
            .store(Utc::now().timestamp(), Ordering::Relaxed);
        true
    }

    /// 读锁路径：能直接发出去就返回发送端，否则交给写锁。
    pub fn prepare_proxy_send(&self, message: &MessageType) -> ProxySendPrep {
        if message_bridge::pb_proxy_session_key(message)
            .is_some_and(|key| self.failed_forward_sessions.contains_key(&key))
        {
            return ProxySendPrep::NeedsWrite;
        }
        if message_bridge::pb_proxy_is_disconnect(message)
            && !self.forward_session_routes.is_empty()
        {
            return ProxySendPrep::NeedsWrite;
        }

        let Some(session_id) = message_bridge::pb_proxy_session_key(message) else {
            return self.ready_control_sender();
        };

        if let Some(connection_id) = self.forward_session_routes.get(&session_id).copied() {
            if let Some(connection) = self.forward_connections.get(&connection_id) {
                connection
                    .last_active_at
                    .store(Utc::now().timestamp(), Ordering::Relaxed);
                return ProxySendPrep::Ready(connection.tx.clone());
            }
        }

        if self.forward_connections.is_empty() {
            return self.ready_control_sender();
        }

        ProxySendPrep::NeedsWrite
    }

    /// 写锁路径：必要时绑定路由，返回发送端。组包由调用方在锁外完成。
    ///
    /// 返回 `None` 表示消息应丢弃：会话所在路径已断开，迟到的数据不能换路径继续发送。
    pub fn resolve_proxy_sender(
        &mut self,
        message: &MessageType,
    ) -> Option<UnboundedSender<WriterMessage>> {
        let Some(session_id) = message_bridge::pb_proxy_session_key(message) else {
            return self.tx.clone();
        };

        if self.failed_forward_sessions.contains_key(&session_id) {
            // 断开通知走控制连接；保留标记，直到客户端回复断开或超时。
            return if message_bridge::pb_proxy_is_disconnect(message) {
                self.tx.clone()
            } else {
                None
            };
        }

        let mut connection_id = self.forward_session_routes.get(&session_id).copied();
        if connection_id
            .and_then(|id| self.forward_connections.get(&id))
            .is_none()
        {
            self.forward_session_routes.remove(&session_id);
            connection_id = self.select_least_loaded_forward_connection_id();
            if let Some(connection_id) = connection_id {
                self.bind_forward_session(session_id, connection_id);
            }
        }

        let tx = if let Some(connection_id) = connection_id {
            if let Some(connection) = self.forward_connections.get(&connection_id) {
                connection
                    .last_active_at
                    .store(Utc::now().timestamp(), Ordering::Relaxed);
                Some(connection.tx.clone())
            } else {
                self.tx.clone()
            }
        } else {
            self.tx.clone()
        };

        if message_bridge::pb_proxy_is_disconnect(message) {
            self.unbind_forward_session(session_id);
        }

        tx
    }

    fn ready_control_sender(&self) -> ProxySendPrep {
        match &self.tx {
            Some(tx) => ProxySendPrep::Ready(tx.clone()),
            None => ProxySendPrep::NeedsWrite,
        }
    }

    fn select_least_loaded_forward_connection_id(&self) -> Option<u64> {
        self.forward_connections
            .iter()
            .min_by_key(|(_, connection)| {
                (
                    connection.active_sessions,
                    connection.inflight_bytes,
                    connection.last_active_at.load(Ordering::Relaxed),
                )
            })
            .map(|(connection_id, _)| *connection_id)
    }

    #[inline]
    #[allow(dead_code)]
    pub fn send_response(&self, serial: i32, message: &MessageType) -> anyhow::Result<()> {
        anyhow::ensure!(serial < 0, "invalid request serial");
        let response_serial = serial
            .checked_neg()
            .ok_or_else(|| anyhow::anyhow!("invalid request serial"))?;
        package_and_send_message(&self.tx, response_serial, message, true)
    }

    // #[inline]
    // pub fn send_request(&self, _message: &MessageType) -> anyhow::Result<MessageType> {
    //     todo!();
    // }

    #[inline]
    #[allow(dead_code)]
    pub fn send_push(&self, message: &MessageType) -> anyhow::Result<()> {
        package_and_send_message(&self.tx, 0, message, true)
    }

    #[inline]
    #[allow(dead_code)]
    pub fn flush(&self) {
        if let Some(ref tx) = self.tx {
            let _ = tx.send(WriterMessage::Flush);
        }
    }

    #[inline]
    pub fn close_session(&mut self) {
        trace!("close_session, player_id: {}", self.player_id);
        if let Some(ref tx) = self.tx {
            let _ = tx.send(WriterMessage::Close);
        }
    }

    // 重置会话信息
    #[inline]
    fn reset_session_info(&mut self) {
        trace!("reset_session_info, player_id: {}", self.player_id);
        for (_, connection) in self.forward_connections.drain() {
            debug!(
                "close forward transport during session reset, player_id:{}, session_id:{}",
                self.player_id, connection.session_id
            );
            let _ = connection.tx.send(WriterMessage::Close);
        }
        self.forward_session_routes.clear();
        self.failed_forward_sessions.clear();
        // 玩家离线：其上报的入口监听状态不再可信
        crate::global::manager::GLOBAL_MANAGER
            .proxy_manager
            .clear_player_inlet_status(self.player_id);
        // 在持有玩家锁时取出旧会话，再在锁外通知另一端，否则对端会话会一直挂着。
        let sessions = crate::global::manager::GLOBAL_MANAGER
            .proxy_manager
            .take_player_proxy_sessions(self.player_id);
        if !sessions.is_empty() {
            tokio::spawn(
                crate::global::manager::proxy::ProxyManager::terminate_offline_player_sessions(
                    self.player_id,
                    sessions,
                ),
            );
        }
        self.session_id = 0;
        self.tx.take();
        self.addr.clear();
        self.online_time = 0;
        self.connection_protocol.clear();
        self.transport_token.clear();
        self.transport_max_connections = 0;
        self.transport_min_connections = 0;
        self.transport_idle_timeout_secs = 0;
        self.support_transport_close = false;
        self.last_recv_time.store(0, Ordering::Relaxed);
    }

    // 玩家上线
    pub fn on_connect_session(
        &mut self,
        session_id: u32,
        tx: UnboundedSender<WriterMessage>,
        addr: &SocketAddr,
        connection_protocol: &str,
    ) {
        trace!("on_connect_session, player_id: {}", self.player_id);
        assert!(!self.is_online());
        crate::global::manager::GLOBAL_MANAGER
            .proxy_manager
            .clear_player_inlet_status(self.player_id);
        self.session_id = session_id;
        self.tx = Some(tx);
        self.addr = addr.to_string();
        self.online_time = Utc::now().timestamp();
        self.last_recv_time
            .store(self.online_time, Ordering::Relaxed);
        self.connection_protocol = connection_protocol.to_string();
    }

    // 玩家离线
    #[allow(dead_code)]
    pub fn on_disconnect_session(&mut self) {
        trace!("on_disconnect_session, player_id: {}", self.player_id);
        self.reset_session_info();
    }

    // 玩家被顶号，需要对旧的会话发送一些消息
    pub fn on_terminate_old_session(&mut self) {
        trace!("on_terminate_old_session, player_id: {}", self.player_id);
        let _ = self.send_push(&MessageType::ServerClientDisconnectNtf(
            server_client::DisconnectNtf {
                reason: "session replaced by new login".into(),
            },
        ));
        self.close_session();

        // 重置会话信息
        self.reset_session_info();
    }

    // 主动将玩家踢下线
    pub fn kick_offline(&mut self, reason: &str) {
        trace!(
            "kick_offline, player_id: {}, reason: {}",
            self.player_id,
            reason
        );
        let _ = self.send_push(&MessageType::ServerClientDisconnectNtf(
            server_client::DisconnectNtf {
                reason: reason.into(),
            },
        ));
        self.close_session();
        self.reset_session_info();
    }

    // 玩家收到消息
    pub async fn handle_request(&mut self, _message: MessageType) -> anyhow::Result<MessageType> {
        // 客户端请求的消息，服务器未实现
        Ok(MessageType::GenericError(generic::Error {
            number: generic::ErrorCode::InterfaceAbsent.into(),
            message: "interface absent".into(),
        }))
    }
}

fn generate_transport_token() -> String {
    format!(
        "{:032x}{:032x}",
        rand::random::<u128>(),
        rand::random::<u128>()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use np_base::net::WriterMessage;
    use std::net::SocketAddr;
    use tokio::sync::mpsc::unbounded_channel;

    fn online_player(max_connections: u32, idle_timeout_secs: u32) -> Player {
        let (tx, _) = unbounded_channel();
        Player {
            tx: Some(tx),
            player_id: 1,
            session_id: 10,
            addr: "127.0.0.1:10000".to_string(),
            online_time: Utc::now().timestamp(),
            connection_protocol: "tcp".to_string(),
            traffic_rx: Arc::new(AtomicU64::new(0)),
            traffic_tx: Arc::new(AtomicU64::new(0)),
            forward_connections: HashMap::new(),
            forward_session_routes: HashMap::new(),
            failed_forward_sessions: HashMap::new(),
            transport_token: String::new(),
            transport_max_connections: max_connections,
            transport_min_connections: 0,
            transport_idle_timeout_secs: idle_timeout_secs,
            support_transport_close: false,
            last_recv_time: Arc::new(AtomicI64::new(Utc::now().timestamp())),
        }
    }

    fn add_forward_connection(player: &mut Player, connection_id: u64) {
        let (tx, _) = unbounded_channel();
        let addr = SocketAddr::from(([127, 0, 0, 1], 10000 + connection_id as u16));
        player
            .add_forward_connection(connection_id, 100 + connection_id as u32, tx, &addr)
            .unwrap();
    }

    #[test]
    fn clearing_tunnel_routes_releases_only_its_forward_sessions() {
        let mut player = online_player(2, 60);
        add_forward_connection(&mut player, 1);
        for (tunnel_id, session_id) in [(10, 1), (10, 2), (11, 1)] {
            player.bind_forward_session(
                ProxySessionKey {
                    tunnel_id,
                    session_id,
                },
                1,
            );
        }
        assert_eq!(player.forward_connections[&1].active_sessions, 3);
        player.clear_tunnel_sessions(10);
        assert_eq!(player.forward_connections[&1].active_sessions, 1);
        assert_eq!(player.forward_session_routes.len(), 1);
        assert_eq!(
            player
                .forward_session_routes
                .keys()
                .next()
                .unwrap()
                .tunnel_id,
            11
        );
    }

    #[test]
    fn invalid_response_serials_return_errors() {
        let player = online_player(0, 0);
        for serial in [0, 1, i32::MIN] {
            assert!(player.send_response(serial, &MessageType::None).is_err());
        }
    }

    #[test]
    fn configure_transport_keeps_legacy_mode_when_max_is_zero() {
        let mut player = online_player(0, 0);

        let token = player.configure_transport(0, 4, 60, false);

        assert!(token.is_empty());
        assert!(player.transport_token.is_empty());
        assert_eq!(player.transport_max_connections, 0);
        assert_eq!(player.transport_min_connections, 0);
        assert!(!player.is_valid_transport_token("any-token"));
    }

    #[test]
    fn configure_transport_generates_valid_token_for_online_player() {
        let mut player = online_player(0, 0);

        let token = player.configure_transport(2, 4, 60, false);

        assert!(!token.is_empty());
        assert_eq!(player.transport_token, token);
        assert_eq!(player.transport_max_connections, 2);
        assert_eq!(player.transport_min_connections, 2);
        assert!(player.is_valid_transport_token(&token));
    }

    #[test]
    fn add_forward_connection_enforces_pool_limit() {
        let mut player = online_player(2, 60);

        add_forward_connection(&mut player, 1);
        add_forward_connection(&mut player, 2);

        let (tx, _) = unbounded_channel();
        let addr = SocketAddr::from(([127, 0, 0, 1], 10003));
        let result = player.add_forward_connection(3, 103, tx, &addr);

        assert!(result.is_err());
        assert_eq!(player.forward_connections.len(), 2);
    }

    #[test]
    fn idle_retirement_notifies_only_capable_control_peers_without_echoes() {
        for supported in [false, true] {
            let mut player = online_player(4, 1);
            let (control, mut notifications) = unbounded_channel();
            player.tx = Some(control);
            player.support_transport_close = supported;
            player.transport_min_connections = 1;
            add_forward_connection(&mut player, 1);
            add_forward_connection(&mut player, 2);
            assert!(player
                .close_idle_forward_connections(Utc::now().timestamp() + 10)
                .is_empty());
            assert_eq!(player.forward_connections.len(), 1);
            if supported {
                let WriterMessage::Send(frame, _) = notifications.try_recv().unwrap() else {
                    panic!("expected close frame");
                };
                let id = u32::from_be_bytes(frame[9..13].try_into().unwrap());
                assert!(matches!(
                    np_proto::message_map::decode_message(id, &frame[13..]).unwrap(),
                    MessageType::GenericTransportClosedNtf(_)
                ));
                let remaining = *player.forward_connections.keys().next().unwrap();
                assert!(player.peer_closed_forward_connection(remaining).is_empty());
                assert!(player.forward_connections.is_empty());
            }
            assert!(notifications.try_recv().is_err());
        }
    }

    #[test]
    fn old_connection_eof_cannot_close_a_new_logins_path_with_the_same_id() {
        let mut player = online_player(2, 60);
        add_forward_connection(&mut player, 1);
        assert!(player.remove_forward_connection(1, 99).is_empty());
        assert!(player.forward_connections.contains_key(&1));
        assert!(player.remove_forward_connection(1, 101).is_empty());
        assert!(player.forward_connections.is_empty());
    }

    #[test]
    fn forward_session_route_moves_between_connections() {
        let mut player = online_player(2, 60);
        add_forward_connection(&mut player, 1);
        add_forward_connection(&mut player, 2);

        let key = ProxySessionKey {
            tunnel_id: 1,
            session_id: 55,
        };
        player.bind_forward_session(key, 1);
        player.bind_forward_session(key, 2);

        assert_eq!(player.forward_session_routes.get(&key), Some(&2));
        assert_eq!(
            player.forward_connections.get(&1).unwrap().active_sessions,
            0
        );
        assert_eq!(
            player.forward_connections.get(&2).unwrap().active_sessions,
            1
        );

        player.unbind_forward_session(key);

        assert!(!player.forward_session_routes.contains_key(&key));
        assert_eq!(
            player.forward_connections.get(&2).unwrap().active_sessions,
            0
        );
    }

    #[test]
    fn remove_forward_connection_clears_bound_routes() {
        let mut player = online_player(2, 60);
        add_forward_connection(&mut player, 1);

        let key = ProxySessionKey {
            tunnel_id: 1,
            session_id: 55,
        };
        player.bind_forward_session(key, 1);
        assert_eq!(player.remove_forward_connection(1, 101), vec![key]);

        assert!(!player.forward_connections.contains_key(&1));
        assert!(!player.forward_session_routes.contains_key(&key));
    }

    fn data_message(key: ProxySessionKey) -> MessageType {
        message_bridge::proxy_message_2_pb(
            np_base::proxy::ProxyMessage::O2iRecvData(key.session_id, vec![1, 2, 3].into()),
            key.tunnel_id,
        )
    }

    fn disconnect_message(key: ProxySessionKey) -> MessageType {
        message_bridge::proxy_message_2_pb(
            np_base::proxy::ProxyMessage::O2iDisconnect(key.session_id),
            key.tunnel_id,
        )
    }

    #[test]
    fn sessions_on_a_closed_path_fail_instead_of_migrating() {
        let mut player = online_player(2, 60);
        let (control, mut control_rx) = unbounded_channel();
        player.tx = Some(control);
        add_forward_connection(&mut player, 1);
        add_forward_connection(&mut player, 2);
        let key = ProxySessionKey {
            tunnel_id: 3,
            session_id: 9,
        };
        player.bind_forward_session(key, 1);

        assert_eq!(player.remove_forward_connection(1, 101), vec![key]);
        assert!(player.is_failed_forward_session(&key));

        // 迟到的数据不能被换到路径 2 上继续发送。
        let data = data_message(key);
        assert!(matches!(
            player.prepare_proxy_send(&data),
            ProxySendPrep::NeedsWrite
        ));
        assert!(player.resolve_proxy_sender(&data).is_none());
        assert!(!player.forward_session_routes.contains_key(&key));
        assert_eq!(player.forward_connections[&2].active_sessions, 0);

        // 断开通知走控制连接，失败标记保留到客户端回复断开。
        let disconnect = disconnect_message(key);
        let tx = player.resolve_proxy_sender(&disconnect).unwrap();
        tx.send(WriterMessage::Flush).unwrap();
        assert!(matches!(control_rx.try_recv(), Ok(WriterMessage::Flush)));
        assert!(player.is_failed_forward_session(&key));

        player.on_client_proxy_disconnect(key);
        assert!(!player.has_failed_forward_sessions());
    }

    #[test]
    fn failed_session_marks_expire_and_reset_on_new_login() {
        let mut player = online_player(2, 60);
        add_forward_connection(&mut player, 1);
        let key = ProxySessionKey {
            tunnel_id: 3,
            session_id: 9,
        };
        player.bind_forward_session(key, 1);
        assert_eq!(player.remove_forward_connection(1, 101), vec![key]);

        let now = Utc::now().timestamp();
        player.purge_failed_forward_sessions(now);
        assert!(player.is_failed_forward_session(&key));
        player.purge_failed_forward_sessions(now + FAILED_FORWARD_SESSION_TTL_SECS + 1);
        assert!(!player.has_failed_forward_sessions());

        add_forward_connection(&mut player, 2);
        player.bind_forward_session(key, 2);
        assert_eq!(player.remove_forward_connection(2, 102), vec![key]);
        // 重新登录后客户端会话 ID 会重新分配，旧标记不能拦截新会话。
        let _ = player.configure_transport(2, 0, 60, false);
        assert!(!player.has_failed_forward_sessions());
    }

    #[test]
    fn close_idle_forward_connections_only_closes_inactive_paths() {
        let mut player = online_player(2, 10);
        let (idle_tx, mut idle_rx) = unbounded_channel();
        let (active_tx, mut active_rx) = unbounded_channel();
        let now = Utc::now().timestamp();

        player.forward_connections.insert(
            1,
            PlayerConnection {
                session_id: 101,
                tx: idle_tx,
                addr: "127.0.0.1:10001".to_string(),
                connected_at: now - 30,
                last_active_at: AtomicI64::new(now - 30),
                active_sessions: 0,
                inflight_bytes: 0,
            },
        );
        player.forward_connections.insert(
            2,
            PlayerConnection {
                session_id: 102,
                tx: active_tx,
                addr: "127.0.0.1:10002".to_string(),
                connected_at: now - 30,
                last_active_at: AtomicI64::new(now - 30),
                active_sessions: 1,
                inflight_bytes: 0,
            },
        );

        assert!(player.close_idle_forward_connections(now).is_empty());

        assert!(!player.forward_connections.contains_key(&1));
        assert!(player.forward_connections.contains_key(&2));
        assert!(matches!(idle_rx.try_recv(), Ok(WriterMessage::Close)));
        assert!(active_rx.try_recv().is_err());
    }

    #[test]
    fn least_loaded_forward_connection_prefers_fewer_sessions() {
        let mut player = online_player(2, 60);
        add_forward_connection(&mut player, 1);
        add_forward_connection(&mut player, 2);

        player.bind_forward_session(
            ProxySessionKey {
                tunnel_id: 1,
                session_id: 55,
            },
            1,
        );

        assert_eq!(player.select_least_loaded_forward_connection_id(), Some(2));
    }

    #[test]
    fn identical_session_ids_in_different_tunnels_remain_independent() {
        let mut player = online_player(2, 1);
        add_forward_connection(&mut player, 1);
        add_forward_connection(&mut player, 2);
        let a = ProxySessionKey {
            tunnel_id: 1,
            session_id: 1,
        };
        let b = ProxySessionKey {
            tunnel_id: 2,
            session_id: 1,
        };
        player.bind_forward_session(a, 1);
        player.bind_forward_session(b, 2);
        player.unbind_forward_session(a);
        assert_eq!(player.forward_session_routes.get(&b), Some(&2));
        assert_eq!(player.forward_connections[&2].active_sessions, 1);
    }

    #[test]
    fn server_idle_cleanup_keeps_negotiated_minimum() {
        let mut player = online_player(4, 1);
        player.transport_min_connections = 2;
        for id in 1..=4 {
            add_forward_connection(&mut player, id);
        }
        assert!(player
            .close_idle_forward_connections(Utc::now().timestamp() + 10)
            .is_empty());
        assert_eq!(player.forward_connections.len(), 2);
        assert!(player
            .close_idle_forward_connections(Utc::now().timestamp() + 20)
            .is_empty());
        assert_eq!(player.forward_connections.len(), 2);
    }
}
