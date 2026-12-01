use crate::global::manager::GLOBAL_MANAGER;
use crate::peer::package_and_send_message;
use crate::player::{PlayerId, ProxySendPrep};
use dashmap::DashMap;
use log::{debug, error};
use np_base::proxy::inlet::{Inlet, InletDataEx, InletProxyType};
use np_base::proxy::outlet::{Outlet, OutletPolicy};
use np_base::proxy::rate_limit::{kib_to_bytes_per_sec, TunnelRateLimiters};
use np_base::proxy::{OutputFuncType, ProxyMessage};
use np_proto::message_map::{get_message_size, MessageType};
use np_proto::utils::message_bridge;
use np_proto::utils::message_bridge::ProxySessionKey;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// 入口（监听端）运行时状态，仅保存在内存中
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct InletRuntimeStatus {
    /// 是否正在监听
    pub ok: bool,
    /// 失败原因
    pub error: String,
    /// 监听地址
    pub listen_addr: String,
    /// 上报者：0 = 服务端自身，其它为客户端玩家 id
    pub reporter: PlayerId,
    /// 上报时间（Unix 秒，UTC）
    pub updated_at: i64,
}

/// 经服务端中转的代理会话两端，用于玩家离线时通知另一端关闭。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProxySessionEnds {
    /// 出口端（隧道 sender），0 表示服务端自身。
    pub sender: PlayerId,
    /// 入口端（隧道 receiver），0 表示服务端自身。
    pub receiver: PlayerId,
}

pub struct ProxyManager {
    outlets: Arc<DashMap<u32, Arc<Outlet>>>,
    inlets: Arc<DashMap<u32, Inlet>>,
    /// tunnel_id -> 入口运行时状态
    inlet_status: DashMap<u32, InletRuntimeStatus>,
    /// 活跃代理会话：转发 I2oConnect 时登记，断开或连接失败时移除，
    /// 隧道变更与玩家离线时整体清理。单连接模式的会话也在这里，转发路由表只覆盖转发连接。
    proxy_sessions: DashMap<ProxySessionKey, ProxySessionEnds>,
    /// tunnel_id -> 限速器。服务端自身的入口/出口直接按它限速；
    /// 数据源是客户端时，按它推迟转发给数据源的流控确认，限制客户端的发送速度。
    rate_limiters: DashMap<u32, TunnelRateLimiters>,
    sync_lock: Mutex<()>,
    shutdown: AtomicBool,
}

impl ProxyManager {
    pub fn new() -> Self {
        Self {
            outlets: Arc::new(DashMap::new()),
            inlets: Arc::new(DashMap::new()),
            inlet_status: DashMap::new(),
            proxy_sessions: DashMap::new(),
            rate_limiters: DashMap::new(),
            sync_lock: Mutex::new(()),
            shutdown: AtomicBool::new(false),
        }
    }

    /// 服务端自身是否有该隧道正在运行的入口
    pub fn has_running_inlet(&self, tunnel_id: u32) -> bool {
        self.inlets
            .get(&tunnel_id)
            .map(|inlet| inlet.running())
            .unwrap_or(false)
    }

    pub fn set_inlet_status(
        &self,
        tunnel_id: u32,
        reporter: PlayerId,
        ok: bool,
        error: String,
        listen_addr: String,
    ) {
        if self.shutdown.load(Ordering::Acquire) {
            return;
        }
        self.inlet_status.insert(
            tunnel_id,
            InletRuntimeStatus {
                ok,
                error,
                listen_addr,
                reporter,
                updated_at: chrono::Utc::now().timestamp(),
            },
        );
        // Handle a shutdown racing with the synchronous insertion above.
        if self.shutdown.load(Ordering::Acquire) {
            self.inlet_status
                .remove_if(&tunnel_id, |_, status| status.reporter == reporter);
        }
    }

    pub fn get_inlet_status(&self, tunnel_id: u32) -> Option<InletRuntimeStatus> {
        self.inlet_status.get(&tunnel_id).map(|x| x.clone())
    }

    pub fn clear_inlet_status(&self, tunnel_id: u32) {
        self.inlet_status.remove(&tunnel_id);
    }

    /// 玩家上线/离线时清理其上报的入口状态
    pub fn clear_player_inlet_status(&self, player_id: PlayerId) {
        if player_id != 0 {
            self.inlet_status.retain(|_, s| s.reporter != player_id);
        }
    }
    /// 根据经过服务端的代理消息维护活跃会话表。
    fn track_proxy_message(
        &self,
        from_player_id: PlayerId,
        to_player_id: PlayerId,
        tunnel_id: u32,
        message: &ProxyMessage,
    ) {
        match message {
            ProxyMessage::I2oConnect(session_id, ..) => {
                if self.shutdown.load(Ordering::Acquire) {
                    return;
                }
                self.proxy_sessions.insert(
                    ProxySessionKey {
                        tunnel_id,
                        session_id: *session_id,
                    },
                    ProxySessionEnds {
                        sender: to_player_id,
                        receiver: from_player_id,
                    },
                );
            }
            ProxyMessage::I2oDisconnect(session_id)
            | ProxyMessage::O2iDisconnect(session_id)
            | ProxyMessage::O2iConnect(session_id, false, _) => {
                self.untrack_proxy_session(tunnel_id, *session_id);
            }
            _ => {}
        }
    }

    fn untrack_proxy_session(&self, tunnel_id: u32, session_id: u32) {
        self.proxy_sessions.remove(&ProxySessionKey {
            tunnel_id,
            session_id,
        });
    }

    /// 隧道被删除、修改或停用时，两端都会收到通知并自行关闭会话，这里只清理登记。
    pub(crate) fn clear_tunnel_proxy_sessions(&self, tunnel_id: u32) {
        self.proxy_sessions
            .retain(|key, _| key.tunnel_id != tunnel_id);
    }

    /// 取出并移除该玩家参与的全部会话。
    ///
    /// 必须在玩家下线的同一临界区内调用：此时新登录尚未建立会话，取出的只会是旧会话。
    pub(crate) fn take_player_proxy_sessions(
        &self,
        player_id: PlayerId,
    ) -> Vec<(ProxySessionKey, ProxySessionEnds)> {
        if player_id == 0 {
            return Vec::new();
        }
        let involves = |ends: &ProxySessionEnds| ends.sender == player_id || ends.receiver == player_id;
        let keys: Vec<ProxySessionKey> = self
            .proxy_sessions
            .iter()
            .filter(|entry| involves(entry.value()))
            .map(|entry| *entry.key())
            .collect();
        keys.into_iter()
            .filter_map(|key| self.proxy_sessions.remove_if(&key, |_, ends| involves(ends)))
            .collect()
    }

    /// 玩家离线后通知其会话的另一端关闭：入口端收 O2iDisconnect，出口端收 I2oDisconnect。
    ///
    /// 不向离线玩家本端发送：它的旧连接已断开，新登录建立的同名会话也不能被误关。
    pub(crate) async fn terminate_offline_player_sessions(
        player_id: PlayerId,
        sessions: Vec<(ProxySessionKey, ProxySessionEnds)>,
    ) {
        for (key, ends) in sessions {
            debug!("terminate proxy session {key}: player {player_id} went offline");
            if ends.receiver != player_id {
                Self::send_proxy_message(
                    ends.sender,
                    ends.receiver,
                    key.tunnel_id,
                    ProxyMessage::O2iDisconnect(key.session_id),
                )
                .await;
            }
            if ends.sender != player_id {
                Self::send_proxy_message(
                    ends.receiver,
                    ends.sender,
                    key.tunnel_id,
                    ProxyMessage::I2oDisconnect(key.session_id),
                )
                .await;
            }
        }
    }

    /// 取得隧道的限速器并更新为当前速率；正在运行的会话共享同一个限速器，立即生效。
    fn update_rate_limiters(&self, tunnel_id: u32, bandwidth_limit: u32) -> TunnelRateLimiters {
        let bytes_per_sec = kib_to_bytes_per_sec(bandwidth_limit);
        let limiters = self
            .rate_limiters
            .entry(tunnel_id)
            .or_insert_with(|| TunnelRateLimiters::new(bytes_per_sec))
            .clone();
        limiters.set_bytes_per_sec(bytes_per_sec);
        limiters
    }

    fn rate_limiters(&self, tunnel_id: u32) -> Option<TunnelRateLimiters> {
        self.rate_limiters.get(&tunnel_id).map(|entry| entry.clone())
    }

    /// 转发给客户端数据源的流控确认需要推迟多久。
    ///
    /// 数据源每发一段都要等确认归还窗口，推迟确认就能把它的发送速度压到限速值，
    /// 即使客户端版本较旧、自身不限速也有效。服务端自身是数据源时已在读取处限速，不在这里重复计算。
    fn relay_ack_delay(
        &self,
        to_player_id: PlayerId,
        tunnel_id: u32,
        message: &ProxyMessage,
    ) -> Duration {
        if to_player_id == 0 {
            return Duration::ZERO;
        }
        match message {
            // 出口确认入口发来的数据：入口端是数据源（上行）
            ProxyMessage::O2iSendDataResult(_, data_len) => self
                .rate_limiters(tunnel_id)
                .map_or(Duration::ZERO, |limiters| limiters.inlet.reserve(*data_len)),
            // 入口确认出口发来的数据：出口端是数据源（下行）
            ProxyMessage::I2oRecvDataResult(_, data_len) => self
                .rate_limiters(tunnel_id)
                .map_or(Duration::ZERO, |limiters| limiters.outlet.reserve(*data_len)),
            _ => Duration::ZERO,
        }
    }

    pub async fn sync_tunnels(&self) {
        let _sync = self.sync_lock.lock().await;
        if self.shutdown.load(Ordering::Acquire) {
            return;
        }
        // ── 收集阶段：持有读锁，全程同步，尽快释放 ───────────────────────────────
        let (outlet_removes, inlet_removes, outlets_to_add, inlets_to_add) = {
            let tunnels = GLOBAL_MANAGER.tunnel_manager.tunnels.read().await;

            // 限速器随隧道配置更新，已删除隧道的限速器一并移除
            self.rate_limiters
                .retain(|id, _| tunnels.iter().any(|tunnel| tunnel.id == *id));
            for tunnel in tunnels.iter() {
                self.update_rate_limiters(tunnel.id, tunnel.bandwidth_limit);
            }

            // 需要删除的出口 id
            let outlet_removes: Vec<u32> = self
                .outlets
                .iter()
                .filter(|entry| {
                    let id = *entry.key();
                    let outlet = entry.value();
                    !tunnels.iter().any(|tunnel| {
                        id == tunnel.id
                            && tunnel.enabled == 1
                            && tunnel.sender == 0
                            && &outlet_identity(tunnel) == outlet.description()
                    })
                })
                .map(|e| *e.key())
                .collect();

            // 需要删除的入口 id
            let inlet_removes: Vec<u32> = self
                .inlets
                .iter()
                .filter(|entry| {
                    let id = *entry.key();
                    let inlet = entry.value();
                    !tunnels.iter().any(|tunnel| {
                        id == tunnel.id
                            && tunnel.enabled == 1
                            && tunnel.receiver == 0
                            && &tunnel.inlet_description() == inlet.description()
                    })
                })
                .map(|e| *e.key())
                .collect();

            // 需要添加的出口（克隆所需字段，避免锁跨 await）
            let outlets_to_add: Vec<_> = tunnels
                .iter()
                .filter(|t| {
                    t.enabled == 1
                        && t.sender == 0
                        // 描述变化被删除的出口也要重建（removes 是在删除前计算的）
                        && (!self.outlets.contains_key(&t.id) || outlet_removes.contains(&t.id))
                })
                .filter(|t| {
                    !matches!(
                        InletProxyType::from_u32(t.tunnel_type),
                        InletProxyType::UNKNOWN
                    )
                })
                .map(|t| {
                    (
                        t.id,
                        t.receiver,
                        t.sender,
                        t.tunnel_type,
                        t.endpoint.clone(),
                        t.is_compressed == 1,
                        t.encryption_method.clone(),
                        outlet_identity(t),
                    )
                })
                .collect();

            // 需要添加的入口（克隆所需字段）
            let inlets_to_add: Vec<_> = tunnels
                .iter()
                .filter(|t| {
                    t.enabled == 1
                        && t.receiver == 0
                        // 描述变化被删除的入口也要重建（removes 是在删除前计算的）
                        && (!self.inlets.contains_key(&t.id) || inlet_removes.contains(&t.id))
                })
                .map(|t| {
                    (
                        t.id,
                        t.receiver,
                        t.sender,
                        t.tunnel_type,
                        t.source.clone(),
                        t.endpoint.clone(),
                        t.is_compressed,
                        t.encryption_method.clone(),
                        t.username.clone(),
                        t.password.clone(),
                        t.inlet_description(),
                    )
                })
                .collect();

            (outlet_removes, inlet_removes, outlets_to_add, inlets_to_add)
        }; // ← 读锁在此 drop，后续 async 操作不再持锁

        // ── 执行阶段：不持有任何 tunnels 锁 ─────────────────────────────────────

        // 删除过期出口
        for key in outlet_removes {
            if let Some((_, outlet)) = self.outlets.remove(&key) {
                let description = outlet.description().to_owned();
                debug!("start deleting the outlet({description})");
                outlet.stop().await;
                debug!("delete outlet({description}) end");
            }
        }

        // 删除过期入口
        for key in inlet_removes {
            if let Some((_, mut inlet)) = self.inlets.remove(&key) {
                let description = inlet.description().to_owned();
                debug!("start deleting the inlet({description})");
                inlet.stop().await;
                // 只清理服务端自身上报的状态，避免误删客户端刚上报的状态（receiver 改为客户端的情况）
                self.inlet_status.remove_if(&key, |_, s| s.reporter == 0);
                debug!("delete inlet({description}) end");
            }
        }

        // 添加新出口
        for (
            tunnel_id,
            receiver,
            sender,
            tunnel_type,
            endpoint,
            is_compressed,
            encryption_method,
            outlet_desc,
        ) in outlets_to_add
        {
            let this_machine = receiver == sender;
            let inlets = self.inlets.clone();
            let player_id = receiver;

            let outlet_output: OutputFuncType = Arc::new(move |message: ProxyMessage| {
                let inlets = inlets.clone();
                Box::pin(async move {
                    if this_machine {
                        if let Some(inlet) = inlets.get(&tunnel_id) {
                            inlet.input(message).await;
                        } else {
                            debug!("unknown inlet({tunnel_id})");
                        }
                    } else {
                        Self::send_proxy_message(0, player_id as PlayerId, tunnel_id, message)
                            .await;
                    }
                })
            });
            debug!("start outlet({outlet_desc})");
            let outlet_policy = OutletPolicy::new(
                InletProxyType::from_u32(tunnel_type),
                endpoint,
                is_compressed,
                encryption_method,
            );
            let rate_limiter = self
                .rate_limiters(tunnel_id)
                .unwrap_or_else(|| TunnelRateLimiters::new(0)).outlet;
            self.outlets.insert(
                tunnel_id,
                Outlet::new_with_policy_and_rate_limiter(
                    outlet_output,
                    outlet_desc,
                    outlet_policy,
                    rate_limiter,
                ),
            );
        }

        // 添加新入口
        for (
            tunnel_id,
            receiver,
            sender,
            tunnel_type,
            source,
            endpoint,
            is_compressed,
            encryption_method,
            username,
            password,
            inlet_desc,
        ) in inlets_to_add
        {
            let this_machine = receiver == sender;
            let outlets = self.outlets.clone();
            let player_id = sender;

            let inlet_output: OutputFuncType = Arc::new(move |message: ProxyMessage| {
                let outlets = outlets.clone();
                Box::pin(async move {
                    if this_machine {
                        if let Some(outlet) = outlets.get(&tunnel_id) {
                            outlet.input(message).await;
                        } else {
                            debug!("unknown outlet({tunnel_id})");
                        }
                    } else {
                        Self::send_proxy_message(0, player_id as PlayerId, tunnel_id, message)
                            .await;
                    }
                })
            });

            let inlet_proxy_type = InletProxyType::from_u32(tunnel_type);
            if matches!(inlet_proxy_type, InletProxyType::UNKNOWN) {
                error!("inlet({source}) unknown tunnel type: {tunnel_type}");
                self.set_inlet_status(
                    tunnel_id,
                    0,
                    false,
                    format!("unknown tunnel type: {tunnel_type}"),
                    source.clone(),
                );
            } else {
                let rate_limiter = self
                .rate_limiters(tunnel_id)
                .unwrap_or_else(|| TunnelRateLimiters::new(0)).inlet;
                let mut inlet =
                    Inlet::new(inlet_output, inlet_desc).with_rate_limiter(rate_limiter);
                if let Err(err) = inlet
                    .start(
                        inlet_proxy_type,
                        source.clone(),
                        endpoint,
                        is_compressed == 1,
                        encryption_method,
                        InletDataEx::new(username, password),
                    )
                    .await
                {
                    error!("inlet({source}) start error: {err}");
                    self.set_inlet_status(tunnel_id, 0, false, err.to_string(), source.clone());
                } else {
                    debug!("start inlet({})", inlet.description());
                    self.set_inlet_status(tunnel_id, 0, true, String::new(), source.clone());
                    self.inlets.insert(tunnel_id, inlet);
                }
            }
        }
    }

    /// Stop all proxy runtimes and permanently prevent a later sync from
    /// recreating them. The sync mutex serializes this with configuration sync.
    pub(crate) async fn shutdown(&self) {
        let _sync = self.sync_lock.lock().await;
        if self.shutdown.swap(true, Ordering::AcqRel) {
            return;
        }

        let outlet_ids: Vec<_> = self.outlets.iter().map(|entry| *entry.key()).collect();
        for tunnel_id in outlet_ids {
            if let Some((_, outlet)) = self.outlets.remove(&tunnel_id) {
                outlet.stop().await;
            }
        }

        let inlet_ids: Vec<_> = self.inlets.iter().map(|entry| *entry.key()).collect();
        for tunnel_id in inlet_ids {
            if let Some((_, mut inlet)) = self.inlets.remove(&tunnel_id) {
                inlet.stop().await;
            }
        }
        self.inlet_status.clear();
        self.proxy_sessions.clear();
        self.rate_limiters.clear();
    }

    /// 转发路径断开后终止其上的代理会话：向入口端发 O2iDisconnect，向出口端发 I2oDisconnect。
    ///
    /// 在途字节已随路径丢失，会话不能换路径继续，否则字节流会缺一段或流控确认永久丢失。
    /// 调用方必须先释放玩家锁，这里会再次获取两端玩家的锁。
    pub(crate) async fn fail_forward_sessions(keys: Vec<ProxySessionKey>) {
        if keys.is_empty() {
            return;
        }
        let endpoints: HashMap<u32, (PlayerId, PlayerId)> = {
            let tunnels = GLOBAL_MANAGER.tunnel_manager.tunnels.read().await;
            tunnels
                .iter()
                .filter(|tunnel| keys.iter().any(|key| key.tunnel_id == tunnel.id))
                .map(|tunnel| (tunnel.id, (tunnel.sender, tunnel.receiver)))
                .collect()
        };
        for key in keys {
            // 隧道已删除时两端会收到 ModifyTunnelNtf 并自行关闭会话。
            let Some(&(sender, receiver)) = endpoints.get(&key.tunnel_id) else {
                continue;
            };
            debug!("terminate proxy session {key}: forward path closed");
            Self::send_proxy_message(
                sender,
                receiver,
                key.tunnel_id,
                ProxyMessage::O2iDisconnect(key.session_id),
            )
            .await;
            Self::send_proxy_message(
                receiver,
                sender,
                key.tunnel_id,
                ProxyMessage::I2oDisconnect(key.session_id),
            )
            .await;
        }
    }

    pub(crate) async fn send_proxy_message(
        from_player_id: PlayerId,
        to_player_id: PlayerId,
        tunnel_id: u32,
        proxy_message: ProxyMessage,
    ) {
        GLOBAL_MANAGER.proxy_manager.track_proxy_message(
            from_player_id,
            to_player_id,
            tunnel_id,
            &proxy_message,
        );
        let delay =
            GLOBAL_MANAGER
                .proxy_manager
                .relay_ack_delay(to_player_id, tunnel_id, &proxy_message);
        if delay.is_zero() {
            Self::route_proxy_message(from_player_id, to_player_id, tunnel_id, proxy_message)
                .await;
        } else {
            // 不能在这里等待：调用方可能是玩家连接的读循环，等待会卡住它的所有会话。
            // 确认只是归还窗口，晚到或在断开之后到达都会被安全忽略。
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                Self::route_proxy_message(from_player_id, to_player_id, tunnel_id, proxy_message)
                    .await;
            });
        }
    }

    async fn route_proxy_message(
        from_player_id: PlayerId,
        to_player_id: PlayerId,
        tunnel_id: u32,
        proxy_message: ProxyMessage,
    ) {
        if to_player_id == 0 {
            if message_bridge::is_i2o_message(&proxy_message) {
                send_input_to_outlet(&tunnel_id, proxy_message).await;
            } else {
                send_input_to_inlet(&tunnel_id, proxy_message).await;
            }
            return;
        }

        // 先组包，再只为取发送端加锁。
        let message = message_bridge::proxy_message_2_pb(proxy_message, tunnel_id);
        if message.is_none() {
            return;
        }

        if deliver_pb_to_player(to_player_id, &message).await {
            return;
        }

        // 玩家离线或找不到
        if let Some(proxy_message) = offline_reply(&message, to_player_id) {
            // 离线回复会直接结束会话，不再经过 send_proxy_message。
            if let Some(session_id) = message_bridge::pb_proxy_session_id(&message) {
                GLOBAL_MANAGER
                    .proxy_manager
                    .untrack_proxy_session(tunnel_id, session_id);
            }
            if from_player_id == 0 {
                if message_bridge::is_i2o_message(&proxy_message) {
                    send_input_to_outlet(&tunnel_id, proxy_message).await;
                } else {
                    send_input_to_inlet(&tunnel_id, proxy_message).await;
                }
            } else {
                let reply = message_bridge::proxy_message_2_pb(proxy_message, tunnel_id);
                if !reply.is_none() {
                    let _ = deliver_pb_to_player(from_player_id, &reply).await;
                }
            }
        }
    }
}

async fn deliver_pb_to_player(player_id: PlayerId, message: &MessageType) -> bool {
    let Some(player) = GLOBAL_MANAGER.player_manager.get_player(player_id) else {
        return false;
    };
    let tx_bytes = get_message_size(message) as u64 + 13;

    let ready = {
        let p = player.read().await;
        if !p.is_online() {
            return false;
        }
        match p.prepare_proxy_send(message) {
            ProxySendPrep::Ready(tx) => {
                p.traffic_tx.fetch_add(tx_bytes, Ordering::Relaxed);
                Some(tx)
            }
            ProxySendPrep::NeedsWrite => None,
        }
    };

    let tx = if let Some(tx) = ready {
        tx
    } else {
        let mut p = player.write().await;
        if !p.is_online() {
            return false;
        }
        let Some(tx) = p.resolve_proxy_sender(message) else {
            // 会话已失败：玩家在线，消息按设计丢弃，不计流量，也不触发离线回复。
            return true;
        };
        p.traffic_tx.fetch_add(tx_bytes, Ordering::Relaxed);
        tx
    };

    let _ = package_and_send_message(&Some(tx), 0, message, true);
    true
}

fn offline_reply(message: &MessageType, to_player_id: PlayerId) -> Option<ProxyMessage> {
    let session_id = message_bridge::pb_proxy_session_id(message)?;
    match message {
        MessageType::GenericI2oConnect(_) => Some(ProxyMessage::O2iConnect(
            session_id,
            false,
            format!("no player {to_player_id} or the player is offline"),
        )),
        MessageType::GenericI2oSendData(_) | MessageType::GenericI2oRecvDataResult(_) => {
            Some(ProxyMessage::O2iDisconnect(session_id))
        }
        MessageType::GenericO2iConnect(_)
        | MessageType::GenericO2iRecvData(_)
        | MessageType::GenericO2iSendDataResult(_) => Some(ProxyMessage::I2oDisconnect(session_id)),
        _ => None,
    }
}

async fn send_input_to_outlet(tunnel_id: &u32, proxy_message: ProxyMessage) {
    if let Some(outlet) = GLOBAL_MANAGER.proxy_manager.outlets.get(tunnel_id) {
        outlet.input(proxy_message).await;
    }
}

async fn send_input_to_inlet(tunnel_id: &u32, proxy_message: ProxyMessage) {
    if let Some(inlet) = GLOBAL_MANAGER.proxy_manager.inlets.get(tunnel_id) {
        inlet.input(proxy_message).await;
    }
}

fn outlet_identity(tunnel: &crate::orm_entity::tunnel::Model) -> String {
    format!(
        "{}-receiver:{}-type:{}-endpoint:{}-compressed:{}-encryption:{}",
        tunnel.outlet_description(),
        tunnel.receiver,
        tunnel.tunnel_type,
        tunnel.endpoint,
        tunnel.is_compressed == 1,
        tunnel.encryption_method,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> crate::orm_entity::tunnel::Model {
        crate::orm_entity::tunnel::Model {
            id: 7,
            source: "127.0.0.1:0".into(),
            endpoint: "127.0.0.1:80".into(),
            enabled: 1,
            sender: 0,
            receiver: 2,
            description: String::new(),
            tunnel_type: 0,
            password: String::new(),
            username: String::new(),
            is_compressed: 0,
            custom_mapping: String::new(),
            encryption_method: "None".into(),
            bandwidth_limit: 0,
        }
    }

    #[test]
    fn outlet_identity_includes_every_policy_and_routing_setting() {
        let original = model();
        let identity = outlet_identity(&original);

        let mut updated = original.clone();
        updated.tunnel_type = 1;
        assert_ne!(identity, outlet_identity(&updated));
        updated = original.clone();
        updated.endpoint = "127.0.0.1:81".into();
        assert_ne!(identity, outlet_identity(&updated));
        updated = original.clone();
        updated.is_compressed = 1;
        assert_ne!(identity, outlet_identity(&updated));
        updated = original.clone();
        updated.encryption_method = "Xor".into();
        assert_ne!(identity, outlet_identity(&updated));
        updated = original;
        updated.receiver = 3;
        assert_ne!(identity, outlet_identity(&updated));
    }

    fn key(tunnel_id: u32, session_id: u32) -> ProxySessionKey {
        ProxySessionKey {
            tunnel_id,
            session_id,
        }
    }

    fn connect(session_id: u32) -> ProxyMessage {
        ProxyMessage::I2oConnect(
            session_id,
            0,
            true,
            false,
            "127.0.0.1:80".into(),
            String::new(),
            String::new(),
            String::new(),
        )
    }

    #[test]
    fn proxy_sessions_register_on_connect_and_end_on_disconnect_or_failure() {
        let manager = ProxyManager::new();
        // 入口端 2 经服务端连接出口端 3。
        for session_id in 1..=4 {
            manager.track_proxy_message(2, 3, 7, &connect(session_id));
        }
        assert_eq!(
            manager.proxy_sessions.get(&key(7, 1)).map(|ends| *ends),
            Some(ProxySessionEnds {
                sender: 3,
                receiver: 2
            })
        );

        manager.track_proxy_message(2, 3, 7, &ProxyMessage::I2oDisconnect(1));
        manager.track_proxy_message(3, 2, 7, &ProxyMessage::O2iDisconnect(2));
        manager.track_proxy_message(3, 2, 7, &ProxyMessage::O2iConnect(3, false, "x".into()));
        manager.track_proxy_message(3, 2, 7, &ProxyMessage::O2iConnect(4, true, String::new()));
        manager.track_proxy_message(3, 2, 7, &ProxyMessage::O2iRecvData(4, vec![1].into()));

        assert_eq!(manager.proxy_sessions.len(), 1);
        assert!(manager.proxy_sessions.contains_key(&key(7, 4)));
    }

    #[test]
    fn offline_player_sessions_are_taken_once_without_touching_others() {
        let manager = ProxyManager::new();
        manager.track_proxy_message(2, 3, 7, &connect(1)); // 2 入口 -> 3 出口
        manager.track_proxy_message(0, 2, 8, &connect(1)); // 服务端入口 -> 2 出口
        manager.track_proxy_message(4, 3, 9, &connect(1)); // 与玩家 2 无关

        let mut taken = manager.take_player_proxy_sessions(2);
        taken.sort_by_key(|(key, _)| key.tunnel_id);
        assert_eq!(
            taken,
            vec![
                (
                    key(7, 1),
                    ProxySessionEnds {
                        sender: 3,
                        receiver: 2
                    }
                ),
                (
                    key(8, 1),
                    ProxySessionEnds {
                        sender: 2,
                        receiver: 0
                    }
                ),
            ]
        );
        assert!(manager.take_player_proxy_sessions(2).is_empty());
        // 服务端自身不是在线玩家，不能借 0 清掉所有服务端隧道的会话。
        assert!(manager.take_player_proxy_sessions(0).is_empty());
        assert!(manager.proxy_sessions.contains_key(&key(9, 1)));

        manager.clear_tunnel_proxy_sessions(9);
        assert!(manager.proxy_sessions.is_empty());
    }

    #[test]
    fn acks_to_client_data_sources_are_delayed_by_the_tunnel_limit() {
        let manager = ProxyManager::new();
        // 1 KiB/s
        manager.update_rate_limiters(7, 1);
        let upload_ack = ProxyMessage::O2iSendDataResult(1, 2048);
        let download_ack = ProxyMessage::I2oRecvDataResult(1, 2048);

        // 客户端数据源：确认被推迟约 2 秒（减去突发容差）
        assert!(manager.relay_ack_delay(2, 7, &upload_ack) > Duration::from_millis(1800));
        assert!(manager.relay_ack_delay(3, 7, &download_ack) > Duration::from_millis(1800));
        // 两个方向互不影响：第二次上行确认继续累积
        assert!(manager.relay_ack_delay(2, 7, &upload_ack) > Duration::from_millis(3800));

        // 服务端自身是数据源时已在读取处限速
        assert_eq!(manager.relay_ack_delay(0, 7, &upload_ack), Duration::ZERO);
        // 数据和其它消息不推迟；未知隧道不限速
        let data = ProxyMessage::O2iRecvData(1, vec![0; 4096].into());
        assert_eq!(manager.relay_ack_delay(2, 7, &data), Duration::ZERO);
        assert_eq!(manager.relay_ack_delay(2, 8, &upload_ack), Duration::ZERO);

        // 改为不限速立即生效，共享同一个限速器
        let limiters = manager.rate_limiters(7).unwrap();
        manager.update_rate_limiters(7, 0);
        assert_eq!(limiters.inlet.bytes_per_sec(), 0);
        assert_eq!(manager.relay_ack_delay(2, 7, &upload_ack), Duration::ZERO);
    }

    #[tokio::test]
    async fn shutdown_removes_runtime_state_and_blocks_future_sync() {
        let manager = ProxyManager::new();
        let callback: OutputFuncType = Arc::new(|_| Box::pin(async {}));
        manager
            .outlets
            .insert(7, Outlet::new(callback.clone(), "test outlet".into()));
        manager
            .inlets
            .insert(7, Inlet::new(callback, "test inlet".into()));
        manager.set_inlet_status(7, 0, true, String::new(), "127.0.0.1:0".into());
        manager.track_proxy_message(2, 0, 7, &connect(1));

        manager.shutdown().await;
        assert!(manager.proxy_sessions.is_empty());
        manager.track_proxy_message(2, 0, 7, &connect(2));
        assert!(manager.proxy_sessions.is_empty());
        assert!(manager.outlets.is_empty());
        assert!(manager.inlets.is_empty());
        assert!(manager.inlet_status.is_empty());

        // A later sync must return before consulting global tunnel state or
        // rebuilding either runtime.
        manager.sync_tunnels().await;
        assert!(manager.outlets.is_empty());
        assert!(manager.inlets.is_empty());
        manager.set_inlet_status(8, 0, true, String::new(), "127.0.0.1:0".into());
        assert!(manager.inlet_status.is_empty());
    }
}
